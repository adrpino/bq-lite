use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use crate::ast::{Expr, GroupByClause, GroupByItem, Literal, OrderByExpr, Select, SelectItem};
use crate::error::{BqError, BqResult};
use crate::executor::context::{ColMeta, EvalRow, ExecContext, RowRef, RowSchema};
use crate::executor::evaluator::{eval_expr_ref, infer_expr_col_name, values_distinct_eq};
use crate::executor::result::QueryResult;
use crate::storage::Row;
use crate::types::{BqType, BqValue};

use super::agg::expr_has_aggregate;
use super::agg_grouping::{negated_int_literal, unwrap_grouped};
use super::agg_stream_eval::{eval_stream_expr, StreamAggState, StreamEvalCtx};
use super::agg_stream_plan::{plan_stream_projection, StreamAggKind, StreamPlan};
use super::chunk_source::StreamedFrom;
use super::exec_util::{expect_bool_predicate, hash_value_slice};
use super::from_unnest::validate_unique_from_aliases;
use super::project::{has_untyped_null, project_eval_rows};
use super::schema::infer_select_columns;
use super::sort::{apply_order_by, order_by_resolved_by_schema};
use super::type_infer::infer_expr_type;
use super::window::expr_has_window;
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
    order_by: &[OrderByExpr],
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
    validate_unique_from_aliases(&select.from)?;
    let Some((source, schema)) = StreamedFrom::resolve_for_select(select, ctx)? else {
        return Ok(None);
    };
    let schema_row =
        EvalRow::from_schema(Arc::clone(&schema), vec![BqValue::Null; schema.cols.len()]);
    let Some(group_exprs) = resolve_stream_group_exprs(select, &schema_row) else {
        return Ok(None);
    };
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
    let out_schema = if order_by.is_empty() {
        None
    } else {
        let s = RowSchema::from_cols(
            columns
                .iter()
                .map(|c| ColMeta {
                    qualifier: None,
                    name: Arc::from(c.name.as_str()),
                    ty: c.ty.clone(),
                    is_range_var: false,
                })
                .collect(),
        );
        if !order_by_resolved_by_schema(order_by, &s) {
            return Ok(None);
        }
        Some(s)
    };

    let mut rows = run_streaming_groups(select, &group_exprs, &plan, source, &schema_row, ctx)?;
    if let Some(s) = out_schema {
        if !rows.is_empty() {
            let mut eval_rows: Vec<EvalRow> = rows
                .into_iter()
                .map(|vals| EvalRow::from_schema(Arc::clone(&s), vals))
                .collect();
            apply_order_by(&mut eval_rows, order_by, ctx)?;
            rows = eval_rows.into_iter().map(|r| r.values).collect();
        }
    }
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

struct SelectAliasIndex<'a> {
    alias_map: BTreeMap<String, &'a Expr>,
    explicit_aliases: BTreeSet<String>,
    ambiguous_select: BTreeSet<String>,
    proj_exprs: Option<Vec<&'a Expr>>,
}

fn build_select_alias_index(select: &Select) -> SelectAliasIndex<'_> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut raw: Vec<(String, &Expr, bool)> = Vec::new();
    let mut has_wildcard = false;
    let mut proj_exprs = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        match item {
            SelectItem::Expr { expr, alias } => {
                proj_exprs.push(expr.as_ref());
                let is_explicit = alias.is_some();
                let col_name = alias
                    .as_ref()
                    .map(|a| a.value.clone())
                    .or_else(|| infer_expr_col_name(expr));
                if let Some(name) = col_name {
                    let key = name.to_ascii_lowercase();
                    *counts.entry(key.clone()).or_insert(0) += 1;
                    raw.push((key, expr.as_ref(), is_explicit));
                }
            }
            SelectItem::Wildcard { .. } => has_wildcard = true,
        }
    }
    let mut alias_map = BTreeMap::new();
    let mut explicit_aliases = BTreeSet::new();
    let mut ambiguous_select = BTreeSet::new();
    for (k, e, is_explicit) in raw {
        if counts.get(&k).copied().unwrap_or(0) == 1 {
            if is_explicit {
                explicit_aliases.insert(k.clone());
            }
            alias_map.insert(k, e);
        } else {
            ambiguous_select.insert(k);
        }
    }
    SelectAliasIndex {
        alias_map,
        explicit_aliases,
        ambiguous_select,
        proj_exprs: (!has_wildcard).then_some(proj_exprs),
    }
}

fn resolve_stream_group_exprs<'a>(
    select: &'a Select,
    schema_row: &EvalRow,
) -> Option<Vec<&'a Expr>> {
    match select.group_by.as_ref() {
        None => Some(Vec::new()),
        Some(GroupByClause::All) => {
            let mut keys = Vec::new();
            for item in &select.projection {
                let SelectItem::Expr { expr, .. } = item else {
                    return None;
                };
                if !expr_has_aggregate(expr) && !expr_has_window(expr) {
                    keys.push(unwrap_grouped(expr));
                }
            }
            Some(keys)
        }
        Some(GroupByClause::Items(items)) => {
            let idx = build_select_alias_index(select);
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let GroupByItem::Expr(e) = item else {
                    return None;
                };
                out.push(resolve_single_stream_gb_expr(e, &idx, schema_row)?);
            }
            Some(out)
        }
    }
}

fn resolve_single_stream_gb_expr<'a>(
    expr: &'a Expr,
    idx: &SelectAliasIndex<'a>,
    schema_row: &EvalRow,
) -> Option<&'a Expr> {
    let inner = unwrap_grouped(expr);
    if let Expr::Literal(Literal::Int(pos)) = inner {
        let proj = idx.proj_exprs.as_ref()?;
        let pos_idx = usize::try_from(*pos - 1).ok()?;
        return proj.get(pos_idx).map(|e| unwrap_grouped(e));
    }
    if negated_int_literal(inner).is_some() {
        // `GROUP BY -1` is an out-of-range ordinal in BigQuery, not a constant key: the
        // materialized path raises the analysis error.
        return None;
    }
    if let Expr::Ident(id) = inner {
        let lower = id.value.to_ascii_lowercase();
        if idx.ambiguous_select.contains(&lower) {
            return None;
        }
        let unambiguous_in_from = matches!(schema_row.resolve_ident(&id.value), Ok(Some(_)));
        if idx.explicit_aliases.contains(&lower) || !unambiguous_in_from {
            if let Some(aliased) = idx.alias_map.get(&lower) {
                return Some(unwrap_grouped(aliased));
            }
        }
    }
    Some(inner)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;

    #[test]
    fn left_join_groupby_alias_order_by_uses_streaming_path() {
        let mut engine = Engine::new();
        engine.exec("CREATE SCHEMA ds").unwrap();
        engine
            .exec("CREATE TABLE ds.a AS SELECT id, MOD(id, 10) AS k FROM UNNEST(GENERATE_ARRAY(1, 20)) AS id")
            .unwrap();
        engine
            .exec(
                "CREATE TABLE ds.b AS SELECT k, k * 3 AS v FROM UNNEST(GENERATE_ARRAY(0, 4)) AS k",
            )
            .unwrap();
        let sql = "SELECT MOD(a.k, 5) AS bucket, COUNT(*) AS rows_cnt, COUNT(b.v) AS matched, SUM(COALESCE(b.v, 0)) AS total FROM ds.a LEFT JOIN ds.b ON a.k = b.k GROUP BY bucket ORDER BY bucket";
        let stmt = crate::parser::parse_script(sql).unwrap();
        let crate::ast::Statement::Query(q) = &stmt[0] else {
            panic!("expected query");
        };
        let crate::ast::SetExpr::Select(sel) = &q.body else {
            panic!("expected select");
        };
        let ctx = ExecContext::new(engine.catalog(), engine.storage());
        let res = try_stream_grouped_select(sel, &q.order_by, &ctx).unwrap();
        assert!(
            res.is_some(),
            "expected try_stream_grouped_select to handle LEFT JOIN + GROUP BY alias + ORDER BY"
        );
    }
}
