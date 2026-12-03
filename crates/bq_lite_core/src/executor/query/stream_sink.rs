use std::sync::Arc;

use crate::ast::{
    Expr, Query, Select, SelectItem, SetCorrespondence, SetExpr, SetOpKind, SetQuantifier,
};
use crate::error::BqResult;
use crate::executor::context::{EvalRow, ExecContext, RowRef, RowSchema};
use crate::executor::evaluator::eval_expr_ref;
use crate::executor::result::QueryColumn;
use crate::types::{BqType, BqValue};

use super::agg::select_uses_grouping;
use super::chunk_source::{resolve_chunk_source, ChunkSource};
use super::cross_stream::{execute_cross_branch, plan_cross_branch, CrossBranchKind};
use super::cte::eval_with_clause;
use super::exec_util::expect_bool_predicate;
use super::from::{eval_from_clause_with_schema, eval_table_factor};
use super::from_unnest::validate_unique_from_aliases;
use super::joins::combine_rows;
use super::project::{build_proj_names, has_untyped_null};
use super::schema::{infer_select_columns, infer_table_factor_schema};
use super::sort::eval_limit_offset_bounds;
use super::unnest_independence::unnest_tail_prefers_hash_join;
use super::unnest_stream::{
    is_pure_left_only_expr, resolve_null_unnest, split_trailing_unnest, StreamProjector, UnnestTail,
};
use super::window::select_has_windows;

pub(super) struct StreamBounds {
    skip: usize,
    take: Option<usize>,
    seen: usize,
    emitted: usize,
}

impl StreamBounds {
    fn from_query(query: &Query, ctx: &ExecContext<'_>) -> BqResult<Self> {
        let (skip, take) =
            eval_limit_offset_bounds(query.limit.as_ref(), query.offset.as_ref(), ctx)?;
        Ok(Self {
            skip,
            take,
            seen: 0,
            emitted: 0,
        })
    }

    pub(super) const fn done(&self) -> bool {
        match self.take {
            Some(lim) => self.emitted >= lim,
            None => false,
        }
    }

    pub(super) fn accept(&mut self) -> bool {
        let cur = self.seen;
        self.seen = self.seen.saturating_add(1);
        if cur < self.skip {
            return false;
        }
        if self.done() {
            return false;
        }
        self.emitted = self.emitted.saturating_add(1);
        true
    }
}

pub(super) struct StreamQueryPlan<'a, 'ctx> {
    local_ctx: ExecContext<'ctx>,
    branch_plans: Vec<BranchPlan<'a>>,
    bounds: StreamBounds,
    columns: Vec<QueryColumn>,
}

impl StreamQueryPlan<'_, '_> {
    pub(super) fn columns(&self) -> &[QueryColumn] {
        &self.columns
    }

    pub(super) fn execute(
        mut self,
        mut emit: impl FnMut(Vec<BqValue>) -> BqResult<()>,
    ) -> BqResult<()> {
        for plan in self.branch_plans {
            if self.bounds.done() {
                break;
            }
            execute_branch_plan(plan, &self.local_ctx, &mut self.bounds, &mut emit)?;
        }
        Ok(())
    }
}

fn clone_local_ctx<'ctx>(ctx: &ExecContext<'ctx>) -> ExecContext<'ctx> {
    ExecContext {
        catalog: ctx.catalog,
        storage: ctx.storage,
        ctes: ctx.ctes.clone(),
        params: ctx.params.clone(),
        positional_params: ctx.positional_params.clone(),
        vars: ctx.vars.clone(),
        sys_vars: ctx.sys_vars.clone(),
        outer_rows: ctx.outer_rows.clone(),
        now: ctx.now,
        governance: ctx.governance.clone(),
        impure: ctx.impure,
        subquery_cache: std::cell::RefCell::default(),
        active_frames: std::cell::RefCell::new(ctx.active_frames.borrow().clone()),
    }
}

pub(super) fn plan_streamable_query<'a, 'ctx>(
    query: &'a Query,
    ctx: &ExecContext<'ctx>,
) -> BqResult<Option<StreamQueryPlan<'a, 'ctx>>> {
    if !query.pipe_ops.is_empty() || !query.order_by.is_empty() {
        return Ok(None);
    }
    let mut branches: Vec<&Select> = Vec::new();
    if !collect_streamable_union_all(&query.body, &mut branches) {
        return Ok(None);
    }
    let mut local_ctx = clone_local_ctx(ctx);
    if let Some(ref with) = query.with {
        eval_with_clause(with, Some(query), &mut local_ctx)?;
    }

    let mut branch_plans: Vec<BranchPlan<'a>> = Vec::with_capacity(branches.len());
    for sel in &branches {
        let Some(plan) = plan_streamable_select(sel, &local_ctx)? else {
            return Ok(None);
        };
        branch_plans.push(plan);
    }
    let Some(first_cols) = branch_plans.first().map(|p| p.columns.clone()) else {
        return Ok(None);
    };
    if branch_plans.iter().skip(1).any(|p| {
        p.columns.len() != first_cols.len()
            || p.columns.iter().zip(&first_cols).any(|(a, b)| a.ty != b.ty)
    }) {
        return Ok(None);
    }
    let bounds = StreamBounds::from_query(query, &local_ctx)?;
    Ok(Some(StreamQueryPlan {
        local_ctx,
        branch_plans,
        bounds,
        columns: first_cols,
    }))
}

/// Attempts to stream `query` directly into `emit` chunk-by-chunk without materializing the full
/// output table in RAM. Returns `Ok(Some(columns))` when streamed, or `Ok(None)` when the caller
/// should fall back to standard [`super::execute_query`].
pub(in crate::executor) fn try_stream_query_rows(
    query: &Query,
    ctx: &ExecContext<'_>,
    mut emit: impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<Option<Vec<QueryColumn>>> {
    if !query.pipe_ops.is_empty() {
        return Ok(None);
    }
    let mut local_ctx = clone_local_ctx(ctx);

    if let Some(cols) = try_stream_special_select(query, &mut local_ctx, &mut emit)? {
        return Ok(Some(cols));
    }
    let Some(plan) = plan_streamable_query(query, ctx)? else {
        return Ok(None);
    };
    let cols = plan.columns.clone();
    plan.execute(emit)?;
    Ok(Some(cols))
}

fn try_stream_special_select(
    query: &Query,
    local_ctx: &mut ExecContext<'_>,
    emit: &mut impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<Option<Vec<QueryColumn>>> {
    let SetExpr::Select(sel) = &query.body else {
        return Ok(None);
    };
    if !query.order_by.is_empty() {
        if !select_uses_grouping(sel) && !select_has_windows(sel) && query.limit.is_some() {
            if let Some(ref with) = query.with {
                eval_with_clause(with, Some(query), local_ctx)?;
            }
            return super::sort_stream::try_stream_top_k_to_sink(
                sel,
                &query.order_by,
                query.limit.as_ref(),
                query.offset.as_ref(),
                local_ctx,
                emit,
            );
        }
        return Ok(None);
    }
    if super::window_dedup::match_qualify_row_number_eq_one(sel).is_some() {
        if let Some(ref with) = query.with {
            eval_with_clause(with, Some(query), local_ctx)?;
        }
        let mut bounds = StreamBounds::from_query(query, local_ctx)?;
        return super::window_dedup::try_stream_qualify_dedup(sel, local_ctx, |row| {
            if bounds.accept() {
                emit(row)?;
            }
            Ok(())
        });
    }
    if select_uses_grouping(sel) && !select_has_windows(sel) {
        if let Some(ref with) = query.with {
            eval_with_clause(with, Some(query), local_ctx)?;
        }
        if let Some(qr) = super::agg_stream::try_stream_grouped_select(sel, local_ctx)? {
            let mut bounds = StreamBounds::from_query(query, local_ctx)?;
            for row in qr.rows {
                if bounds.done() {
                    break;
                }
                if bounds.accept() {
                    emit(row)?;
                }
            }
            return Ok(Some(qr.columns));
        }
    }
    Ok(None)
}

fn collect_streamable_union_all<'a>(expr: &'a SetExpr, out: &mut Vec<&'a Select>) -> bool {
    match expr {
        SetExpr::Select(sel) => {
            if is_streamable_select_shape(sel) {
                out.push(sel);
                true
            } else {
                false
            }
        }
        SetExpr::SetOperation {
            op: SetOpKind::Union,
            quantifier: SetQuantifier::All,
            correspondence: SetCorrespondence::Positional,
            left,
            right,
        } => collect_streamable_union_all(left, out) && collect_streamable_union_all(right, out),
        SetExpr::Query(_) | SetExpr::SetOperation { .. } | SetExpr::Values(_) => false,
    }
}

fn is_streamable_select_shape(sel: &Select) -> bool {
    !sel.distinct
        && sel.as_kind.is_none()
        && sel.qualify.is_none()
        && !sel.from.is_empty()
        && !select_uses_grouping(sel)
        && !select_has_windows(sel)
        && !sel.projection.iter().any(|i| {
            matches!(
                i,
                SelectItem::Expr { expr, .. } if matches!(expr.as_ref(), Expr::ExprStar(_))
            )
        })
}

enum BranchKind<'a> {
    SingleSource {
        source: ChunkSource,
        schema: Arc<RowSchema>,
    },
    UnnestFromSource {
        source: ChunkSource,
        left_schema: Arc<RowSchema>,
        right_schema: EvalRow,
        tail: UnnestTail<'a>,
    },
    UnnestFromGeneral {
        left_schema: EvalRow,
        right_schema: EvalRow,
        tail: UnnestTail<'a>,
    },
    Cross(CrossBranchKind),
}

struct BranchPlan<'a> {
    select: &'a Select,
    columns: Vec<QueryColumn>,
    kind: BranchKind<'a>,
}

fn plan_streamable_select<'a>(
    select: &'a Select,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<BranchPlan<'a>>> {
    validate_unique_from_aliases(&select.from)?;
    if let [only] = select.from.as_slice() {
        if only.joins.is_empty() {
            let Some((source, schema)) = resolve_chunk_source(&only.relation, ctx)? else {
                return Ok(None);
            };
            let schema_row =
                EvalRow::from_schema(Arc::clone(&schema), vec![BqValue::Null; schema.cols.len()]);
            let columns = infer_select_columns(select, &schema_row, ctx);
            if columns.is_empty() || columns.iter().any(|c| has_untyped_null(&c.ty)) {
                return Ok(None);
            }
            return Ok(Some(BranchPlan {
                select,
                columns,
                kind: BranchKind::SingleSource { source, schema },
            }));
        }
    }

    if let Some(tail) = split_trailing_unnest(&select.from) {
        return plan_streamable_unnest(select, tail, ctx);
    }
    if let Some((columns, kind)) = plan_cross_branch(select, ctx)? {
        return Ok(Some(BranchPlan {
            select,
            columns,
            kind: BranchKind::Cross(kind),
        }));
    }
    Ok(None)
}

fn plan_streamable_unnest<'a>(
    select: &'a Select,
    tail: UnnestTail<'a>,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<BranchPlan<'a>>> {
    if let [only_prefix] = tail.prefix_from.as_slice() {
        if only_prefix.joins.is_empty() {
            if let Some((source, left_schema)) = resolve_chunk_source(&only_prefix.relation, ctx)? {
                let left_schema_row = EvalRow::from_schema(
                    Arc::clone(&left_schema),
                    vec![BqValue::Null; left_schema.cols.len()],
                );
                let right_schema =
                    infer_table_factor_schema(tail.unnest_factor, Some(&left_schema_row), ctx)?;
                if unnest_tail_prefers_hash_join(&tail, &left_schema_row, &right_schema) {
                    return Ok(None);
                }
                let combined_schema = combine_rows(&left_schema_row, &right_schema);
                let columns = infer_select_columns(select, &combined_schema, ctx);
                if columns.is_empty() || columns.iter().any(|c| has_untyped_null(&c.ty)) {
                    return Ok(None);
                }
                return Ok(Some(BranchPlan {
                    select,
                    columns,
                    kind: BranchKind::UnnestFromSource {
                        source,
                        left_schema,
                        right_schema,
                        tail,
                    },
                }));
            }
        }
    }

    let (_, left_schema) = eval_from_clause_with_schema(&tail.prefix_from, ctx)?;
    let right_schema = infer_table_factor_schema(tail.unnest_factor, Some(&left_schema), ctx)?;
    if unnest_tail_prefers_hash_join(&tail, &left_schema, &right_schema) {
        return Ok(None);
    }
    let combined_schema = combine_rows(&left_schema, &right_schema);
    let columns = infer_select_columns(select, &combined_schema, ctx);
    if columns.is_empty() || columns.iter().any(|c| has_untyped_null(&c.ty)) {
        return Ok(None);
    }
    Ok(Some(BranchPlan {
        select,
        columns,
        kind: BranchKind::UnnestFromGeneral {
            left_schema,
            right_schema,
            tail,
        },
    }))
}

fn execute_branch_plan(
    plan: BranchPlan<'_>,
    ctx: &ExecContext<'_>,
    bounds: &mut StreamBounds,
    emit: &mut impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<()> {
    match plan.kind {
        BranchKind::SingleSource { source, schema } => {
            stream_single_source(plan.select, &source, &schema, ctx, bounds, emit)
        }
        BranchKind::UnnestFromSource {
            source,
            left_schema,
            right_schema,
            tail,
        } => stream_unnest_from_source(
            plan.select,
            &source,
            &left_schema,
            &right_schema,
            &tail,
            ctx,
            bounds,
            emit,
        ),
        BranchKind::UnnestFromGeneral {
            left_schema,
            right_schema,
            tail,
        } => {
            let (left_rows, _) = eval_from_clause_with_schema(&tail.prefix_from, ctx)?;
            stream_unnest_slice(
                plan.select,
                &left_rows,
                &left_schema.schema,
                &right_schema,
                &tail,
                ctx,
                bounds,
                emit,
            )
        }
        BranchKind::Cross(kind) => execute_cross_branch(plan.select, kind, ctx, bounds, emit),
    }
}

fn stream_single_source(
    select: &Select,
    source: &ChunkSource,
    schema: &Arc<RowSchema>,
    ctx: &ExecContext<'_>,
    bounds: &mut StreamBounds,
    emit: &mut impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<()> {
    let has_wildcard = select
        .projection
        .iter()
        .any(|i| matches!(i, SelectItem::Wildcard { .. }));
    source.for_each_row(ctx.storage, |row| {
        if bounds.done() {
            return Ok(false);
        }
        let borrowed = RowRef::Borrowed {
            schema,
            values: row.as_slice(),
            pseudo_values: &[],
        };
        if let Some(ref pred) = select.where_clause {
            if !expect_bool_predicate(&eval_expr_ref(pred, borrowed, ctx)?, "WHERE")? {
                return Ok(true);
            }
        }
        if !bounds.accept() {
            return Ok(!bounds.done());
        }
        let out_vals = if has_wildcard {
            let eval_row = EvalRow::from_schema(Arc::clone(schema), row.clone());
            let mut proj = super::project::project_eval_rows(select, &[eval_row], ctx)?;
            proj.pop().map_or_else(Vec::new, |r| r.values)
        } else {
            let mut vals = Vec::with_capacity(select.projection.len());
            for item in &select.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    vals.push(eval_expr_ref(expr, borrowed, ctx)?);
                }
            }
            vals
        };
        emit(out_vals)?;
        Ok(!bounds.done())
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "Chunked UNNEST streaming carries chunk source, schemas, tail join, bounds, and row sink"
)]
fn stream_unnest_from_source(
    select: &Select,
    source: &ChunkSource,
    left_schema: &Arc<RowSchema>,
    right_schema: &EvalRow,
    tail: &UnnestTail<'_>,
    ctx: &ExecContext<'_>,
    bounds: &mut StreamBounds,
    emit: &mut impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<()> {
    let proj_names = build_proj_names(select);
    let mut projector = make_stream_projector(select, &proj_names, left_schema, right_schema);
    let mut cached_null: Option<(Arc<RowSchema>, EvalRow)> = None;

    source.for_each_row(ctx.storage, |raw_row| {
        if bounds.done() {
            return Ok(false);
        }
        let lrow = EvalRow::from_schema(Arc::clone(left_schema), raw_row.clone());
        stream_one_left_row(
            &lrow,
            tail,
            select,
            &mut projector,
            &mut cached_null,
            ctx,
            bounds,
            emit,
        )?;
        Ok(!bounds.done())
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "Slice UNNEST streaming mirrors chunked streaming over in-memory CTE/derived left rows"
)]
fn stream_unnest_slice(
    select: &Select,
    left_rows: &[EvalRow],
    left_schema: &Arc<RowSchema>,
    right_schema: &EvalRow,
    tail: &UnnestTail<'_>,
    ctx: &ExecContext<'_>,
    bounds: &mut StreamBounds,
    emit: &mut impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<()> {
    let proj_names = build_proj_names(select);
    let mut projector = make_stream_projector(select, &proj_names, left_schema, right_schema);
    let mut cached_null: Option<(Arc<RowSchema>, EvalRow)> = None;
    for lrow in left_rows {
        if bounds.done() {
            return Ok(());
        }
        stream_one_left_row(
            lrow,
            tail,
            select,
            &mut projector,
            &mut cached_null,
            ctx,
            bounds,
            emit,
        )?;
    }
    Ok(())
}

fn make_stream_projector<'a>(
    select: &'a Select,
    proj_names: &'a [Option<Arc<str>>],
    left_schema: &'a Arc<RowSchema>,
    right_schema: &EvalRow,
) -> (StreamProjector<'a>, Vec<bool>) {
    let has_wildcard = select
        .projection
        .iter()
        .any(|i| matches!(i, SelectItem::Wildcard { .. }));
    let cache_eligible_right = right_schema
        .schema
        .cols
        .first()
        .is_some_and(|c| !matches!(c.ty, BqType::Struct(_) | BqType::UntypedNull));
    let left_only: Vec<bool> = select
        .projection
        .iter()
        .map(|item| match item {
            SelectItem::Expr { expr, .. } if cache_eligible_right => {
                is_pure_left_only_expr(expr, left_schema, &right_schema.schema)
            }
            SelectItem::Expr { .. } | SelectItem::Wildcard { .. } => false,
        })
        .collect();
    let projector = StreamProjector {
        select,
        proj_names,
        left_only: &[],
        left_schema_ref: left_schema,
        has_wildcard,
        cached_schema: None,
        doc_cache: vec![None; select.projection.len()],
    };
    (projector, left_only)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Processes one parent row's UNNEST expansion directly into the streaming row sink"
)]
fn stream_one_left_row(
    lrow: &EvalRow,
    tail: &UnnestTail<'_>,
    select: &Select,
    proj_state: &mut (StreamProjector<'_>, Vec<bool>),
    cached_null: &mut Option<(Arc<RowSchema>, EvalRow)>,
    ctx: &ExecContext<'_>,
    bounds: &mut StreamBounds,
    emit: &mut impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<()> {
    let (projector, left_only) = proj_state;
    // Bind left_only slice for this row via a short-lived StreamProjector view.
    let mut row_proj = StreamProjector {
        select: projector.select,
        proj_names: projector.proj_names,
        left_only: left_only.as_slice(),
        left_schema_ref: projector.left_schema_ref,
        has_wildcard: projector.has_wildcard,
        cached_schema: projector.cached_schema.take(),
        doc_cache: std::mem::take(&mut projector.doc_cache),
    };
    row_proj.doc_cache.fill(None);
    let res = stream_one_left_row_inner(
        lrow,
        tail,
        select,
        &mut row_proj,
        cached_null,
        ctx,
        bounds,
        emit,
    );
    projector.cached_schema = row_proj.cached_schema;
    projector.doc_cache = row_proj.doc_cache;
    res
}

#[expect(
    clippy::too_many_arguments,
    reason = "Inner loop over unnested rows for a single parent row"
)]
fn stream_one_left_row_inner(
    lrow: &EvalRow,
    tail: &UnnestTail<'_>,
    select: &Select,
    projector: &mut StreamProjector<'_>,
    cached_null: &mut Option<(Arc<RowSchema>, EvalRow)>,
    ctx: &ExecContext<'_>,
    bounds: &mut StreamBounds,
    emit: &mut impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<()> {
    let unnested = eval_table_factor(tail.unnest_factor, Some(lrow), ctx)?;
    let mut matched_any = false;
    for urow in &unnested {
        let joined = RowRef::Joined {
            left: lrow,
            right: urow,
        };
        if let Some(on_e) = tail.on_expr {
            if !expect_bool_predicate(&eval_expr_ref(on_e, joined, ctx)?, "JOIN ON")? {
                continue;
            }
        }
        matched_any = true;
        if let Some(ref pred) = select.where_clause {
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
        let projected = projector.project_pair(lrow, urow, ctx)?;
        emit(projected.values)?;
        if bounds.done() {
            return Ok(());
        }
    }
    if !matched_any && tail.is_left_outer {
        let null_unnest = resolve_null_unnest(cached_null, tail.unnest_factor, lrow, ctx)?;
        let joined = RowRef::Joined {
            left: lrow,
            right: null_unnest,
        };
        if let Some(ref pred) = select.where_clause {
            if !expect_bool_predicate(&eval_expr_ref(pred, joined, ctx)?, "WHERE")? {
                return Ok(());
            }
        }
        if bounds.accept() {
            let projected = projector.project_pair(lrow, null_unnest, ctx)?;
            emit(projected.values)?;
        }
    }
    Ok(())
}
