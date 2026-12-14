use std::sync::Arc;

use crate::ast::{Expr, JoinConstraint, JoinKind, Select, SelectItem, TableFactor, TableWithJoins};
use crate::error::BqResult;
use crate::executor::context::{EvalRow, ExecContext, RowRef, RowSchema};
use crate::executor::evaluator::eval_expr_ref;
use crate::executor::result::QueryColumn;
use crate::types::BqValue;

use super::chunk_source::{resolve_chunk_source, ChunkSource};
use super::exec_util::expect_bool_predicate;
use super::from::{eval_from_clause_with_schema, eval_table_factor};
use super::from_unnest::validate_unique_from_aliases;
use super::joins::combine_rows;
use super::project::{build_proj_names, has_untyped_null};
use super::schema::{infer_select_columns, infer_table_factor_schema, null_out_eval_row};
use super::stream_sink::StreamBounds;
use super::unnest_stream::{is_pure_left_only_expr, StreamProjector};

pub(super) struct CrossTail<'a> {
    pub(super) prefix_from: Vec<TableWithJoins>,
    pub(super) right_factor: &'a TableFactor,
}

pub(super) fn split_trailing_cross(from: &[TableWithJoins]) -> Option<CrossTail<'_>> {
    match from {
        [only] if !only.joins.is_empty() => {
            let last_join = only.joins.last()?;
            if last_join.kind != JoinKind::Cross
                || !matches!(last_join.constraint, JoinConstraint::None)
                || matches!(last_join.relation, TableFactor::Unnest { .. })
            {
                return None;
            }
            let mut prefix_twj = only.clone();
            prefix_twj.joins.pop();
            Some(CrossTail {
                prefix_from: vec![prefix_twj],
                right_factor: &last_join.relation,
            })
        }
        many if many.len() >= 2 => {
            let last = many.last()?;
            if !last.joins.is_empty() || matches!(last.relation, TableFactor::Unnest { .. }) {
                return None;
            }
            let prefix_from = many.get(..many.len() - 1)?.to_vec();
            Some(CrossTail {
                prefix_from,
                right_factor: &last.relation,
            })
        }
        _ => None,
    }
}

pub(super) fn is_correlated_array_for_schema(
    factor: &TableFactor,
    left_schema: &RowSchema,
) -> bool {
    let TableFactor::Table { name, .. } = factor else {
        return false;
    };
    if name.parts.len() < 2 {
        return false;
    }
    let Some(first) = name.parts.first() else {
        return false;
    };
    let has_qual = left_schema.cols.iter().any(|c| {
        c.qualifier
            .as_deref()
            .is_some_and(|q| q.eq_ignore_ascii_case(&first.value))
    });
    has_qual || !matches!(left_schema.lookup_ident_slot(&first.value), Ok(None))
}

fn projection_has_expr_star(select: &Select) -> bool {
    select.projection.iter().any(|i| {
        matches!(
            i,
            SelectItem::Expr { expr, .. } if matches!(expr.as_ref(), Expr::ExprStar(_))
        )
    })
}

fn make_cross_projector<'a>(
    select: &'a Select,
    proj_names: &'a [Option<Arc<str>>],
    left_only: &'a [bool],
    left_schema: &'a Arc<RowSchema>,
) -> StreamProjector<'a> {
    let has_wildcard = select
        .projection
        .iter()
        .any(|i| matches!(i, SelectItem::Wildcard { .. }));
    StreamProjector {
        select,
        proj_names,
        left_only,
        left_schema_ref: left_schema,
        has_wildcard,
        cached_schema: None,
        doc_cache: vec![None; select.projection.len()],
    }
}

fn compute_left_only_flags(
    select: &Select,
    left_schema: &RowSchema,
    right_schema: &RowSchema,
) -> Vec<bool> {
    select
        .projection
        .iter()
        .map(|item| match item {
            SelectItem::Expr { expr, .. } => {
                is_pure_left_only_expr(expr, left_schema, right_schema)
            }
            SelectItem::Wildcard { .. } => false,
        })
        .collect()
}

/// Fast-path projection for streaming `CROSS JOIN` when every wildcard is a simple `*` or
/// `alias.*` without `EXCEPT` or `REPLACE`, avoiding per-row `RowBinding` and `BqType` clones.
fn can_fast_project_values(select: &Select) -> bool {
    select.projection.iter().all(|item| match item {
        SelectItem::Expr { .. } => true,
        SelectItem::Wildcard {
            except, replace, ..
        } => except.is_empty() && replace.is_empty(),
    })
}

fn project_cross_values_fast(
    select: &Select,
    lrow: &EvalRow,
    rrow: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<BqValue>> {
    let joined = RowRef::Joined {
        left: lrow,
        right: rrow,
    };
    let mut vals = Vec::with_capacity(select.projection.len() + lrow.values.len());
    for item in &select.projection {
        match item {
            SelectItem::Expr { expr, .. } => vals.push(eval_expr_ref(expr, joined, ctx)?),
            SelectItem::Wildcard { qualifier, .. } => {
                let qual_name = qualifier.as_ref().and_then(|q| q.parts.last());
                push_wildcard_side(&lrow.schema, &lrow.values, qual_name, &mut vals);
                push_wildcard_side(&rrow.schema, &rrow.values, qual_name, &mut vals);
            }
        }
    }
    Ok(vals)
}

fn push_wildcard_side(
    schema: &RowSchema,
    values: &[BqValue],
    qual_name: Option<&crate::ast::Ident>,
    out: &mut Vec<BqValue>,
) {
    let Some(qn) = qual_name else {
        out.extend_from_slice(values);
        return;
    };
    if schema.cols.iter().all(|c| {
        c.qualifier
            .as_deref()
            .is_some_and(|q| q.eq_ignore_ascii_case(&qn.value))
    }) {
        out.extend_from_slice(values);
        return;
    }
    for (meta, val) in schema.cols.iter().zip(values) {
        if meta
            .qualifier
            .as_deref()
            .is_some_and(|q| q.eq_ignore_ascii_case(&qn.value))
        {
            out.push(val.clone());
        }
    }
}

/// Fused streaming execution for `SELECT ... FROM lhs CROSS JOIN rhs [WHERE ...]` returning only
/// matching projected `EvalRow`s without materializing `lhs × rhs` or unused columns.
pub(super) fn try_stream_cross_select(
    select: &Select,
    scan_limit: Option<usize>,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<(Vec<EvalRow>, EvalRow)>> {
    if projection_has_expr_star(select) {
        return Ok(None);
    }
    let Some(tail) = split_trailing_cross(&select.from) else {
        return Ok(None);
    };
    validate_unique_from_aliases(&select.from)?;

    if let [only_prefix] = tail.prefix_from.as_slice() {
        if only_prefix.joins.is_empty() {
            if let Some((source, left_schema)) = resolve_chunk_source(&only_prefix.relation, ctx)? {
                if is_correlated_array_for_schema(tail.right_factor, &left_schema) {
                    return Ok(None);
                }
                let left_schema_row = EvalRow::from_schema(
                    Arc::clone(&left_schema),
                    vec![BqValue::Null; left_schema.cols.len()],
                );
                let right_rows = eval_table_factor(tail.right_factor, None, ctx)?;
                let right_schema = right_rows.first().map(null_out_eval_row).map_or_else(
                    || infer_table_factor_schema(tail.right_factor, None, ctx),
                    Ok,
                )?;
                let combined_schema = combine_rows(&left_schema_row, &right_schema);
                let right = CrossRight {
                    rows: &right_rows,
                    schema: &right_schema,
                };
                let out = collect_cross_from_source(
                    select,
                    &source,
                    &left_schema,
                    right,
                    scan_limit,
                    ctx,
                )?;
                return Ok(Some((out, combined_schema)));
            }
        }
    }

    let (left_rows, left_schema_row) = eval_from_clause_with_schema(&tail.prefix_from, ctx)?;
    if is_correlated_array_for_schema(tail.right_factor, &left_schema_row.schema) {
        return Ok(None);
    }
    let right_rows = eval_table_factor(tail.right_factor, None, ctx)?;
    let right_schema = right_rows.first().map(null_out_eval_row).map_or_else(
        || infer_table_factor_schema(tail.right_factor, None, ctx),
        Ok,
    )?;
    let combined_schema = combine_rows(&left_schema_row, &right_schema);
    let right = CrossRight {
        rows: &right_rows,
        schema: &right_schema,
    };
    let out = collect_cross_from_slice(
        select,
        &left_rows,
        &left_schema_row.schema,
        right,
        scan_limit,
        ctx,
    )?;
    Ok(Some((out, combined_schema)))
}

#[derive(Clone, Copy)]
struct CrossRight<'a> {
    rows: &'a [EvalRow],
    schema: &'a EvalRow,
}

fn collect_cross_from_source(
    select: &Select,
    source: &ChunkSource,
    left_schema: &Arc<RowSchema>,
    right: CrossRight<'_>,
    scan_limit: Option<usize>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<EvalRow>> {
    if right.rows.is_empty() {
        return Ok(Vec::new());
    }
    let proj_names = build_proj_names(select);
    let left_only = compute_left_only_flags(select, left_schema, &right.schema.schema);
    let mut projector = make_cross_projector(select, &proj_names, &left_only, left_schema);
    let mut out = Vec::with_capacity(scan_limit.unwrap_or(1_024).min(65_536));
    let mut lrow = EvalRow::from_schema(Arc::clone(left_schema), Vec::new());

    source.for_each_row(ctx.storage, |raw_row| {
        ctx.check_cancelled()?;
        if scan_limit.is_some_and(|lim| out.len() >= lim) {
            return Ok(false);
        }
        lrow.values.clone_from(raw_row);
        projector.doc_cache.fill(None);
        for rrow in right.rows {
            if let Some(ref pred) = select.where_clause {
                let joined = RowRef::Joined {
                    left: &lrow,
                    right: rrow,
                };
                if !expect_bool_predicate(&eval_expr_ref(pred, joined, ctx)?, "WHERE")? {
                    continue;
                }
            }
            let projected = projector.project_pair(&lrow, rrow, ctx)?;
            let ncols = projected.col_len();
            out.push(projected);
            if out.len() % 1_024 == 0 {
                ctx.check_materialized_rows(out.len(), ncols, "CROSS JOIN materialization")?;
            }
            if scan_limit.is_some_and(|lim| out.len() >= lim) {
                return Ok(false);
            }
        }
        Ok(true)
    })?;
    Ok(out)
}

fn collect_cross_from_slice(
    select: &Select,
    left_rows: &[EvalRow],
    left_schema: &Arc<RowSchema>,
    right: CrossRight<'_>,
    scan_limit: Option<usize>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<EvalRow>> {
    if left_rows.is_empty() || right.rows.is_empty() {
        return Ok(Vec::new());
    }
    let proj_names = build_proj_names(select);
    let left_only = compute_left_only_flags(select, left_schema, &right.schema.schema);
    let mut projector = make_cross_projector(select, &proj_names, &left_only, left_schema);
    let mut out = Vec::with_capacity(scan_limit.unwrap_or(left_rows.len()).min(65_536));

    for lrow in left_rows {
        ctx.check_cancelled()?;
        if scan_limit.is_some_and(|lim| out.len() >= lim) {
            break;
        }
        projector.doc_cache.fill(None);
        for rrow in right.rows {
            if let Some(ref pred) = select.where_clause {
                let joined = RowRef::Joined {
                    left: lrow,
                    right: rrow,
                };
                if !expect_bool_predicate(&eval_expr_ref(pred, joined, ctx)?, "WHERE")? {
                    continue;
                }
            }
            let projected = projector.project_pair(lrow, rrow, ctx)?;
            let ncols = projected.col_len();
            out.push(projected);
            if out.len() % 1_024 == 0 {
                ctx.check_materialized_rows(out.len(), ncols, "CROSS JOIN materialization")?;
            }
            if scan_limit.is_some_and(|lim| out.len() >= lim) {
                break;
            }
        }
    }
    Ok(out)
}

/// Streams a `CROSS JOIN + WHERE + projection` branch directly into `emit` without materializing
/// either the left table or the Cartesian product in RAM.
#[expect(
    clippy::too_many_arguments,
    reason = "Streaming cross-join branch carries select, chunk source, schemas, right rows, bounds, and sink"
)]
pub(super) fn stream_cross_from_source(
    select: &Select,
    source: &ChunkSource,
    left_schema: &Arc<RowSchema>,
    right_rows: &[EvalRow],
    right_schema: &EvalRow,
    ctx: &ExecContext<'_>,
    bounds: &mut StreamBounds,
    emit: &mut impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<()> {
    if right_rows.is_empty() || bounds.done() {
        return Ok(());
    }
    let fast_vals = can_fast_project_values(select);
    let proj_names = build_proj_names(select);
    let left_only = compute_left_only_flags(select, left_schema, &right_schema.schema);
    let mut projector = make_cross_projector(select, &proj_names, &left_only, left_schema);
    let mut lrow = EvalRow::from_schema(Arc::clone(left_schema), Vec::new());

    source.for_each_row(ctx.storage, |raw_row| {
        if bounds.done() {
            return Ok(false);
        }
        lrow.values.clone_from(raw_row);
        if !fast_vals {
            projector.doc_cache.fill(None);
        }
        for rrow in right_rows {
            if let Some(ref pred) = select.where_clause {
                let joined = RowRef::Joined {
                    left: &lrow,
                    right: rrow,
                };
                if !expect_bool_predicate(&eval_expr_ref(pred, joined, ctx)?, "WHERE")? {
                    continue;
                }
            }
            if !bounds.accept() {
                if bounds.done() {
                    return Ok(false);
                }
                continue;
            }
            let vals = if fast_vals {
                project_cross_values_fast(select, &lrow, rrow, ctx)?
            } else {
                projector.project_pair(&lrow, rrow, ctx)?.values
            };
            emit(vals)?;
            if bounds.done() {
                return Ok(false);
            }
        }
        Ok(true)
    })
}

/// Streams a `CROSS JOIN + WHERE + projection` branch over in-memory `left_rows` into `emit`.
#[expect(
    clippy::too_many_arguments,
    reason = "Streaming cross-join slice mirrors chunked cross-join streaming over general left inputs"
)]
pub(super) fn stream_cross_slice(
    select: &Select,
    left_rows: &[EvalRow],
    left_schema: &Arc<RowSchema>,
    right_rows: &[EvalRow],
    right_schema: &EvalRow,
    ctx: &ExecContext<'_>,
    bounds: &mut StreamBounds,
    emit: &mut impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<()> {
    if left_rows.is_empty() || right_rows.is_empty() || bounds.done() {
        return Ok(());
    }
    let fast_vals = can_fast_project_values(select);
    let proj_names = build_proj_names(select);
    let left_only = compute_left_only_flags(select, left_schema, &right_schema.schema);
    let mut projector = make_cross_projector(select, &proj_names, &left_only, left_schema);

    for lrow in left_rows {
        if bounds.done() {
            return Ok(());
        }
        if !fast_vals {
            projector.doc_cache.fill(None);
        }
        for rrow in right_rows {
            if let Some(ref pred) = select.where_clause {
                let joined = RowRef::Joined {
                    left: lrow,
                    right: rrow,
                };
                if !expect_bool_predicate(&eval_expr_ref(pred, joined, ctx)?, "WHERE")? {
                    continue;
                }
            }
            if !bounds.accept() {
                if bounds.done() {
                    return Ok(());
                }
                continue;
            }
            let vals = if fast_vals {
                project_cross_values_fast(select, lrow, rrow, ctx)?
            } else {
                projector.project_pair(lrow, rrow, ctx)?.values
            };
            emit(vals)?;
            if bounds.done() {
                return Ok(());
            }
        }
    }
    Ok(())
}

pub(super) enum CrossBranchKind {
    FromSource {
        source: ChunkSource,
        left_schema: Arc<RowSchema>,
        right_rows: Vec<EvalRow>,
        right_schema: EvalRow,
    },
    FromGeneral {
        prefix_from: Vec<TableWithJoins>,
        right_rows: Vec<EvalRow>,
        right_schema: EvalRow,
    },
}

pub(super) fn plan_cross_branch(
    select: &Select,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<(Vec<QueryColumn>, CrossBranchKind)>> {
    let Some(tail) = split_trailing_cross(&select.from) else {
        return Ok(None);
    };
    if let [only_prefix] = tail.prefix_from.as_slice() {
        if only_prefix.joins.is_empty() {
            if let Some((source, left_schema)) = resolve_chunk_source(&only_prefix.relation, ctx)? {
                if is_correlated_array_for_schema(tail.right_factor, &left_schema) {
                    return Ok(None);
                }
                let left_schema_row = EvalRow::from_schema(
                    Arc::clone(&left_schema),
                    vec![BqValue::Null; left_schema.cols.len()],
                );
                let right_rows = eval_table_factor(tail.right_factor, None, ctx)?;
                let right_schema = right_rows.first().map(null_out_eval_row).map_or_else(
                    || infer_table_factor_schema(tail.right_factor, None, ctx),
                    Ok,
                )?;
                let combined_schema = combine_rows(&left_schema_row, &right_schema);
                let columns = infer_select_columns(select, &combined_schema, ctx);
                if columns.is_empty() || columns.iter().any(|c| has_untyped_null(&c.ty)) {
                    return Ok(None);
                }
                return Ok(Some((
                    columns,
                    CrossBranchKind::FromSource {
                        source,
                        left_schema,
                        right_rows,
                        right_schema,
                    },
                )));
            }
        }
    }
    let (_, left_schema_row) = eval_from_clause_with_schema(&tail.prefix_from, ctx)?;
    if is_correlated_array_for_schema(tail.right_factor, &left_schema_row.schema) {
        return Ok(None);
    }
    let right_rows = eval_table_factor(tail.right_factor, None, ctx)?;
    let right_schema = right_rows.first().map(null_out_eval_row).map_or_else(
        || infer_table_factor_schema(tail.right_factor, None, ctx),
        Ok,
    )?;
    let combined_schema = combine_rows(&left_schema_row, &right_schema);
    let columns = infer_select_columns(select, &combined_schema, ctx);
    if columns.is_empty() || columns.iter().any(|c| has_untyped_null(&c.ty)) {
        return Ok(None);
    }
    Ok(Some((
        columns,
        CrossBranchKind::FromGeneral {
            prefix_from: tail.prefix_from,
            right_rows,
            right_schema,
        },
    )))
}

pub(super) fn execute_cross_branch(
    select: &Select,
    kind: CrossBranchKind,
    ctx: &ExecContext<'_>,
    bounds: &mut StreamBounds,
    emit: &mut impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<()> {
    match kind {
        CrossBranchKind::FromSource {
            source,
            left_schema,
            right_rows,
            right_schema,
        } => stream_cross_from_source(
            select,
            &source,
            &left_schema,
            &right_rows,
            &right_schema,
            ctx,
            bounds,
            emit,
        ),
        CrossBranchKind::FromGeneral {
            prefix_from,
            right_rows,
            right_schema,
        } => {
            let (left_rows, left_schema) = eval_from_clause_with_schema(&prefix_from, ctx)?;
            stream_cross_slice(
                select,
                &left_rows,
                &left_schema.schema,
                &right_rows,
                &right_schema,
                ctx,
                bounds,
                emit,
            )
        }
    }
}
