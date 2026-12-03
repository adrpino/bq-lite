use std::collections::BTreeSet;

use crate::ast::{Cte, Expr, Query, SetExpr, SetOpKind, SetQuantifier, WithClause};
use crate::error::{BqError, BqResult};
use crate::executor::context::{CteData, EvalRow, ExecContext};
use crate::executor::result::QueryResult;
use crate::storage::TempChunkArena;
use crate::types::coercion::{coerce_value, common_supertype};
use crate::types::BqValue;

use super::cte_refs::{
    collect_query_outer_refs, collect_query_table_refs, query_references_table,
    set_expr_references_table,
};
use super::set_ops::{dedup_rows, rows_equal};
use super::stream_sink::try_stream_query_rows;
use super::{execute_query, execute_set_expr};

const MAX_CTE_RECURSION: usize = 100;

pub(in crate::executor) fn eval_with_clause(
    with: &WithClause,
    enclosing_query: Option<&Query>,
    ctx: &mut ExecContext<'_>,
) -> BqResult<()> {
    let mut seen_names = BTreeSet::new();
    for cte in &with.ctes {
        let lower = cte.name.value.to_ascii_lowercase();
        if !seen_names.insert(lower) {
            return Err(BqError::query(format!(
                "Duplicate alias {} for WITH subquery",
                cte.name.value
            )));
        }
    }
    let needed = enclosing_query.map(|q| compute_referenced_ctes(with, q));
    let order = if with.recursive {
        topo_order_ctes(&with.ctes)
    } else {
        (0..with.ctes.len()).collect()
    };
    let mut visible_ctes: BTreeSet<String> = ctx.ctes.keys().cloned().collect();
    if with.recursive {
        for cte in &with.ctes {
            visible_ctes.insert(cte.name.value.to_ascii_lowercase());
        }
    }
    for idx in order {
        let Some(cte) = with.ctes.get(idx) else {
            continue;
        };
        let key = cte.name.value.to_ascii_lowercase();
        let is_self_rec = with.recursive && query_references_table(&cte.query, &key);
        if !is_self_rec && cte.depth_spec.is_some() {
            return Err(BqError::query(format!(
                "Recursion depth modifier is not allowed for non-recursive CTE named {}",
                cte.name.value
            )));
        }
        if needed.as_ref().is_some_and(|set| !set.contains(&key)) {
            validate_unused_cte_tables(&cte.query, &visible_ctes, ctx)?;
            visible_ctes.insert(key);
            continue;
        }
        let cte_data = if is_self_rec {
            let mut qr = eval_recursive_cte(cte, ctx)?;
            apply_cte_col_aliases(cte, &mut qr.columns)?;
            CteData::in_memory(qr)
        } else {
            eval_non_recursive_cte(cte, ctx)?
        };
        visible_ctes.insert(key.clone());
        ctx.ctes.insert(key, cte_data);
    }
    Ok(())
}

fn apply_cte_col_aliases(
    cte: &Cte,
    cols: &mut [crate::executor::result::QueryColumn],
) -> BqResult<()> {
    if !cte.columns.is_empty() {
        if cte.columns.len() != cols.len() {
            return Err(BqError::query(format!(
                "CTE '{}' column count mismatch",
                cte.name.value
            )));
        }
        for (col, alias) in cols.iter_mut().zip(&cte.columns) {
            col.name.clone_from(&alias.value);
        }
    }
    Ok(())
}

fn eval_non_recursive_cte(cte: &Cte, ctx: &ExecContext<'_>) -> BqResult<CteData> {
    let arena = TempChunkArena::new(ctx.storage.chunk_store());
    let mut writer = arena.begin_writer(ctx.now);
    if let Some(mut cols) = try_stream_query_rows(&cte.query, ctx, |row| writer.push_row(row))? {
        apply_cte_col_aliases(cte, &mut cols)?;
        return match writer.try_into_in_memory() {
            Ok(rows) => Ok(CteData::in_memory(QueryResult::new(cols, rows))),
            Err(w) => {
                let snap = w.finish()?;
                Ok(CteData::Chunked {
                    columns: cols.into(),
                    snapshot: std::sync::Arc::new(snap),
                    arena,
                })
            }
        };
    }
    let mut qr = execute_query(&cte.query, ctx)?;
    apply_cte_col_aliases(cte, &mut qr.columns)?;
    if qr.estimated_bytes() >= crate::storage::chunk_codec::MAX_CHUNK_BYTES {
        let mut w = arena.begin_writer(ctx.now);
        for row in qr.rows {
            w.push_row(row)?;
        }
        let snap = w.finish()?;
        return Ok(CteData::Chunked {
            columns: qr.columns.into(),
            snapshot: std::sync::Arc::new(snap),
            arena,
        });
    }
    Ok(CteData::in_memory(qr))
}

fn validate_unused_cte_tables(
    query: &Query,
    visible_ctes: &BTreeSet<String>,
    ctx: &ExecContext<'_>,
) -> BqResult<()> {
    let mut inner_visible = visible_ctes.clone();
    if let Some(ref inner_with) = query.with {
        for c in &inner_with.ctes {
            inner_visible.insert(c.name.value.to_ascii_lowercase());
        }
    }
    let mut refs = BTreeSet::new();
    collect_query_table_refs(query, &mut refs);
    for tname in refs {
        if inner_visible.contains(&tname) {
            continue;
        }
        let temp_ref =
            crate::catalog::TableRef::new(ctx.catalog.default_project(), "__temp", &tname);
        if ctx.catalog.get_table(&temp_ref).is_ok() {
            continue;
        }
        let obj = crate::ast::ObjectName {
            parts: tname.split('.').map(crate::ast::Ident::unquoted).collect(),
        };
        if let Ok(tref) = ctx.catalog.resolve_table_name(&obj) {
            if tref.table.ends_with('*') || ctx.catalog.get_table(&tref).is_ok() {
                continue;
            }
        }
        if tname.contains("information_schema") || tname.contains("__tables__") {
            continue;
        }
        return Err(BqError::not_found(format!("Table not found: {tname}")));
    }
    Ok(())
}

fn compute_referenced_ctes(with: &WithClause, query: &Query) -> BTreeSet<String> {
    let mut reachable = BTreeSet::new();
    collect_query_outer_refs(query, &mut reachable);
    // Transitively pull in CTEs referenced by reachable CTEs (fixed-point handles forward/recursive chains).
    loop {
        let before = reachable.len();
        for cte in &with.ctes {
            let key = cte.name.value.to_ascii_lowercase();
            if reachable.contains(&key) {
                collect_query_table_refs(&cte.query, &mut reachable);
            }
        }
        if reachable.len() == before {
            break;
        }
    }
    reachable
}

fn topo_order_ctes(ctes: &[Cte]) -> Vec<usize> {
    let names: Vec<String> = ctes
        .iter()
        .map(|c| c.name.value.to_ascii_lowercase())
        .collect();
    let mut deps: Vec<BTreeSet<usize>> = Vec::with_capacity(ctes.len());
    for (i, cte) in ctes.iter().enumerate() {
        let mut refs = BTreeSet::new();
        collect_query_table_refs(&cte.query, &mut refs);
        let mut d = BTreeSet::new();
        for (j, other_name) in names.iter().enumerate() {
            if i != j && refs.contains(other_name) {
                d.insert(j);
            }
        }
        deps.push(d);
    }
    let mut visited = vec![false; ctes.len()];
    let mut out = Vec::with_capacity(ctes.len());
    for _ in 0..ctes.len() {
        let next = (0..ctes.len()).find(|&i| {
            !visited.get(i).copied().unwrap_or(true)
                && deps
                    .get(i)
                    .is_none_or(|ds| ds.iter().all(|&d| visited.get(d).copied().unwrap_or(false)))
        });
        let pick = next.unwrap_or_else(|| {
            (0..ctes.len())
                .find(|&i| !visited.get(i).copied().unwrap_or(true))
                .unwrap_or(0)
        });
        if let Some(slot) = visited.get_mut(pick) {
            *slot = true;
        }
        out.push(pick);
    }
    out
}

struct RecursiveParts<'a> {
    quantifier: SetQuantifier,
    by_name: bool,
    base_qr: QueryResult,
    rec_term: RecTerm<'a>,
}

struct DepthBounds {
    alias: Option<String>,
    min_depth: Option<i64>,
    max_depth: Option<i64>,
}

fn eval_recursive_cte(cte: &Cte, ctx: &ExecContext<'_>) -> BqResult<QueryResult> {
    let key = cte.name.value.to_ascii_lowercase();
    let empty_outer = EvalRow::default();
    let mut inner_ctx = ctx.with_outer(&empty_outer);
    if let Some(ref inner_with) = cte.query.with {
        eval_with_clause(inner_with, None, &mut inner_ctx)?;
    }
    let Some(parts) = split_recursive_query(&cte.query, &key, &inner_ctx)? else {
        return execute_query(&cte.query, ctx);
    };
    let bounds = resolve_depth_bounds(cte, &inner_ctx)?;
    let mut accumulated = parts.base_qr;
    if !cte.columns.is_empty() && cte.columns.len() == accumulated.columns.len() {
        for (col, alias) in accumulated.columns.iter_mut().zip(&cte.columns) {
            col.name.clone_from(&alias.value);
        }
    }
    if parts.quantifier == SetQuantifier::Distinct {
        accumulated.rows = dedup_rows(accumulated.rows)?;
    }
    let mut row_depths = vec![0_i64; accumulated.rows.len()];
    let mut delta = accumulated.clone();
    let iter_limit = match bounds.max_depth {
        Some(m) => {
            let max_allowed = i64::try_from(MAX_CTE_RECURSION).unwrap_or(i64::MAX);
            if m > max_allowed {
                return Err(BqError::semantic(format!(
                    "Recursive CTE '{}' WITH DEPTH upper bound ({m}) exceeds maximum iteration limit ({MAX_CTE_RECURSION})",
                    cte.name.value
                )));
            }
            usize::try_from(m.max(0)).unwrap_or(0)
        }
        None => MAX_CTE_RECURSION,
    };
    for iter in 0..iter_limit {
        if iter > 0 && delta.rows.is_empty() {
            return Ok(apply_depth_filter(accumulated, &row_depths, &bounds));
        }
        let mut step_ctx = inner_ctx.with_outer(&empty_outer);
        step_ctx.ctes.insert(key.clone(), CteData::in_memory(delta));
        let raw_next = match parts.rec_term {
            RecTerm::SetExpr(se) => execute_set_expr(se, &step_ctx)?,
            RecTerm::Query(q) => execute_query(q, &step_ctx)?,
        };
        if raw_next.rows.is_empty() {
            return Ok(apply_depth_filter(accumulated, &row_depths, &bounds));
        }
        let mut next_delta =
            align_recursive_step(&cte.name.value, parts.by_name, &accumulated, raw_next)?;
        coerce_recursive_types(&mut accumulated, &mut next_delta)?;
        if parts.quantifier == SetQuantifier::Distinct {
            next_delta.rows = filter_new_rows(&accumulated.rows, next_delta.rows)?;
            if next_delta.rows.is_empty() {
                return Ok(apply_depth_filter(accumulated, &row_depths, &bounds));
            }
        }
        let next_depth = i64::try_from(iter + 1).unwrap_or(i64::MAX);
        row_depths.extend(std::iter::repeat_n(next_depth, next_delta.rows.len()));
        accumulated.rows.extend(next_delta.rows.clone());
        delta = next_delta;
    }
    if bounds.max_depth.is_some() {
        return Ok(apply_depth_filter(accumulated, &row_depths, &bounds));
    }
    Err(BqError::semantic(format!(
        "Recursive CTE '{}' exceeded maximum iteration limit ({MAX_CTE_RECURSION})",
        cte.name.value
    )))
}

enum RecTerm<'a> {
    SetExpr(&'a SetExpr),
    Query(&'a Query),
}

fn split_recursive_query<'a>(
    query: &'a Query,
    cte_key: &str,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<RecursiveParts<'a>>> {
    if query.pipe_ops.is_empty()
        && query.order_by.is_empty()
        && query.limit.is_none()
        && query.offset.is_none()
    {
        if let SetExpr::Query(inner) = &query.body {
            return split_recursive_query(inner, cte_key, ctx);
        }
    }
    if let Some((quantifier, correspondence, base_expr, rec_expr)) =
        split_recursive_union(&query.body, cte_key)
    {
        if !query.pipe_ops.is_empty() {
            return Err(BqError::query(
                "Recursive query does not have the form <non-recursive-term> UNION [ALL|DISTINCT] <recursive-term>",
            ));
        }
        validate_recursive_correspondence(correspondence)?;
        let base_qr = execute_set_expr(base_expr, ctx)?;
        return Ok(Some(RecursiveParts {
            quantifier,
            by_name: !matches!(correspondence, crate::ast::SetCorrespondence::Positional),
            base_qr,
            rec_term: RecTerm::SetExpr(rec_expr),
        }));
    }
    if let Some(crate::ast::PipeOp::SetOp {
        op: SetOpKind::Union,
        quantifier,
        correspondence,
        queries,
    }) = query.pipe_ops.last()
    {
        if let [rec_q] = queries.as_slice() {
            if query_references_table(rec_q, cte_key) {
                validate_recursive_correspondence(correspondence)?;
                let base_q = Query {
                    with: None,
                    body: query.body.clone(),
                    order_by: query.order_by.clone(),
                    limit: query.limit.clone(),
                    offset: query.offset.clone(),
                    pipe_ops: query
                        .pipe_ops
                        .get(..query.pipe_ops.len().saturating_sub(1))
                        .unwrap_or(&[])
                        .to_vec(),
                };
                let base_qr = execute_query(&base_q, ctx)?;
                let by_name = !matches!(correspondence, crate::ast::SetCorrespondence::Positional);
                return Ok(Some(RecursiveParts {
                    quantifier: *quantifier,
                    by_name,
                    base_qr,
                    rec_term: RecTerm::Query(rec_q),
                }));
            }
        }
    }
    Ok(None)
}

fn validate_recursive_correspondence(
    correspondence: &crate::ast::SetCorrespondence,
) -> BqResult<()> {
    if let crate::ast::SetCorrespondence::ByName { mode, .. } = correspondence {
        if !matches!(mode, crate::ast::SetColumnMatchMode::Strict) {
            return Err(BqError::query(
                "Only STRICT CORRESPONDING is supported in recursive queries",
            ));
        }
    }
    Ok(())
}

fn resolve_depth_bounds(cte: &Cte, ctx: &ExecContext<'_>) -> BqResult<DepthBounds> {
    let Some(ref ds) = cte.depth_spec else {
        return Ok(DepthBounds {
            alias: None,
            min_depth: None,
            max_depth: None,
        });
    };
    let empty = EvalRow::default();
    let eval_i64 = |e: &Expr| -> BqResult<i64> {
        let BqValue::Int64(n) = crate::executor::evaluator::eval_expr(e, &empty, ctx)? else {
            return Err(BqError::query("WITH DEPTH bounds must be INT64"));
        };
        Ok(n)
    };
    let min_depth = ds.min_depth.as_deref().map(eval_i64).transpose()?;
    let max_depth = ds.max_depth.as_deref().map(eval_i64).transpose()?;
    if let (Some(lo), Some(hi)) = (min_depth, max_depth) {
        if lo > hi {
            return Err(BqError::query(format!(
                "WITH DEPTH expects lower bound ({lo}) no larger than upper bound ({hi})"
            )));
        }
    }
    let alias = ds.alias.as_ref().map(|a| a.value.clone());
    Ok(DepthBounds {
        alias,
        min_depth,
        max_depth,
    })
}

fn apply_depth_filter(mut qr: QueryResult, depths: &[i64], bounds: &DepthBounds) -> QueryResult {
    if bounds.alias.is_none() && bounds.min_depth.is_none() && bounds.max_depth.is_none() {
        return qr;
    }
    if let Some(ref col_name) = bounds.alias {
        qr.columns.push(crate::executor::result::QueryColumn::new(
            col_name.clone(),
            crate::types::BqType::Int64,
        ));
    }
    let mut filtered = Vec::with_capacity(qr.rows.len());
    for (mut row, &d) in qr.rows.into_iter().zip(depths.iter()) {
        if bounds.min_depth.is_some_and(|lo| d < lo) || bounds.max_depth.is_some_and(|hi| d > hi) {
            continue;
        }
        if bounds.alias.is_some() {
            row.push(BqValue::Int64(d));
        }
        filtered.push(row);
    }
    qr.rows = filtered;
    qr
}

fn split_recursive_union<'a>(
    expr: &'a SetExpr,
    cte_key: &str,
) -> Option<(
    SetQuantifier,
    &'a crate::ast::SetCorrespondence,
    &'a SetExpr,
    &'a SetExpr,
)> {
    match expr {
        SetExpr::SetOperation {
            op: SetOpKind::Union,
            quantifier,
            correspondence,
            left,
            right,
        } if set_expr_references_table(right, cte_key) => {
            Some((*quantifier, correspondence, left.as_ref(), right.as_ref()))
        }
        SetExpr::Query(q) if q.pipe_ops.is_empty() => split_recursive_union(&q.body, cte_key),
        SetExpr::Select(_)
        | SetExpr::Values(_)
        | SetExpr::Query(_)
        | SetExpr::SetOperation { .. } => None,
    }
}

fn align_recursive_step(
    cte_name: &str,
    by_name: bool,
    accumulated: &QueryResult,
    mut next: QueryResult,
) -> BqResult<QueryResult> {
    if next.columns.len() != accumulated.columns.len() {
        return Err(BqError::query(format!(
            "Recursive CTE '{cte_name}' column count mismatch"
        )));
    }
    if by_name {
        let mut perm = Vec::with_capacity(accumulated.columns.len());
        for acol in &accumulated.columns {
            let pos = next
                .columns
                .iter()
                .position(|ncol| ncol.name.eq_ignore_ascii_case(&acol.name))
                .ok_or_else(|| {
                    BqError::query(format!(
                        "Column '{}' not found in recursive term of CTE '{cte_name}'",
                        acol.name
                    ))
                })?;
            perm.push(pos);
        }
        let reordered_cols = perm
            .iter()
            .filter_map(|&i| next.columns.get(i).cloned())
            .collect();
        let reordered_rows = next
            .rows
            .into_iter()
            .map(|r| {
                perm.iter()
                    .map(|&i| r.get(i).cloned().unwrap_or(BqValue::Null))
                    .collect()
            })
            .collect();
        return Ok(QueryResult::new(reordered_cols, reordered_rows));
    }
    for (dst, src) in next.columns.iter_mut().zip(&accumulated.columns) {
        dst.name.clone_from(&src.name);
    }
    Ok(next)
}

fn coerce_recursive_types(acc: &mut QueryResult, next: &mut QueryResult) -> BqResult<()> {
    for (col_idx, (acol, ncol)) in acc
        .columns
        .iter_mut()
        .zip(next.columns.iter_mut())
        .enumerate()
    {
        if acol.ty == ncol.ty {
            continue;
        }
        let super_ty = common_supertype(&[acol.ty.clone(), ncol.ty.clone()])?;
        if acol.ty != super_ty {
            for row in &mut acc.rows {
                if let Some(cell) = row.get_mut(col_idx) {
                    let v = std::mem::replace(cell, BqValue::Null);
                    *cell = coerce_value(v, &super_ty)?;
                }
            }
            acol.ty = super_ty.clone();
        }
        if ncol.ty != super_ty {
            for row in &mut next.rows {
                if let Some(cell) = row.get_mut(col_idx) {
                    let v = std::mem::replace(cell, BqValue::Null);
                    *cell = coerce_value(v, &super_ty)?;
                }
            }
            ncol.ty = super_ty;
        }
    }
    Ok(())
}

fn filter_new_rows(
    existing: &[Vec<BqValue>],
    candidates: Vec<Vec<BqValue>>,
) -> BqResult<Vec<Vec<BqValue>>> {
    let mut index: std::collections::HashMap<u64, Vec<(bool, usize)>> =
        std::collections::HashMap::with_capacity(existing.len() + candidates.len());
    for (i, ex) in existing.iter().enumerate() {
        index
            .entry(super::exec_util::hash_value_slice(ex))
            .or_default()
            .push((true, i));
    }
    let mut fresh: Vec<Vec<BqValue>> = Vec::new();
    for row in candidates {
        let h = super::exec_util::hash_value_slice(&row);
        let cands = index.entry(h).or_default();
        let mut dup = false;
        for &(is_ex, idx) in cands.iter() {
            let target = if is_ex {
                existing.get(idx)
            } else {
                fresh.get(idx)
            };
            if let Some(ex) = target {
                if rows_equal(ex, &row)? {
                    dup = true;
                    break;
                }
            }
        }
        if !dup {
            let new_idx = fresh.len();
            fresh.push(row);
            cands.push((false, new_idx));
        }
    }
    Ok(fresh)
}
