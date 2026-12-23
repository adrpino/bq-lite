use std::sync::Arc;

use chrono::Utc;

use crate::ast::{MergeAction, MergeConditionKind, MergeStmt, UpdateAssignment};
use crate::catalog::TableMeta;
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, ScriptBindings};
use crate::executor::evaluator::eval_expr;
use crate::executor::query::eval_table_factor_public;
use crate::executor::result::QueryResult;
use crate::storage::{RowChunk, StorageEngine};
use crate::types::BqValue;

use super::assign::{apply_assignment, schema_eval_row, AssignCtx};
use super::cow::CowSnapshotBuilder;
use super::finalize_new_row_with_exprs;
use super::hash_match::{DmlJoinMatcher, MultiMatchKind};

enum MergeRowOutcome {
    Unchanged,
    Updated(Vec<BqValue>),
    Deleted,
}

struct MergeChunkState<'a> {
    stmt: &'a MergeStmt,
    meta: &'a TableMeta,
    target_schema_row: &'a EvalRow,
    matcher: &'a DmlJoinMatcher<'a>,
    ctx: &'a ExecContext<'a>,
}

fn process_merge_chunk(
    chunk: &RowChunk,
    state: &MergeChunkState<'_>,
    source_matched: &mut [bool],
    affected: &mut u64,
) -> BqResult<Option<Vec<Vec<BqValue>>>> {
    let mut modified_rows: Option<Vec<Vec<BqValue>>> = None;
    for (idx, trow) in chunk.rows.iter().enumerate() {
        state.ctx.check_cancelled()?;
        let t_eval =
            EvalRow::from_schema(Arc::clone(&state.target_schema_row.schema), trow.clone());
        let outcome = if let Some((s_idx, combined)) =
            state
                .matcher
                .find_single_match(&t_eval, state.ctx, MultiMatchKind::Merge)?
        {
            if let Some(slot) = source_matched.get_mut(s_idx) {
                *slot = true;
            }
            apply_matched_clauses(state.stmt, state.meta, &t_eval.values, &combined, state.ctx)?
        } else {
            apply_not_matched_by_source(state.stmt, state.meta, &t_eval.values, &t_eval, state.ctx)?
        };
        match outcome {
            MergeRowOutcome::Unchanged => {
                if let Some(buf) = modified_rows.as_mut() {
                    buf.push(t_eval.values);
                }
            }
            MergeRowOutcome::Updated(updated) => {
                let buf = modified_rows.get_or_insert_with(|| {
                    let mut v = Vec::with_capacity(chunk.rows.len());
                    v.extend_from_slice(chunk.rows.get(..idx).unwrap_or(&[]));
                    v
                });
                buf.push(updated);
                *affected += 1;
            }
            MergeRowOutcome::Deleted => {
                let _ = modified_rows.get_or_insert_with(|| {
                    let mut v = Vec::with_capacity(chunk.rows.len());
                    v.extend_from_slice(chunk.rows.get(..idx).unwrap_or(&[]));
                    v
                });
                *affected += 1;
            }
        }
    }
    Ok(modified_rows)
}

pub(super) fn exec_merge(
    stmt: &MergeStmt,
    catalog: &crate::catalog::Catalog,
    storage: &mut StorageEngine,
    bindings: ScriptBindings<'_>,
) -> BqResult<QueryResult> {
    let tref = catalog.resolve_table_name_with_temp(&stmt.target)?;
    let meta = catalog.get_writable_table(&tref)?.clone();
    let target_qual = stmt
        .target_alias
        .as_ref()
        .map_or_else(|| meta.name.clone(), |a| a.value.clone());

    let (new_snapshot, affected) = {
        let store = storage.chunk_store();
        let base_snap = storage.current_snapshot(&tref);
        let ctx = ExecContext::with_bindings(catalog, storage, bindings);
        let target_schema_row = schema_eval_row(&meta, &target_qual);
        let source_rows = eval_table_factor_public(&stmt.source, &ctx)?;
        let matcher =
            DmlJoinMatcher::build(&target_schema_row, &source_rows, Some(&stmt.on), &ctx)?;
        let state = MergeChunkState {
            stmt,
            meta: &meta,
            target_schema_row: &target_schema_row,
            matcher: &matcher,
            ctx: &ctx,
        };

        let mut source_matched = vec![false; source_rows.len()];
        let mut builder = CowSnapshotBuilder::new(Arc::clone(&store));
        let mut affected = 0_u64;

        for handle in base_snap.chunks {
            let chunk = store.get_chunk(handle.id)?;
            if let Some(updated_rows) =
                process_merge_chunk(&chunk, &state, &mut source_matched, &mut affected)?
            {
                builder.write_chunk_rows(updated_rows, chunk.ingested_at)?;
            } else {
                builder.keep_handle(handle);
            }
        }

        let mut inserted_rows = Vec::new();
        for (s_idx, srow) in source_rows.iter().enumerate() {
            ctx.check_cancelled()?;
            if !source_matched.get(s_idx).copied().unwrap_or(false) {
                apply_not_matched_by_target(
                    stmt,
                    &meta,
                    srow,
                    &ctx,
                    &mut inserted_rows,
                    &mut affected,
                )?;
            }
        }
        if !inserted_rows.is_empty() {
            builder.write_chunk_rows(inserted_rows, Utc::now())?;
        }
        let snap = (affected > 0).then(|| builder.finish());
        (snap, affected)
    };
    if let Some(snap) = new_snapshot {
        storage.replace_table_snapshot(&tref, snap);
    }
    Ok(QueryResult::affected(affected))
}

fn apply_matched_clauses(
    stmt: &MergeStmt,
    meta: &TableMeta,
    trow: &[BqValue],
    combined: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<MergeRowOutcome> {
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
                return Ok(MergeRowOutcome::Updated(updated));
            }
            MergeAction::Delete => return Ok(MergeRowOutcome::Deleted),
            MergeAction::Insert { .. } => {
                return Err(BqError::query("INSERT is not valid in WHEN MATCHED"));
            }
        }
    }
    Ok(MergeRowOutcome::Unchanged)
}

fn apply_not_matched_by_source(
    stmt: &MergeStmt,
    meta: &TableMeta,
    trow: &[BqValue],
    t_eval: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<MergeRowOutcome> {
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
                return Ok(MergeRowOutcome::Updated(updated));
            }
            MergeAction::Delete => return Ok(MergeRowOutcome::Deleted),
            MergeAction::Insert { .. } => {
                return Err(BqError::query(
                    "INSERT is not valid in WHEN NOT MATCHED BY SOURCE",
                ));
            }
        }
    }
    Ok(MergeRowOutcome::Unchanged)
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
                finalize_new_row_with_exprs(meta, columns, evaluated, Some(exprs), false, ctx)?
            } else {
                let raw: Vec<BqValue> = srow.values.clone();
                finalize_new_row_with_exprs(meta, columns, raw, None, false, ctx)?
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
        apply_assignment(
            meta,
            &mut updated,
            &assign.path,
            val,
            Some(&assign.value),
            &mut actx,
        )?;
    }
    Ok(updated)
}
