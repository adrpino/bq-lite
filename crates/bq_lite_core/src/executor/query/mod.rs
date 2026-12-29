mod agg;
mod agg_approx;
mod agg_array;
mod agg_batch;
mod agg_builtins;
mod agg_eval;
mod agg_grouping;
mod agg_hll;
mod agg_stream;
mod agg_stream_eval;
mod agg_stream_fuse;
mod agg_stream_plan;
mod agg_top;
mod bucket_eval;
mod chunk_source;
mod correlated_check;
mod correlated_scope;
mod cross_stream;
mod cte;
mod cte_inline;
mod cte_refs;
mod exec_util;
pub(in crate::executor) use agg_hll::eval_hll_extract;
pub(in crate::executor) use exec_util::hash_row_cols;
pub(in crate::executor) use qualify_alias::any_child_expr;
mod from;
mod from_unnest;
mod governance;
mod join_stream;
mod join_stream_exec;
mod join_stream_probe;
mod joins;
mod joins_equi;
mod joins_equi_side;
mod joins_hash;
mod joins_hash_or;
mod joins_using;
mod joins_using_types;
mod key_types;
mod pipe;
mod pipe_ops;
mod pivot;
mod project;
mod qualify_alias;
mod schema;
mod set_ops;
mod sort;
mod sort_stream;
mod stream_sink;
mod tvf;
mod type_infer;
mod unnest_independence;
mod unnest_stream;
mod unpivot;
mod window;
mod window_agg;
mod window_agg_queue;
mod window_agg_sliding;
mod window_dedup;
mod window_dedup_match;
mod window_dedup_prune;
mod window_fns;
mod window_frames;
mod window_percentile;

use crate::ast::{Expr, OrderByExpr, Query, Select, SelectAsKind, SelectItem, SetExpr};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext};
use crate::executor::evaluator::{check_columns, check_select, eval_expr};
use crate::executor::result::{QueryColumn, QueryResult};
use crate::types::{BqType, BqValue};

pub(in crate::executor) use self::schema::{
    infer_query_columns as infer_query_columns_public,
    infer_select_columns as infer_select_columns_public,
};
pub(in crate::executor) use self::stream_sink::try_stream_query_rows;
pub(in crate::executor) use self::type_infer::infer_expr_type as infer_expr_type_public;
pub(in crate::executor) use bucket_eval::{
    eval_grouped_bucket_expr, eval_limit_offset_bounds_public, eval_non_agg_bucket,
    expr_has_window_public, select_has_windows_public, select_uses_grouping_public,
};
pub(in crate::executor) use cte::eval_with_clause as eval_with_clause_public;
pub(in crate::executor) use from::{
    eval_from_clause as eval_from_clause_public,
    eval_from_clause_with_schema as eval_from_clause_with_schema_public,
    eval_table_factor_standalone as eval_table_factor_public,
};
pub(in crate::executor) use joins_hash::{
    extract_equi_plan, fast_values_match, value_to_join_key_for_op, EquiJoinPlan, EquiOp, JoinKey,
    KeySlot,
};

use agg::{execute_grouped_select_with_order, select_uses_grouping};
use cte::eval_with_clause;
use from::eval_from_clause_with_filter;
use pipe::execute_query_with_pipes;
use project::has_untyped_null;
pub(in crate::executor) use project::project_eval_rows;
use schema::infer_select_columns;
use set_ops::{execute_set_op, literal_columns};
use sort::{
    apply_limit_offset, apply_order_by, apply_order_by_with_source, eval_limit_offset_bounds,
    merge_proj_and_source, order_by_resolved_by_projection,
};
use window::{apply_windows, execute_grouped_with_windows, select_has_windows};

pub(super) fn execute_query(query: &Query, ctx: &ExecContext<'_>) -> BqResult<QueryResult> {
    if ctx.outer_rows.is_empty() {
        correlated_check::validate_correlated_subqueries(query)?;
    }
    let rewritten = cte_inline::inline_single_use_dedup_ctes(query);
    let query = rewritten.as_ref().unwrap_or(query);
    let mut local_ctx = ExecContext {
        catalog: ctx.catalog,
        storage: ctx.storage,
        ctes: ctx.ctes.clone(),
        params: ctx.params.clone(),
        positional_params: ctx.positional_params.clone(),
        vars: ctx.vars.clone(),
        var_types: ctx.var_types.clone(),
        sys_vars: ctx.sys_vars.clone(),
        outer_rows: ctx.outer_rows.clone(),
        now: ctx.now,
        governance: ctx.governance.clone(),
        impure: ctx.impure,
        subquery_cache: std::cell::RefCell::default(),
        active_frames: std::cell::RefCell::new(ctx.active_frames.borrow().clone()),
    };
    if let Some(ref with) = query.with {
        eval_with_clause(with, Some(query), &mut local_ctx)?;
    }

    if !query.pipe_ops.is_empty() {
        return execute_query_with_pipes(query, &mut local_ctx);
    }

    if let SetExpr::Select(ref sel) = query.body {
        execute_select_full(
            sel,
            &query.order_by,
            query.limit.as_ref(),
            query.offset.as_ref(),
            &local_ctx,
        )
    } else {
        let mut res = execute_set_expr(&query.body, &local_ctx)?;
        if !query.order_by.is_empty() || query.limit.is_some() || query.offset.is_some() {
            let mut eval_rows = EvalRow::from_query_result(None, &res);
            if !query.order_by.is_empty() {
                apply_order_by(&mut eval_rows, &query.order_by, &local_ctx)?;
            }
            apply_limit_offset(
                &mut eval_rows,
                query.limit.as_ref(),
                query.offset.as_ref(),
                &local_ctx,
            )?;
            res.rows = eval_rows.into_iter().map(|r| r.values).collect();
        }
        Ok(res)
    }
}

pub(super) fn execute_set_expr(expr: &SetExpr, ctx: &ExecContext<'_>) -> BqResult<QueryResult> {
    match expr {
        SetExpr::Select(sel) => execute_select(sel, ctx),
        SetExpr::Query(q) => execute_query(q, ctx),
        SetExpr::SetOperation {
            op,
            quantifier,
            correspondence,
            left,
            right,
        } => {
            let l = execute_set_expr(left, ctx)?;
            let r = execute_set_expr(right, ctx)?;
            let l_lits = literal_columns(left);
            let r_lits = literal_columns(right);
            execute_set_op(*op, *quantifier, correspondence, l, r, (&l_lits, &r_lits))
        }
        SetExpr::Values(rows_expr) => eval_values_expr(rows_expr, ctx),
    }
}

fn eval_values_expr(rows_expr: &[Vec<Expr>], ctx: &ExecContext<'_>) -> BqResult<QueryResult> {
    let empty = EvalRow::default();
    let mut rows = Vec::with_capacity(rows_expr.len());
    for row_e in rows_expr {
        let vals = row_e
            .iter()
            .map(|e| eval_expr(e, &empty, ctx))
            .collect::<BqResult<Vec<_>>>()?;
        rows.push(vals);
    }
    let cols = rows
        .first()
        .map(|r| {
            r.iter()
                .enumerate()
                .map(|(i, v)| {
                    QueryColumn::new(
                        format!("f{i}_"),
                        v.infer_type().unwrap_or(BqType::UntypedNull),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(QueryResult::new(cols, rows))
}

fn execute_select(select: &Select, ctx: &ExecContext<'_>) -> BqResult<QueryResult> {
    execute_select_full(select, &[], None, None, ctx)
}

fn compute_early_scan_limit(
    select: &Select,
    order_by: &[OrderByExpr],
    limit: Option<&Expr>,
    offset: Option<&Expr>,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<usize>> {
    let eligible = order_by.is_empty()
        && !select.distinct
        && select.qualify.is_none()
        && (limit.is_some() || offset.is_some())
        && !select_uses_grouping(select)
        && !select_has_windows(select);
    if !eligible {
        return Ok(None);
    }
    let (skip, take) = eval_limit_offset_bounds(limit, offset, ctx)?;
    Ok(take.map(|t| skip.saturating_add(t)))
}

fn validate_select_clauses(
    select: &Select,
    order_by: &[OrderByExpr],
    has_grouping: bool,
    has_windows: bool,
    ctx: &ExecContext<'_>,
) -> BqResult<()> {
    for item in &select.projection {
        if let SelectItem::Wildcard { replace, .. } = item {
            if replace.iter().any(|r| window::expr_has_window(&r.expr)) {
                return Err(BqError::query(
                    "Cannot use analytic functions inside SELECT * REPLACE",
                ));
            }
        }
    }
    if select.from.is_empty() {
        if select.where_clause.is_some() {
            return Err(BqError::query(
                "Query without FROM clause cannot have a WHERE clause",
            ));
        }
        if select.qualify.is_some() {
            return Err(BqError::query(
                "Query without FROM clause cannot have a QUALIFY clause",
            ));
        }
        if !order_by.is_empty() {
            return Err(BqError::query(
                "Query without FROM clause cannot have an ORDER BY clause",
            ));
        }
        if has_grouping {
            return Err(BqError::query(
                "Aggregate function not allowed in SELECT without FROM clause",
            ));
        }
        if has_windows {
            return Err(BqError::query(
                "Analytic function not allowed in SELECT without FROM clause",
            ));
        }
    }
    if select.qualify.is_some() && !has_windows {
        return Err(BqError::query(
            "The QUALIFY clause requires analytic function to be present",
        ));
    }
    if select.distinct {
        if order_by.iter().any(|ob| window::expr_has_window(&ob.expr)) {
            return Err(BqError::query(
                "Analytic function not allowed in ORDER BY clause after SELECT DISTINCT",
            ));
        }
        if order_by.iter().any(|ob| agg::expr_has_aggregate(&ob.expr)) {
            return Err(BqError::query(
                "Aggregate function not allowed in ORDER BY clause after SELECT DISTINCT",
            ));
        }
    }
    check_select(select, order_by, &EvalRow::default(), ctx)
}

fn execute_select_full(
    select: &Select,
    order_by: &[OrderByExpr],
    limit: Option<&Expr>,
    offset: Option<&Expr>,
    ctx: &ExecContext<'_>,
) -> BqResult<QueryResult> {
    let has_grouping = select_uses_grouping(select);
    let order_has_windows = order_by.iter().any(|ob| window::expr_has_window(&ob.expr));
    let has_windows = select_has_windows(select) || order_has_windows;
    validate_select_clauses(select, order_by, has_grouping, has_windows, ctx)?;
    let scan_limit = compute_early_scan_limit(select, order_by, limit, offset, ctx)?;
    if let Some(res) = try_execute_streaming_select(
        select,
        order_by,
        limit,
        offset,
        scan_limit,
        has_grouping,
        has_windows,
        ctx,
    )? {
        return Ok(res);
    }
    let (mut rows, schema_row, remaining_where) = eval_select_from(select, scan_limit, ctx)?;
    check_columns(select, order_by, &schema_row, ctx)?;
    ctx.record_rows_scanned(u64::try_from(rows.len()).unwrap_or(u64::MAX));
    if !remaining_where.is_empty() {
        let mut filtered = Vec::new();
        for row in rows {
            ctx.check_cancelled()?;
            let mut keep = true;
            for pred in &remaining_where {
                if !exec_util::expect_bool_predicate(&eval_expr(pred, &row, ctx)?, "WHERE")? {
                    keep = false;
                    break;
                }
            }
            if keep {
                filtered.push(row);
            }
        }
        rows = filtered;
    }

    let (mut projected, mut qualify_src, effective_order) = if has_grouping {
        ctx.enter_stage_kind(crate::executor::query_plan::StageKind::Aggregate);
        if has_windows {
            execute_grouped_with_windows(select, order_by, &rows, &schema_row, ctx)?
        } else {
            execute_grouped_select_with_order(select, order_by, &rows, &schema_row, ctx)?
        }
    } else if has_windows {
        execute_windowed_select(select, order_by, order_has_windows, rows, &schema_row, ctx)?
    } else {
        let out = project_eval_rows(select, &rows, ctx)?;
        let keep_src = select.qualify.is_some()
            || (!order_by.is_empty() && !order_by_resolved_by_projection(order_by, &out));
        let (p, s) = if keep_src {
            filter_qualify_with_src(select, out, rows, ctx)?
        } else {
            drop(rows);
            (out, Vec::new())
        };
        (p, s, order_by.to_vec())
    };

    if select.distinct {
        let (deduped_proj, _) =
            dedup_eval_rows_with_sources(projected, std::mem::take(&mut qualify_src))?;
        projected = deduped_proj;
    }

    if effective_order.is_empty() {
        apply_limit_offset(&mut projected, limit, offset, ctx)?;
    } else {
        let (skip, take) = eval_limit_offset_bounds(limit, offset, ctx)?;
        let top_k = take.map(|t| skip.saturating_add(t));
        apply_order_by_with_source(&mut projected, &qualify_src, &effective_order, top_k, ctx)?;
        if let Some(k) = top_k {
            projected.truncate(k);
        }
        if skip > 0 {
            projected.drain(..skip.min(projected.len()));
        }
        if let Some(lim) = take {
            projected.truncate(lim);
        }
    }

    build_select_result(select, projected, &schema_row, ctx)
}

fn eval_select_from<'a>(
    select: &'a Select,
    scan_limit: Option<usize>,
    ctx: &ExecContext<'_>,
) -> BqResult<window_dedup::DedupFromOut<'a>> {
    if let Some(deduped) = window_dedup::try_eval_derived_dedup_from(select, ctx)? {
        return Ok(deduped);
    }
    eval_from_clause_with_filter(&select.from, select.where_clause.as_ref(), scan_limit, ctx)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Dispatches Phase C/D1 streaming fast-paths for UNNEST, QUALIFY dedupe, GROUP BY, DISTINCT, and Top-K"
)]
fn try_execute_streaming_select(
    select: &Select,
    order_by: &[OrderByExpr],
    limit: Option<&Expr>,
    offset: Option<&Expr>,
    scan_limit: Option<usize>,
    has_grouping: bool,
    has_windows: bool,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<QueryResult>> {
    if !has_grouping && !has_windows && select.qualify.is_none() {
        if order_by.is_empty() {
            if select.distinct {
                let (skip, take) = eval_limit_offset_bounds(limit, offset, ctx)?;
                let cap = take.map(|t| skip.saturating_add(t));
                if let Some(mut qr) = agg_stream::try_stream_distinct_select(select, cap, ctx)? {
                    if skip > 0 {
                        qr.rows.drain(..skip.min(qr.rows.len()));
                    }
                    if let Some(lim) = take {
                        qr.rows.truncate(lim);
                    }
                    return Ok(Some(qr));
                }
            }
            if let Some((mut projected, schema_row)) =
                unnest_stream::try_stream_unnest_select(select, scan_limit, ctx)?
            {
                if select.distinct {
                    let (deduped_proj, _) = dedup_eval_rows_with_sources(projected, Vec::new())?;
                    projected = deduped_proj;
                }
                apply_limit_offset(&mut projected, limit, offset, ctx)?;
                return build_select_result(select, projected, &schema_row, ctx).map(Some);
            }
            if let Some((mut projected, schema_row)) =
                cross_stream::try_stream_cross_select(select, scan_limit, ctx)?
            {
                if select.distinct {
                    let (deduped_proj, _) = dedup_eval_rows_with_sources(projected, Vec::new())?;
                    projected = deduped_proj;
                }
                apply_limit_offset(&mut projected, limit, offset, ctx)?;
                return build_select_result(select, projected, &schema_row, ctx).map(Some);
            }
            if let Some(qr) = join_stream_exec::try_stream_join_select(select, limit, offset, ctx)?
            {
                return Ok(Some(qr));
            }
        } else if !select.distinct && limit.is_some() {
            if let Some(qr) =
                sort_stream::try_stream_top_k_select(select, order_by, limit, offset, ctx)?
            {
                return Ok(Some(qr));
            }
        }
    }
    if has_grouping && !has_windows {
        if let Some(mut qr) = agg_stream::try_stream_grouped_select(select, order_by, ctx)? {
            let (skip, take) = eval_limit_offset_bounds(limit, offset, ctx)?;
            if skip > 0 {
                qr.rows.drain(..skip.min(qr.rows.len()));
            }
            if let Some(lim) = take {
                qr.rows.truncate(lim);
            }
            return Ok(Some(qr));
        }
    }
    if !has_grouping && has_windows && order_by.is_empty() && select.qualify.is_some() {
        let (skip, take) = eval_limit_offset_bounds(limit, offset, ctx)?;
        let mut rows = Vec::new();
        let mut seen = 0_usize;
        if let Some(cols) = window_dedup::try_stream_qualify_dedup(select, ctx, |row| {
            let cur = seen;
            seen = seen.saturating_add(1);
            if cur >= skip && take.is_none_or(|lim| rows.len() < lim) {
                rows.push(row);
            }
            Ok(())
        })? {
            return Ok(Some(QueryResult::new(cols, rows)));
        }
    }
    Ok(None)
}

fn execute_windowed_select(
    select: &Select,
    order_by: &[OrderByExpr],
    order_has_windows: bool,
    rows: Vec<EvalRow>,
    schema_row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<agg::GroupedSelectOut> {
    let (rewritten, mut aug_rows) = apply_windows(select, rows, schema_row, ctx)?;
    let mut eff_order = order_by.to_vec();
    if order_has_windows {
        let mut ob_exprs: Vec<Expr> = eff_order.iter().map(|o| o.expr.clone()).collect();
        window::apply_windows_to_exprs(&mut ob_exprs, &select.window, &mut aug_rows, ctx)?;
        for (o, e) in eff_order.iter_mut().zip(ob_exprs) {
            o.expr = e;
        }
    }
    let out = project_eval_rows(&rewritten, &aug_rows, ctx)?;
    let keep_src = rewritten.qualify.is_some()
        || (!eff_order.is_empty() && !order_by_resolved_by_projection(&eff_order, &out));
    let (p, s) = if keep_src {
        filter_qualify_with_src(&rewritten, out, aug_rows, ctx)?
    } else {
        drop(aug_rows);
        (out, Vec::new())
    };
    Ok((p, s, eff_order))
}

fn dedup_eval_rows_with_sources(
    projected: Vec<EvalRow>,
    qualify_src: Vec<EvalRow>,
) -> BqResult<(Vec<EvalRow>, Vec<EvalRow>)> {
    for row in &projected {
        for col in row.iter_cols() {
            let ty = col.value.infer_type().unwrap_or_else(|_| col.ty.clone());
            key_types::check_distinct_column(col.name, &ty)?;
        }
    }
    let mut out_proj: Vec<EvalRow> = Vec::with_capacity(projected.len());
    let mut out_src: Vec<EvalRow> = Vec::with_capacity(qualify_src.len());
    let mut index: std::collections::HashMap<u64, Vec<usize>> =
        std::collections::HashMap::with_capacity(projected.len());
    let mut src_iter = qualify_src.into_iter();
    for prow in projected {
        let srow_opt = src_iter.next();
        let h = exec_util::hash_value_slice(&prow.values);
        let cands = index.entry(h).or_default();
        let mut dup = false;
        for &ex_idx in cands.iter() {
            if let Some(existing) = out_proj.get(ex_idx) {
                if existing.values.len() == prow.values.len()
                    && existing.values.iter().zip(&prow.values).all(|(ev, kv)| {
                        crate::executor::evaluator::values_distinct_eq(ev, kv).unwrap_or(false)
                    })
                {
                    dup = true;
                    break;
                }
            }
        }
        if !dup {
            let new_idx = out_proj.len();
            out_proj.push(prow);
            cands.push(new_idx);
            if let Some(srow) = srow_opt {
                out_src.push(srow);
            }
        }
    }
    Ok((out_proj, out_src))
}

pub(super) fn filter_qualify_with_src(
    select: &Select,
    projected: Vec<EvalRow>,
    source_rows: Vec<EvalRow>,
    ctx: &ExecContext<'_>,
) -> BqResult<(Vec<EvalRow>, Vec<EvalRow>)> {
    let Some(ref qualify) = select.qualify else {
        return Ok((projected, source_rows));
    };
    let mut out_proj = Vec::new();
    let mut out_src = Vec::new();
    for (proj_row, src_row) in projected.into_iter().zip(source_rows) {
        let combined = merge_proj_and_source(&proj_row, &src_row);
        let qval = eval_expr(qualify, &combined, ctx)?;
        if exec_util::expect_bool_predicate(&qval, "QUALIFY")? {
            out_proj.push(proj_row);
            out_src.push(src_row);
        }
    }
    Ok((out_proj, out_src))
}

fn build_select_result(
    select: &Select,
    projected: Vec<EvalRow>,
    schema_row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<QueryResult> {
    if projected.is_empty() {
        let cols = infer_select_columns(select, schema_row, ctx);
        return Ok(QueryResult::new(cols, Vec::new()));
    }
    match select.as_kind {
        Some(SelectAsKind::Struct) => {
            let rows = projected
                .into_iter()
                .map(|r| vec![r.to_struct_value()])
                .collect::<Vec<_>>();
            let ty = rows
                .first()
                .and_then(|r| r.first())
                .map_or(Ok(BqType::UntypedNull), BqValue::infer_type)?;
            Ok(QueryResult::new(vec![QueryColumn::new("f0_", ty)], rows))
        }
        Some(SelectAsKind::Value) => {
            let mut rows = Vec::with_capacity(projected.len());
            for r in projected {
                if r.values.len() != 1 {
                    return Err(BqError::query(
                        "SELECT AS VALUE requires exactly 1 expression",
                    ));
                }
                rows.push(r.values);
            }
            let ty = rows
                .first()
                .and_then(|r| r.first())
                .map_or(Ok(BqType::UntypedNull), BqValue::infer_type)?;
            Ok(QueryResult::new(vec![QueryColumn::new("f0_", ty)], rows))
        }
        None => build_tabular_result(projected),
    }
}

fn build_tabular_result(projected: Vec<EvalRow>) -> BqResult<QueryResult> {
    let Some(first) = projected.first() else {
        return Ok(QueryResult::new(Vec::new(), Vec::new()));
    };
    let all_same_schema = projected
        .iter()
        .skip(1)
        .all(|r| std::sync::Arc::ptr_eq(&r.schema, &first.schema));
    if all_same_schema {
        let cols: Vec<QueryColumn> = first
            .schema
            .cols
            .iter()
            .map(|c| QueryColumn::new(c.name.as_ref().to_owned(), c.ty.clone()))
            .collect();
        let rows: Vec<Vec<BqValue>> = projected.into_iter().map(|r| r.values).collect();
        return Ok(QueryResult::new(cols, rows));
    }
    let mut cols: Vec<QueryColumn> = first
        .schema
        .cols
        .iter()
        .map(|c| QueryColumn::new(c.name.as_ref().to_owned(), c.ty.clone()))
        .collect();
    for (idx, col) in cols.iter_mut().enumerate() {
        for r in &projected {
            if let Some(meta) = r.schema.cols.get(idx) {
                if meta.ty != col.ty {
                    if let Ok(sup) =
                        crate::types::coercion::common_supertype(&[col.ty.clone(), meta.ty.clone()])
                    {
                        col.ty = sup;
                    }
                }
            }
        }
        if has_untyped_null(&col.ty) {
            if let Some(found) = projected
                .iter()
                .filter_map(|r| r.schema.cols.get(idx))
                .find(|c| !has_untyped_null(&c.ty))
            {
                col.ty = found.ty.clone();
            }
        }
    }
    let mut rows = Vec::with_capacity(projected.len());
    for r in projected {
        let mut out_row = Vec::with_capacity(r.values.len());
        for ((meta, val), target_col) in r.schema.cols.iter().zip(r.values).zip(&cols) {
            let coerced = if !val.is_null()
                && meta.ty != target_col.ty
                && crate::types::coercion::can_implicitly_coerce(&meta.ty, &target_col.ty)
            {
                crate::types::coercion::coerce_value(val, &target_col.ty)?
            } else {
                val
            };
            out_row.push(coerced);
        }
        rows.push(out_row);
    }
    Ok(QueryResult::new(cols, rows))
}
