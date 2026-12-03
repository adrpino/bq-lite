use std::collections::HashMap;
use std::sync::Arc;

use crate::ast::{Expr, GroupByClause, GroupByItem, Select, SelectItem};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowRef};
use crate::executor::evaluator::{eval_expr_ref, values_distinct_eq};
use crate::executor::result::QueryResult;
use crate::storage::Row;
use crate::types::{BqType, BqValue};

use super::agg::expr_has_aggregate;
use super::agg_stream_eval::{eval_stream_expr, StreamAggState, StreamEvalCtx};
use super::agg_stream_plan::{plan_stream_projection, StreamAggKind, StreamPlan};
use super::chunk_source::StreamedFrom;
use super::exec_util::{expect_bool_predicate, hash_value_slice};
use super::from_unnest::validate_unique_from_aliases;
use super::project::{has_untyped_null, project_eval_rows};
use super::schema::infer_select_columns;
use super::type_infer::infer_expr_type;
use super::window_dedup::expr_idents_in_schema;

/// Streams a single concrete table or chunked CTE through a `SELECT DISTINCT` deduplicator
/// without materializing the full source table in RAM.
pub(super) fn try_stream_distinct_select(
    select: &Select,
    scan_limit: Option<usize>,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<QueryResult>> {
    if !select.distinct
        || select.as_kind.is_some()
        || select.qualify.is_some()
        || select.from.is_empty()
        || select_has_expr_star(select)
    {
        return Ok(None);
    }
    validate_unique_from_aliases(&select.from)?;
    let Some((source, schema)) = StreamedFrom::resolve_for_select(select, ctx)? else {
        return Ok(None);
    };
    let schema_row =
        EvalRow::from_schema(Arc::clone(&schema), vec![BqValue::Null; schema.cols.len()]);
    let columns = infer_select_columns(select, &schema_row, ctx);
    if columns.is_empty() || columns.iter().any(|c| has_untyped_null(&c.ty)) {
        return Ok(None);
    }
    for col in &columns {
        if matches!(col.ty, BqType::Array(_) | BqType::Json) {
            return Err(BqError::query(format!(
                "SELECT DISTINCT is not supported on expressions of type {}",
                col.ty
            )));
        }
    }
    let rows = collect_distinct_rows(select, source, scan_limit, ctx)?;
    Ok(Some(QueryResult::new(columns, rows)))
}

fn select_has_expr_star(select: &Select) -> bool {
    select.projection.iter().any(|i| {
        matches!(
            i,
            SelectItem::Expr { expr, .. } if matches!(expr.as_ref(), Expr::ExprStar(_))
        )
    })
}

fn collect_distinct_rows(
    select: &Select,
    source: StreamedFrom<'_, '_>,
    scan_limit: Option<usize>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<Row>> {
    let has_wildcard = select
        .projection
        .iter()
        .any(|i| matches!(i, SelectItem::Wildcard { .. }));
    let mut rows: Vec<Row> = Vec::new();
    let mut index: HashMap<u64, Vec<usize>> = HashMap::new();

    source.for_each_row_ref(ctx, |borrowed| {
        if scan_limit.is_some_and(|cap| rows.len() >= cap) {
            return Ok(false);
        }
        if let Some(ref pred) = select.where_clause {
            if !expect_bool_predicate(&eval_expr_ref(pred, borrowed, ctx)?, "WHERE")? {
                return Ok(true);
            }
        }
        let proj_vals = project_borrowed_row(select, has_wildcard, borrowed, ctx)?;
        let h = hash_value_slice(&proj_vals);
        let cands = index.entry(h).or_default();
        let is_dup = cands.iter().any(|&ex_idx| {
            rows.get(ex_idx).is_some_and(|ex| {
                ex.len() == proj_vals.len()
                    && ex
                        .iter()
                        .zip(&proj_vals)
                        .all(|(a, b)| values_distinct_eq(a, b).unwrap_or(false))
            })
        });
        if !is_dup {
            let new_idx = rows.len();
            rows.push(proj_vals);
            cands.push(new_idx);
        }
        Ok(scan_limit.is_none_or(|cap| rows.len() < cap))
    })?;
    Ok(rows)
}

fn project_borrowed_row(
    select: &Select,
    has_wildcard: bool,
    borrowed: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<Row> {
    if has_wildcard {
        let eval_row = borrowed.as_eval_row().into_owned();
        let mut p = project_eval_rows(select, &[eval_row], ctx)?;
        return Ok(p.pop().map_or_else(Vec::new, |r| r.values));
    }
    let mut vals = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        if let SelectItem::Expr { expr, .. } = item {
            vals.push(eval_expr_ref(expr, borrowed, ctx)?);
        }
    }
    Ok(vals)
}

/// Streams a concrete table, chunked CTE, streamable derived subquery, or chunked `CROSS JOIN`
/// straight into O(groups) aggregate accumulators without materializing all source rows in RAM.
pub(super) fn try_stream_grouped_select(
    select: &Select,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<QueryResult>> {
    if select.distinct
        || select.as_kind.is_some()
        || select.qualify.is_some()
        || select.having.is_some()
        || select.from.is_empty()
    {
        return Ok(None);
    }
    let Some(group_exprs) = extract_simple_group_exprs(select.group_by.as_ref()) else {
        return Ok(None);
    };
    validate_unique_from_aliases(&select.from)?;
    let Some((source, schema)) = StreamedFrom::resolve_for_select(select, ctx)? else {
        return Ok(None);
    };
    let schema_row =
        EvalRow::from_schema(Arc::clone(&schema), vec![BqValue::Null; schema.cols.len()]);
    if !group_exprs.iter().all(|e| {
        expr_idents_in_schema(e, &schema)
            && !expr_has_aggregate(e)
            && !matches!(
                infer_expr_type(e, &schema_row, ctx),
                BqType::Array(_) | BqType::Json | BqType::Geography | BqType::UntypedNull
            )
    }) {
        return Ok(None);
    }
    let Some(plan) = plan_stream_projection(select, &group_exprs, &schema, &schema_row, ctx)?
    else {
        return Ok(None);
    };
    let columns = infer_select_columns(select, &schema_row, ctx);
    if columns.is_empty() || columns.iter().any(|c| has_untyped_null(&c.ty)) {
        return Ok(None);
    }
    if has_duplicate_col_name(&columns) {
        return Ok(None);
    }

    let rows = run_streaming_groups(select, &group_exprs, &plan, source, &schema_row, ctx)?;
    Ok(Some(QueryResult::new(columns, rows)))
}

fn has_duplicate_col_name(cols: &[crate::executor::result::QueryColumn]) -> bool {
    for (i, a) in cols.iter().enumerate() {
        for b in cols.iter().skip(i + 1) {
            if a.name.eq_ignore_ascii_case(&b.name) {
                return true;
            }
        }
    }
    false
}

fn extract_simple_group_exprs(clause: Option<&GroupByClause>) -> Option<Vec<&Expr>> {
    match clause {
        None => Some(Vec::new()),
        Some(GroupByClause::All) => None,
        Some(GroupByClause::Items(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let GroupByItem::Expr(e) = item else {
                    return None;
                };
                out.push(e.as_ref());
            }
            Some(out)
        }
    }
}

struct GroupBucket {
    keys: Vec<BqValue>,
    states: Vec<StreamAggState>,
}

fn find_or_insert_group(
    groups: &mut Vec<GroupBucket>,
    index: &mut HashMap<u64, Vec<usize>>,
    gkeys: &mut Vec<BqValue>,
    aggs: &[StreamAggKind<'_>],
) -> usize {
    let h = hash_value_slice(gkeys);
    let cands = index.entry(h).or_default();
    if let Some(idx) = cands.iter().copied().find(|&idx| {
        groups.get(idx).is_some_and(|gb| {
            gb.keys.len() == gkeys.len()
                && gb
                    .keys
                    .iter()
                    .zip(gkeys.iter())
                    .all(|(a, b)| values_distinct_eq(a, b).unwrap_or(false))
        })
    }) {
        gkeys.clear();
        return idx;
    }
    let idx = groups.len();
    let states = aggs.iter().map(StreamAggState::new).collect();
    groups.push(GroupBucket {
        keys: std::mem::take(gkeys),
        states,
    });
    cands.push(idx);
    idx
}

fn run_streaming_groups(
    select: &Select,
    group_exprs: &[&Expr],
    plan: &StreamPlan<'_>,
    source: StreamedFrom<'_, '_>,
    schema_row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<Row>> {
    let mut groups: Vec<GroupBucket> = Vec::new();
    let mut index: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut gkeys = Vec::with_capacity(group_exprs.len());
    if group_exprs.is_empty() {
        groups.push(GroupBucket {
            keys: Vec::new(),
            states: plan.aggs.iter().map(StreamAggState::new).collect(),
        });
    }

    source.for_each_row_ref(ctx, |borrowed| {
        if let Some(ref pred) = select.where_clause {
            if !expect_bool_predicate(&eval_expr_ref(pred, borrowed, ctx)?, "WHERE")? {
                return Ok(true);
            }
        }
        let g_idx = if group_exprs.is_empty() {
            0
        } else {
            gkeys.clear();
            for ge in group_exprs {
                let v = eval_expr_ref(ge, borrowed, ctx)?;
                if matches!(
                    v,
                    BqValue::Array(_) | BqValue::Json(_) | BqValue::Geography(_)
                ) {
                    return Err(BqError::query(format!(
                        "Grouping by expressions of type {} is not allowed",
                        v.infer_type()?
                    )));
                }
                gkeys.push(v);
            }
            find_or_insert_group(&mut groups, &mut index, &mut gkeys, &plan.aggs)
        };
        if let Some(bucket) = groups.get_mut(g_idx) {
            for (kind, state) in plan.aggs.iter().zip(bucket.states.iter_mut()) {
                state.update_row(kind, borrowed, ctx)?;
            }
        }
        Ok(true)
    })?;

    finalize_group_rows(groups, plan, schema_row, ctx)
}

fn finalize_group_rows(
    groups: Vec<GroupBucket>,
    plan: &StreamPlan<'_>,
    schema_row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<Row>> {
    let mut out = Vec::with_capacity(groups.len());
    let mut agg_vals = Vec::with_capacity(plan.aggs.len());
    for bucket in groups {
        agg_vals.clear();
        for (state, kind) in bucket.states.into_iter().zip(&plan.aggs) {
            agg_vals.push(state.finalize(kind)?);
        }
        let sctx = StreamEvalCtx {
            keys: &bucket.keys,
            agg_vals: &agg_vals,
            schema_row,
            exec: ctx,
        };
        let mut row = Vec::with_capacity(plan.slots.len());
        for slot in &plan.slots {
            row.push(eval_stream_expr(slot, &sctx)?);
        }
        out.push(row);
    }
    Ok(out)
}
