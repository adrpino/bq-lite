use std::sync::Arc;

use crate::ast::{MergeAction, MergeConditionKind, MergeStmt, UpdateAssignment};
use crate::catalog::TableMeta;
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, ScriptBindings};
use crate::executor::evaluator::eval_expr;
use crate::executor::query::eval_table_factor_public;
use crate::executor::result::QueryResult;
use crate::storage::StorageEngine;
use crate::types::BqValue;

use super::assign::{apply_assignment, schema_eval_row, AssignCtx};
use super::finalize_new_row;
use super::hash_match::{DmlJoinMatcher, MultiMatchKind};

pub(super) fn exec_merge(
    stmt: &MergeStmt,
    catalog: &crate::catalog::Catalog,
    storage: &mut StorageEngine,
    bindings: ScriptBindings<'_>,
) -> BqResult<QueryResult> {
    let tref = catalog.resolve_table_name(&stmt.target)?;
    let meta = catalog.get_table(&tref)?.clone();
    let target_qual = stmt
        .target_alias
        .as_ref()
        .map_or_else(|| meta.name.clone(), |a| a.value.clone());

    let mut out_rows: Vec<Vec<BqValue>> = Vec::with_capacity(storage.row_count(&tref));
    let affected = {
        let ctx = ExecContext::with_bindings(catalog, storage, bindings);
        let target_schema_row = schema_eval_row(&meta, &target_qual);
        let target_rows = storage.read_rows(&tref);
        let source_rows = eval_table_factor_public(&stmt.source, &ctx)?;
        let matcher =
            DmlJoinMatcher::build(&target_schema_row, &source_rows, Some(&stmt.on), &ctx)?;

        let mut source_matched = vec![false; source_rows.len()];
        let mut affected = 0_u64;

        for trow in target_rows {
            let t_eval = EvalRow::from_schema(Arc::clone(&target_schema_row.schema), trow);
            if let Some((s_idx, combined)) =
                matcher.find_single_match(&t_eval, &ctx, MultiMatchKind::Merge)?
            {
                if let Some(slot) = source_matched.get_mut(s_idx) {
                    *slot = true;
                }
                apply_matched_clauses(
                    stmt,
                    &meta,
                    &t_eval.values,
                    &combined,
                    &ctx,
                    (&mut out_rows, &mut affected),
                )?;
            } else {
                apply_not_matched_by_source(
                    stmt,
                    &meta,
                    &t_eval.values,
                    &t_eval,
                    &ctx,
                    (&mut out_rows, &mut affected),
                )?;
            }
        }

        for (s_idx, srow) in source_rows.iter().enumerate() {
            if !source_matched.get(s_idx).copied().unwrap_or(false) {
                apply_not_matched_by_target(stmt, &meta, srow, &ctx, &mut out_rows, &mut affected)?;
            }
        }

        affected
    };
    storage.replace_rows(&tref, out_rows);
    Ok(QueryResult::affected(affected))
}

fn apply_matched_clauses(
    stmt: &MergeStmt,
    meta: &TableMeta,
    trow: &[BqValue],
    combined: &EvalRow,
    ctx: &ExecContext<'_>,
    out_state: (&mut Vec<Vec<BqValue>>, &mut u64),
) -> BqResult<()> {
    let (out_rows, affected) = out_state;
    for clause in &stmt.clauses {
        if clause.kind != MergeConditionKind::Matched {
            continue;
        }
        if let Some(ref pred) = clause.predicate {
            if !matches!(eval_expr(pred, combined, ctx)?, BqValue::Bool(true)) {
                continue;
            }
        }
        match &clause.action {
            MergeAction::Update(assignments) => {
                let updated = update_row_with_assignments(meta, trow, assignments, combined, ctx)?;
                out_rows.push(updated);
                *affected += 1;
                return Ok(());
            }
            MergeAction::Delete => {
                *affected += 1;
                return Ok(());
            }
            MergeAction::Insert { .. } => {
                return Err(BqError::query("INSERT is not valid in WHEN MATCHED"));
            }
        }
    }
    out_rows.push(trow.to_vec());
    Ok(())
}

fn apply_not_matched_by_source(
    stmt: &MergeStmt,
    meta: &TableMeta,
    trow: &[BqValue],
    t_eval: &EvalRow,
    ctx: &ExecContext<'_>,
    out_state: (&mut Vec<Vec<BqValue>>, &mut u64),
) -> BqResult<()> {
    let (out_rows, affected) = out_state;
    for clause in &stmt.clauses {
        if clause.kind != MergeConditionKind::NotMatchedBySource {
            continue;
        }
        if let Some(ref pred) = clause.predicate {
            if !matches!(eval_expr(pred, t_eval, ctx)?, BqValue::Bool(true)) {
                continue;
            }
        }
        match &clause.action {
            MergeAction::Update(assignments) => {
                let updated = update_row_with_assignments(meta, trow, assignments, t_eval, ctx)?;
                out_rows.push(updated);
                *affected += 1;
                return Ok(());
            }
            MergeAction::Delete => {
                *affected += 1;
                return Ok(());
            }
            MergeAction::Insert { .. } => {
                return Err(BqError::query(
                    "INSERT is not valid in WHEN NOT MATCHED BY SOURCE",
                ));
            }
        }
    }
    out_rows.push(trow.to_vec());
    Ok(())
}

fn apply_not_matched_by_target(
    stmt: &MergeStmt,
    meta: &TableMeta,
    srow: &EvalRow,
    ctx: &ExecContext<'_>,
    out_rows: &mut Vec<Vec<BqValue>>,
    affected: &mut u64,
) -> BqResult<()> {
    for clause in &stmt.clauses {
        if clause.kind != MergeConditionKind::NotMatchedByTarget {
            continue;
        }
        if let Some(ref pred) = clause.predicate {
            if !matches!(eval_expr(pred, srow, ctx)?, BqValue::Bool(true)) {
                continue;
            }
        }
        if let MergeAction::Insert { columns, values } = &clause.action {
            let new_row = if let Some(exprs) = values {
                let evaluated = exprs
                    .iter()
                    .map(|e| eval_expr(e, srow, ctx))
                    .collect::<BqResult<Vec<_>>>()?;
                finalize_new_row(meta, columns, evaluated, ctx)?
            } else {
                let raw: Vec<BqValue> = srow.values.clone();
                finalize_new_row(meta, columns, raw, ctx)?
            };
            out_rows.push(new_row);
            *affected += 1;
            return Ok(());
        }
        return Err(BqError::query(
            "UPDATE/DELETE is not valid in WHEN NOT MATCHED BY TARGET",
        ));
    }
    Ok(())
}

fn update_row_with_assignments(
    meta: &TableMeta,
    trow: &[BqValue],
    assignments: &[UpdateAssignment],
    eval_row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<BqValue>> {
    let mut updated = trow.to_vec();
    let mut actx = AssignCtx::new(eval_row, ctx);
    for assign in assignments {
        let val = eval_expr(&assign.value, eval_row, ctx)?;
        apply_assignment(meta, &mut updated, &assign.path, val, &mut actx)?;
    }
    Ok(updated)
}
