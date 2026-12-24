mod assign;
mod coerce;
mod cow;
mod hash_match;
mod merge;
mod pk;

use std::sync::Arc;

use crate::ast::{
    DeleteStmt, Ident, InsertMode, InsertSource, InsertStmt, Statement, TruncateStmt, UpdateStmt,
};
use crate::catalog::{Catalog, TableMeta};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowBinding, ScriptBindings};
use crate::executor::evaluator::eval_expr;
use crate::executor::output::fit_column;
use crate::executor::query::{eval_from_clause_public, execute_query, try_stream_query_rows};
use crate::executor::result::QueryResult;
use crate::storage::StorageEngine;
use crate::types::BqValue;

use assign::{
    apply_assignment, build_returning_result, build_returning_result_with_actions,
    check_assert_rows_modified, eval_update_val, is_default_sentinel, schema_eval_row, AssignCtx,
};
use coerce::{coerce_dml_value, DmlCoerceCtx};
use cow::CowSnapshotBuilder;
use hash_match::{DmlJoinMatcher, MultiMatchKind};
use merge::exec_merge;
use pk::{apply_pk_insert, verify_pk_uniqueness};

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Non-DML Statement variants fall through to None"
)]
pub(in crate::executor) fn execute_dml_with_bindings(
    stmt: &Statement,
    catalog: &Catalog,
    storage: &mut StorageEngine,
    bindings: ScriptBindings<'_>,
) -> BqResult<Option<QueryResult>> {
    match stmt {
        Statement::Insert(ins) => exec_insert(ins, catalog, storage, bindings).map(Some),
        Statement::Update(upd) => exec_update(upd, catalog, storage, bindings).map(Some),
        Statement::Delete(del) => exec_delete(del, catalog, storage, bindings).map(Some),
        Statement::Merge(m) => exec_merge(m, catalog, storage, bindings).map(Some),
        Statement::Truncate(tr) => exec_truncate(tr, catalog, storage).map(Some),
        _ => Ok(None),
    }
}

fn exec_insert(
    stmt: &InsertStmt,
    catalog: &Catalog,
    storage: &mut StorageEngine,
    bindings: ScriptBindings<'_>,
) -> BqResult<QueryResult> {
    let tref = catalog.resolve_table_name_with_temp(&stmt.table)?;
    let meta = catalog.get_writable_table(&tref)?.clone();
    if let Some(res) = try_exec_streaming_insert(stmt, &tref, &meta, catalog, storage, bindings)? {
        return Ok(res);
    }
    let outcome = {
        let ctx = ExecContext::with_bindings(catalog, storage, bindings);
        let out = eval_insert_source_rows(stmt, &meta, &ctx)?;
        let existing = if meta.primary_key.is_empty() {
            Vec::new()
        } else {
            storage.read_rows(&tref)
        };
        let outcome = apply_pk_insert(
            &meta,
            stmt.mode,
            &stmt.columns,
            existing,
            out,
            stmt.returning.is_some(),
        )?;
        check_assert_rows_modified(stmt.assert_rows_modified.as_ref(), outcome.affected, &ctx)?;
        outcome
    };

    if let Some(replaced) = outcome.replaced_table {
        storage.replace_rows(&tref, replaced);
    } else if !outcome.append_rows.is_empty() {
        storage.insert_rows(&tref, outcome.append_rows)?;
    }

    stmt.returning.as_ref().map_or_else(
        || Ok(QueryResult::affected(outcome.affected)),
        |returning| {
            let ctx = ExecContext::with_bindings(catalog, storage, bindings);
            let schema = schema_eval_row(&meta, &meta.name);
            let eval_rows: Vec<EvalRow> = outcome
                .modified
                .iter()
                .map(|(r, _)| row_to_eval(&meta, r, &meta.name))
                .collect();
            let actions: Vec<&str> = outcome.modified.iter().map(|(_, a)| *a).collect();
            build_returning_result_with_actions(&schema, &eval_rows, returning, &actions, &ctx)
        },
    )
}

fn try_exec_streaming_insert(
    stmt: &InsertStmt,
    tref: &crate::catalog::TableRef,
    meta: &TableMeta,
    catalog: &Catalog,
    storage: &mut StorageEngine,
    bindings: ScriptBindings<'_>,
) -> BqResult<Option<QueryResult>> {
    let InsertSource::Query(q) = &stmt.source else {
        return Ok(None);
    };
    if !meta.primary_key.is_empty()
        || stmt.returning.is_some()
        || !matches!(stmt.mode, InsertMode::Default)
    {
        return Ok(None);
    }
    let streamed = {
        let ctx = ExecContext::with_bindings(catalog, storage, bindings);
        let mut writer = storage.begin_chunk_writer(chrono::Utc::now());
        let ok = try_stream_query_rows(q, &ctx, |raw| {
            let row = finalize_new_row_with_exprs(meta, &stmt.columns, raw, None, true, &ctx)?;
            writer.push_row(row)
        });
        match ok {
            Ok(Some(_)) => {
                let affected = u64::try_from(writer.row_count()).unwrap_or(u64::MAX);
                if let Err(err) =
                    check_assert_rows_modified(stmt.assert_rows_modified.as_ref(), affected, &ctx)
                {
                    drop(writer);
                    Err(err)
                } else {
                    writer.finish().map(|snap| Some((affected, snap)))
                }
            }
            Ok(None) => Ok(None),
            Err(err) => {
                drop(writer);
                Err(err)
            }
        }
    };
    let streamed = match streamed {
        Ok(val) => val,
        Err(err) => {
            storage.gc_orphaned_chunks();
            return Err(err);
        }
    };
    let Some((affected, snap)) = streamed else {
        return Ok(None);
    };
    if !snap.is_empty() {
        storage.append_snapshot(tref, snap);
    }
    Ok(Some(QueryResult::affected(affected)))
}

fn eval_insert_val(
    meta: &TableMeta,
    target_cols: &[Ident],
    col_pos: usize,
    expr: &crate::ast::Expr,
    empty: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    if !is_default_sentinel(expr) {
        return eval_expr(expr, empty, ctx);
    }
    let col = if target_cols.is_empty() {
        meta.columns.get(col_pos)
    } else {
        target_cols
            .get(col_pos)
            .and_then(|id| meta.column_index(&id.value))
            .and_then(|idx| meta.columns.get(idx))
    };
    col.and_then(|c| c.default_expr.as_ref())
        .map_or(Ok(BqValue::Null), |def| eval_expr(def, empty, ctx))
}

fn eval_insert_source_rows(
    stmt: &InsertStmt,
    meta: &TableMeta,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<Vec<BqValue>>> {
    match &stmt.source {
        InsertSource::Values(rows_expr) => {
            let empty = EvalRow::default();
            let mut out = Vec::with_capacity(rows_expr.len());
            for row_e in rows_expr {
                let row_values = row_e
                    .iter()
                    .enumerate()
                    .map(|(col_pos, e)| {
                        eval_insert_val(meta, &stmt.columns, col_pos, e, &empty, ctx)
                    })
                    .collect::<BqResult<Vec<_>>>()?;
                out.push(finalize_new_row_with_exprs(
                    meta,
                    &stmt.columns,
                    row_values,
                    Some(row_e),
                    false,
                    ctx,
                )?);
            }
            Ok(out)
        }
        InsertSource::Query(q) => {
            let raw_rows = execute_query(q, ctx)?.rows;
            let mut out = Vec::with_capacity(raw_rows.len());
            for raw in raw_rows {
                out.push(finalize_new_row_with_exprs(
                    meta,
                    &stmt.columns,
                    raw,
                    None,
                    true,
                    ctx,
                )?);
            }
            Ok(out)
        }
    }
}

fn coerce_insert_slot(
    col: &crate::catalog::ColumnSchema,
    val: BqValue,
    exprs: Option<&[crate::ast::Expr]>,
    pos: usize,
    is_select: bool,
) -> BqResult<BqValue> {
    let expr = exprs.and_then(|es| es.get(pos)).and_then(|e| {
        if is_default_sentinel(e) {
            col.default_expr.as_ref()
        } else {
            Some(e)
        }
    });
    let cctx = if is_select {
        DmlCoerceCtx::InsertSelect {
            col_pos: pos + 1,
            col_name: &col.name,
        }
    } else {
        DmlCoerceCtx::InsertValue {
            col_name: &col.name,
        }
    };
    fit_column(col, coerce_dml_value(val, &col.ty, expr, cctx)?, true)
}

pub(super) fn finalize_new_row_with_exprs(
    meta: &TableMeta,
    target_cols: &[Ident],
    values: Vec<BqValue>,
    exprs: Option<&[crate::ast::Expr]>,
    is_select: bool,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<BqValue>> {
    let mut row = vec![BqValue::Null; meta.columns.len()];
    if target_cols.is_empty() {
        if values.len() != meta.columns.len() {
            return Err(BqError::query(format!(
                "INSERT column count mismatch: expected {}, got {}",
                meta.columns.len(),
                values.len()
            )));
        }
        for (idx, (col, val)) in meta.columns.iter().zip(values).enumerate() {
            let coerced = coerce_insert_slot(col, val, exprs, idx, is_select)?;
            if !col.nullable && coerced.is_null() {
                return Err(BqError::invalid_argument(format!(
                    "Column '{}' cannot be NULL",
                    col.name
                )));
            }
            if let Some(slot) = row.get_mut(idx) {
                *slot = coerced;
            }
        }
        return Ok(row);
    }

    if values.len() != target_cols.len() {
        return Err(BqError::query("INSERT column/value count mismatch"));
    }
    let mut provided = vec![false; meta.columns.len()];
    for (pos, (ident, val)) in target_cols.iter().zip(values).enumerate() {
        let idx = meta
            .column_index(&ident.value)
            .ok_or_else(|| BqError::not_found(format!("Column '{}' not found", ident.value)))?;
        let col = meta
            .columns
            .get(idx)
            .ok_or_else(|| BqError::internal("column idx"))?;
        let coerced = coerce_insert_slot(col, val, exprs, pos, is_select)?;
        if let Some(slot) = row.get_mut(idx) {
            *slot = coerced;
        }
        if let Some(flag) = provided.get_mut(idx) {
            *flag = true;
        }
    }

    let empty = EvalRow::default();
    for (idx, col) in meta.columns.iter().enumerate() {
        if !provided.get(idx).copied().unwrap_or(false) {
            if let Some(ref def_expr) = col.default_expr {
                let def_val = coerce_insert_slot(
                    col,
                    eval_expr(def_expr, &empty, ctx)?,
                    Some(std::slice::from_ref(def_expr)),
                    0,
                    false,
                )?;
                if let Some(slot) = row.get_mut(idx) {
                    *slot = def_val;
                }
            }
        }
        if !col.nullable && row.get(idx).is_none_or(BqValue::is_null) {
            return Err(BqError::invalid_argument(format!(
                "Required column '{}' cannot be NULL",
                col.name
            )));
        }
    }
    Ok(row)
}

struct UpdateChunkState<'a> {
    stmt: &'a UpdateStmt,
    meta: &'a TableMeta,
    target_schema_row: &'a EvalRow,
    from_rows: &'a [EvalRow],
    matcher: Option<&'a DmlJoinMatcher<'a>>,
    ctx: &'a ExecContext<'a>,
}

fn process_update_chunk(
    chunk: &crate::storage::RowChunk,
    state: &UpdateChunkState<'_>,
    returned_evals: &mut Vec<EvalRow>,
    affected: &mut u64,
) -> BqResult<Option<Vec<Vec<BqValue>>>> {
    let mut modified_rows: Option<Vec<Vec<BqValue>>> = None;
    for (idx, row) in chunk.rows.iter().enumerate() {
        state.ctx.check_cancelled()?;
        let base_eval =
            EvalRow::from_schema(Arc::clone(&state.target_schema_row.schema), row.clone());
        let hit = if let Some(m) = state.matcher {
            m.find_single_match(&base_eval, state.ctx, MultiMatchKind::Update)?
        } else {
            let is_match = match state.stmt.where_clause.as_ref() {
                Some(pred) => {
                    matches!(eval_expr(pred, &base_eval, state.ctx)?, BqValue::Bool(true))
                }
                None => true,
            };
            is_match.then(|| (0, base_eval.clone()))
        };
        if let Some((s_idx, eval_row)) = hit {
            let mut updated = base_eval.values;
            let mut actx = AssignCtx::new(&eval_row, state.ctx);
            for assign in &state.stmt.assignments {
                let val = eval_update_val(
                    state.meta,
                    &assign.path,
                    &assign.value,
                    &eval_row,
                    state.ctx,
                )?;
                apply_assignment(
                    state.meta,
                    &mut updated,
                    &assign.path,
                    val,
                    Some(&assign.value),
                    &mut actx,
                )?;
            }
            if state.stmt.returning.is_some() {
                let mut ret_row = EvalRow::from_schema(
                    Arc::clone(&state.target_schema_row.schema),
                    updated.clone(),
                );
                if let (Some(m), Some(frow)) = (state.matcher, state.from_rows.get(s_idx)) {
                    ret_row = m.combine(&ret_row, frow);
                }
                returned_evals.push(ret_row);
            }
            let buf = modified_rows.get_or_insert_with(|| {
                let mut v = Vec::with_capacity(chunk.rows.len());
                v.extend_from_slice(chunk.rows.get(..idx).unwrap_or(&[]));
                v
            });
            buf.push(updated);
            *affected += 1;
        } else if let Some(buf) = modified_rows.as_mut() {
            buf.push(base_eval.values);
        }
    }
    Ok(modified_rows)
}

fn exec_update(
    stmt: &UpdateStmt,
    catalog: &Catalog,
    storage: &mut StorageEngine,
    bindings: ScriptBindings<'_>,
) -> BqResult<QueryResult> {
    let tref = catalog.resolve_table_name_with_temp(&stmt.table)?;
    let meta = catalog.get_writable_table(&tref)?.clone();
    let qual = stmt
        .alias
        .as_ref()
        .map_or_else(|| meta.name.clone(), |a| a.value.clone());
    let has_from = !stmt.from.is_empty();

    let (new_snapshot, returned_evals, affected) = {
        let store = storage.chunk_store();
        let base_snap = storage.current_snapshot(&tref);
        let ctx = ExecContext::with_bindings(catalog, storage, bindings);
        let target_schema_row = schema_eval_row(&meta, &qual);
        let from_rows = if has_from {
            eval_from_clause_public(&stmt.from, &ctx)?
        } else {
            Vec::new()
        };
        let matcher = if has_from {
            Some(DmlJoinMatcher::build(
                &target_schema_row,
                &from_rows,
                stmt.where_clause.as_ref(),
                &ctx,
            )?)
        } else {
            None
        };
        let state = UpdateChunkState {
            stmt,
            meta: &meta,
            target_schema_row: &target_schema_row,
            from_rows: &from_rows,
            matcher: matcher.as_ref(),
            ctx: &ctx,
        };
        let mut builder = CowSnapshotBuilder::new(Arc::clone(&store));
        let mut returned_evals = Vec::new();
        let mut affected = 0_u64;

        for handle in base_snap.chunks {
            let chunk = store.get_chunk(handle.id)?;
            if let Some(updated_rows) =
                process_update_chunk(&chunk, &state, &mut returned_evals, &mut affected)?
            {
                builder.write_chunk_rows(updated_rows, chunk.ingested_at)?;
            } else {
                builder.keep_handle(handle);
            }
        }
        if affected > 0 && !meta.primary_key.is_empty() {
            verify_pk_uniqueness(&meta, &builder.snapshot().to_rows(store.as_ref()))?;
        }
        check_assert_rows_modified(stmt.assert_rows_modified.as_ref(), affected, &ctx)?;
        let snap = (affected > 0).then(|| builder.finish());
        (snap, returned_evals, affected)
    };
    if let Some(snap) = new_snapshot {
        storage.replace_table_snapshot(&tref, snap);
    }

    stmt.returning.as_ref().map_or_else(
        || Ok(QueryResult::affected(affected)),
        |returning| {
            let ctx = ExecContext::with_bindings(catalog, storage, bindings);
            let schema = schema_eval_row(&meta, &qual);
            build_returning_result(&schema, &returned_evals, returning, "UPDATE", &ctx)
        },
    )
}

struct DeleteChunkState<'a> {
    stmt: &'a DeleteStmt,
    target_schema_row: &'a EvalRow,
    matcher: Option<&'a DmlJoinMatcher<'a>>,
    ctx: &'a ExecContext<'a>,
}

fn process_delete_chunk(
    chunk: &crate::storage::RowChunk,
    state: &DeleteChunkState<'_>,
    deleted_evals: &mut Vec<EvalRow>,
    affected: &mut u64,
) -> BqResult<Option<Vec<Vec<BqValue>>>> {
    let mut kept_rows: Option<Vec<Vec<BqValue>>> = None;
    for (idx, row) in chunk.rows.iter().enumerate() {
        state.ctx.check_cancelled()?;
        let eval_row =
            EvalRow::from_schema(Arc::clone(&state.target_schema_row.schema), row.clone());
        let match_del = match state.matcher {
            Some(m) => m.has_any_match(&eval_row, state.ctx)?,
            None => match state.stmt.where_clause.as_ref() {
                Some(pred) => {
                    matches!(eval_expr(pred, &eval_row, state.ctx)?, BqValue::Bool(true))
                }
                None => true,
            },
        };
        if match_del {
            if state.stmt.returning.is_some() {
                deleted_evals.push(eval_row);
            }
            let _ = kept_rows.get_or_insert_with(|| {
                let mut v = Vec::with_capacity(chunk.rows.len());
                v.extend_from_slice(chunk.rows.get(..idx).unwrap_or(&[]));
                v
            });
            *affected += 1;
        } else if let Some(buf) = kept_rows.as_mut() {
            buf.push(eval_row.values);
        }
    }
    Ok(kept_rows)
}

fn exec_delete(
    stmt: &DeleteStmt,
    catalog: &Catalog,
    storage: &mut StorageEngine,
    bindings: ScriptBindings<'_>,
) -> BqResult<QueryResult> {
    let tref = catalog.resolve_table_name_with_temp(&stmt.table)?;
    let meta = catalog.get_writable_table(&tref)?.clone();
    let qual = stmt
        .alias
        .as_ref()
        .map_or_else(|| meta.name.clone(), |a| a.value.clone());
    let has_using = !stmt.using.is_empty();

    let (new_snapshot, deleted_evals, affected) = {
        let store = storage.chunk_store();
        let base_snap = storage.current_snapshot(&tref);
        let ctx = ExecContext::with_bindings(catalog, storage, bindings);
        let target_schema_row = schema_eval_row(&meta, &qual);
        let using_rows = if has_using {
            eval_from_clause_public(&stmt.using, &ctx)?
        } else {
            Vec::new()
        };
        let matcher = if has_using {
            Some(DmlJoinMatcher::build(
                &target_schema_row,
                &using_rows,
                stmt.where_clause.as_ref(),
                &ctx,
            )?)
        } else {
            None
        };
        let state = DeleteChunkState {
            stmt,
            target_schema_row: &target_schema_row,
            matcher: matcher.as_ref(),
            ctx: &ctx,
        };
        let mut builder = CowSnapshotBuilder::new(Arc::clone(&store));
        let mut deleted_evals = Vec::new();
        let mut affected = 0_u64;

        for handle in base_snap.chunks {
            let chunk = store.get_chunk(handle.id)?;
            if let Some(kept_rows) =
                process_delete_chunk(&chunk, &state, &mut deleted_evals, &mut affected)?
            {
                builder.write_chunk_rows(kept_rows, chunk.ingested_at)?;
            } else {
                builder.keep_handle(handle);
            }
        }
        check_assert_rows_modified(stmt.assert_rows_modified.as_ref(), affected, &ctx)?;
        let snap = (affected > 0).then(|| builder.finish());
        (snap, deleted_evals, affected)
    };
    if let Some(snap) = new_snapshot {
        storage.replace_table_snapshot(&tref, snap);
    }

    stmt.returning.as_ref().map_or_else(
        || Ok(QueryResult::affected(affected)),
        |returning| {
            let ctx = ExecContext::with_bindings(catalog, storage, bindings);
            let schema = schema_eval_row(&meta, &qual);
            build_returning_result(&schema, &deleted_evals, returning, "DELETE", &ctx)
        },
    )
}

fn exec_truncate(
    stmt: &TruncateStmt,
    catalog: &Catalog,
    storage: &mut StorageEngine,
) -> BqResult<QueryResult> {
    let tref = catalog.resolve_table_name_with_temp(&stmt.table)?;
    let _ = catalog.get_writable_table(&tref)?;
    let count = u64::try_from(storage.row_count(&tref)).unwrap_or(u64::MAX);
    storage.replace_rows(&tref, Vec::new());
    Ok(QueryResult::affected(count))
}

fn row_to_eval(meta: &TableMeta, row: &[BqValue], qual: &str) -> EvalRow {
    let qual_arc: Option<Arc<str>> = Some(Arc::from(qual));
    EvalRow::new(
        meta.columns
            .iter()
            .zip(row)
            .map(|(col, val)| RowBinding {
                qualifier: qual_arc.clone(),
                name: Arc::from(col.name.as_str()),
                ty: col.ty.clone(),
                value: val.clone(),
            })
            .collect(),
    )
}
