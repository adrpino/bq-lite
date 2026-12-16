use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use bq_lite_core::ast::{CreateTableKind, CreateTableStmt, Statement};
use bq_lite_core::catalog::{ColumnSchema, TableKind, TableMeta, TableRef};
use bq_lite_core::executor::{is_script_stmts, ScriptStatementEvent, ScriptStatementObserver};
use bq_lite_core::parser::parse_script;
use bq_lite_core::storage::TableSnapshot;
use bq_lite_core::{BqError, BqResult, BqValue, Engine, ForkMergeStatus, QueryResult};
use chrono::Utc;
use serde_json::Value as JsonValue;

use crate::state::{JobRecord, JobScriptMeta, JobStatus, ServerState};

/// Identifies the parent script job when executing a multi-statement/procedural script so each
/// child statement is recorded as a live `BigQuery` child job.
#[derive(Debug, Clone)]
pub(super) struct ScriptParentCtx {
    pub job_id: String,
    pub project_id: String,
    pub location: String,
}

struct ServerScriptObserver {
    state: ServerState,
    parent: ScriptParentCtx,
}

impl ScriptStatementObserver for ServerScriptObserver {
    fn on_statement_start(&mut self, event: &ScriptStatementEvent) -> Option<String> {
        Some(self.state.create_child_job(
            &self.parent.job_id,
            &self.parent.project_id,
            &self.parent.location,
            event,
        ))
    }

    fn on_statement_end(
        &mut self,
        handle: Option<&str>,
        result: Option<&QueryResult>,
        error: Option<&BqError>,
    ) {
        if let Some(child_id) = handle {
            self.state
                .finish_job(child_id, result.cloned().map(Arc::new), error.cloned(), 0);
        }
    }
}

/// Executes SQL against `ServerState` without blocking concurrent readers, metadata calls, or
/// disjoint DDL/DML/scripts:
/// - Read-only `SELECT`s and `SELECT`s with `destinationTable` execute lock-free on an O(1) `CoW`
///   snapshot, taking the write lock only for the brief destination table commit.
/// - Single-statement non-temp `CREATE [OR REPLACE] TABLE ... AS SELECT ...` prepares chunks
///   lock-free on a read snapshot and commits table metadata atomically under a sub-millisecond
///   write lock.
/// - Multi-statement scripts, `CREATE VIEW`, and other DML/DDL execute optimistically lock-free on
///   an O(1) `CoW` fork and commit via 3-way per-object merge under a microsecond write lock,
///   falling back to a single serialized retry only on a true write-write conflict to the same
///   object.
pub(super) struct ParallelQueryReq {
    pub sql: String,
    pub default_ds: Option<String>,
    pub named: BTreeMap<String, BqValue>,
    pub pos: Vec<BqValue>,
    pub dest: Option<(String, JsonValue)>,
    pub script_parent: Option<ScriptParentCtx>,
    pub progress: Option<Arc<bq_lite_core::executor::QueryProgress>>,
    pub cancel: Option<Arc<AtomicBool>>,
}

fn is_cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Acquire))
}

fn cancelled_error() -> BqError {
    *BqError::stopped("Job execution was cancelled: User requested cancellation")
}

pub(super) async fn execute_query_parallel(
    state: &ServerState,
    req: ParallelQueryReq,
) -> BqResult<(QueryResult, bool)> {
    let stmts = parse_script(&req.sql)?;
    if stmts.len() == 1 {
        match stmts.first() {
            Some(Statement::Query(_)) => {
                return execute_single_query_lock_free(
                    state,
                    req.sql,
                    req.default_ds,
                    req.named,
                    req.pos,
                    req.dest,
                    req.progress,
                    req.cancel,
                )
                .await;
            }
            Some(Statement::CreateTable(ct))
                if req.dest.is_none()
                    && !ct.temp
                    && ct.kind == CreateTableKind::Table
                    && ct.as_query.is_some() =>
            {
                return execute_ctas_lock_free(
                    state,
                    (**ct).clone(),
                    req.default_ds,
                    req.named,
                    req.pos,
                    req.progress,
                    req.cancel,
                )
                .await;
            }
            Some(Statement::ExportData(ed)) => {
                return super::gcs::execute_export_data_async(
                    state,
                    (**ed).clone(),
                    req.default_ds,
                    req.named,
                    req.pos,
                )
                .await;
            }
            _ => {}
        }
    }

    let state_clone = state.clone();
    let start_epoch = state.reset_epoch();
    let (qr, mutated) = tokio::task::spawn_blocking(move || {
        execute_mutating_optimistic(&state_clone, start_epoch, &req)
    })
    .await
    .map_err(|e| BqError::internal(format!("Query worker join error: {e}")))??;
    Ok((qr, mutated))
}

const MAX_OPTIMISTIC_ATTEMPTS: usize = 3;

fn execute_mutating_optimistic(
    state: &ServerState,
    start_epoch: u64,
    req: &ParallelQueryReq,
) -> BqResult<(QueryResult, bool)> {
    for attempt in 0..MAX_OPTIMISTIC_ATTEMPTS {
        if attempt > 0 {
            if let Some(ref parent) = req.script_parent {
                state.clear_child_jobs(&parent.job_id);
            }
        }
        let base = state.engine.read().fork_isolated();
        let mut fork = base.fork_isolated();
        let qr = match run_sql_and_dest(state, &mut fork, req) {
            Ok(qr) => qr,
            Err(err) => {
                drop(fork);
                drop(base);
                state.engine.write().storage_mut().gc_orphaned_chunks();
                return Err(err);
            }
        };

        let _w = state.write_lock.lock();
        if state.reset_epoch() != start_epoch {
            drop(fork);
            drop(base);
            state.engine.write().storage_mut().gc_orphaned_chunks();
            return Err(BqError::internal("Server was reset during job execution"));
        }
        if is_cancelled(req.cancel.as_ref()) {
            drop(fork);
            drop(base);
            state.engine.write().storage_mut().gc_orphaned_chunks();
            return Err(Box::new(cancelled_error()));
        }
        let merge_status = {
            let mut eng = state.engine.write();
            let status = eng.try_merge_fork(&base, &fork);
            drop(fork);
            drop(base);
            eng.storage_mut().gc_orphaned_chunks();
            status
        };
        match merge_status {
            ForkMergeStatus::Unchanged => return Ok((qr, false)),
            ForkMergeStatus::Merged => return Ok((qr, true)),
            ForkMergeStatus::Conflict => {}
        }
    }

    // All optimistic attempts conflicted on the same object: run one final isolated fork while
    // holding `state.engine.write()` so no concurrent commit can land and be overwritten.
    execute_mutating_serial_fallback(state, start_epoch, req)
}

fn execute_mutating_serial_fallback(
    state: &ServerState,
    start_epoch: u64,
    req: &ParallelQueryReq,
) -> BqResult<(QueryResult, bool)> {
    let _w = state.write_lock.lock();
    if state.reset_epoch() != start_epoch {
        return Err(BqError::internal("Server was reset during job execution"));
    }
    if is_cancelled(req.cancel.as_ref()) {
        return Err(Box::new(cancelled_error()));
    }
    if let Some(ref parent) = req.script_parent {
        state.clear_child_jobs(&parent.job_id);
    }
    let mut eng = state.engine.write();
    let mut final_fork = eng.fork_isolated();
    match run_sql_and_dest(state, &mut final_fork, req) {
        Ok(retry_qr) => {
            if is_cancelled(req.cancel.as_ref()) {
                drop(final_fork);
                eng.storage_mut().gc_orphaned_chunks();
                drop(eng);
                return Err(Box::new(cancelled_error()));
            }
            *eng = final_fork;
            eng.storage_mut().gc_orphaned_chunks();
            drop(eng);
            Ok((retry_qr, true))
        }
        Err(err) => {
            drop(final_fork);
            eng.storage_mut().gc_orphaned_chunks();
            drop(eng);
            Err(err)
        }
    }
}

fn run_sql_and_dest(
    state: &ServerState,
    fork: &mut Engine,
    req: &ParallelQueryReq,
) -> BqResult<QueryResult> {
    fork.set_query_progress(req.progress.clone());
    fork.set_cancel_flag(req.cancel.clone());
    let qr = run_sql_on_fork(
        fork,
        &req.sql,
        req.default_ds.clone(),
        &req.named,
        &req.pos,
        req.script_parent.as_ref().map(|p| (state, p)),
    )?;
    if let Some((ref project_id, ref query_cfg)) = req.dest {
        if is_cancelled(req.cancel.as_ref()) {
            return Err(Box::new(cancelled_error()));
        }
        apply_query_destination(fork, project_id, query_cfg, &qr)?;
    }
    Ok(qr)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Lock-free query execution carries state, SQL, dataset, params, destination, progress, and cancel flag"
)]
async fn execute_single_query_lock_free(
    state: &ServerState,
    sql: String,
    default_ds: Option<String>,
    named: BTreeMap<String, BqValue>,
    pos: Vec<BqValue>,
    dest: Option<(String, JsonValue)>,
    progress: Option<Arc<bq_lite_core::executor::QueryProgress>>,
    cancel: Option<Arc<AtomicBool>>,
) -> BqResult<(QueryResult, bool)> {
    let start_epoch = state.reset_epoch();
    let mut snapshot = state.engine.read().fork_isolated();
    let state_clone = state.clone();
    let has_dest = dest.is_some();
    let qr = tokio::task::spawn_blocking(move || {
        snapshot.set_query_progress(progress);
        snapshot.set_cancel_flag(cancel.clone());
        if default_ds.is_some() {
            snapshot.catalog_mut().set_default_dataset(default_ds);
        }
        let qr = snapshot.query_with_params(&sql, &named, &pos)?;
        drop(snapshot);
        if let Some((project_id, query_cfg)) = dest {
            let _w = state_clone.write_lock.lock();
            if state_clone.reset_epoch() != start_epoch {
                return Err(BqError::internal("Server was reset during job execution"));
            }
            if is_cancelled(cancel.as_ref()) {
                return Err(Box::new(cancelled_error()));
            }
            let mut eng = state_clone.engine.write();
            apply_query_destination(&mut eng, &project_id, &query_cfg, &qr)?;
        }
        BqResult::Ok(qr)
    })
    .await
    .map_err(|e| BqError::internal(format!("Query worker join error: {e}")))??;
    Ok((qr, has_dest))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Lock-free CTAS execution carries state, statement, dataset, params, progress, and cancel flag"
)]
async fn execute_ctas_lock_free(
    state: &ServerState,
    ct: CreateTableStmt,
    default_ds: Option<String>,
    named: BTreeMap<String, BqValue>,
    pos: Vec<BqValue>,
    progress: Option<Arc<bq_lite_core::executor::QueryProgress>>,
    cancel: Option<Arc<AtomicBool>>,
) -> BqResult<(QueryResult, bool)> {
    let start_epoch = state.reset_epoch();
    let mut snapshot = state.engine.read().fork_isolated();
    let state_clone = state.clone();
    let qr = tokio::task::spawn_blocking(move || {
        snapshot.set_query_progress(progress);
        snapshot.set_cancel_flag(cancel.clone());
        if default_ds.is_some() {
            snapshot.catalog_mut().set_default_dataset(default_ds);
        }
        let prepared = match snapshot.prepare_ctas_with_params(&ct, &named, &pos) {
            Ok(p) => p,
            Err(err) => {
                drop(snapshot);
                state_clone
                    .engine
                    .write()
                    .storage_mut()
                    .gc_orphaned_chunks();
                return Err(err);
            }
        };
        drop(snapshot);
        let _w = state_clone.write_lock.lock();
        if state_clone.reset_epoch() != start_epoch {
            drop(prepared);
            state_clone
                .engine
                .write()
                .storage_mut()
                .gc_orphaned_chunks();
            return Err(BqError::internal("Server was reset during job execution"));
        }
        if is_cancelled(cancel.as_ref()) {
            drop(prepared);
            state_clone
                .engine
                .write()
                .storage_mut()
                .gc_orphaned_chunks();
            return Err(Box::new(cancelled_error()));
        }
        let mut eng = state_clone.engine.write();
        eng.commit_prepared_ctas(prepared)
    })
    .await
    .map_err(|e| BqError::internal(format!("CTAS worker join error: {e}")))??;
    Ok((qr, true))
}

pub(super) async fn dry_run_sql_async(
    state: &ServerState,
    sql: String,
    default_ds: Option<String>,
    named: BTreeMap<String, BqValue>,
    pos: Vec<BqValue>,
) -> BqResult<QueryResult> {
    let mut fork = state.engine.read().fork_isolated();
    let st = state.clone();
    tokio::task::spawn_blocking(move || {
        let res = run_sql_on_fork(&mut fork, &sql, default_ds, &named, &pos, None);
        drop(fork);
        st.engine.write().storage_mut().gc_orphaned_chunks();
        res
    })
    .await
    .map_err(|e| BqError::internal(format!("Dry-run worker join error: {e}")))?
}

fn run_sql_on_fork(
    fork: &mut Engine,
    sql: &str,
    default_ds: Option<String>,
    named: &BTreeMap<String, BqValue>,
    pos: &[BqValue],
    observer_ctx: Option<(&ServerState, &ScriptParentCtx)>,
) -> BqResult<QueryResult> {
    let prev_ds = fork.catalog().default_dataset().map(str::to_owned);
    let stmts = parse_script(sql)?;
    if default_ds.is_some() {
        fork.catalog_mut().set_default_dataset(default_ds);
    }
    let res = if stmts.len() == 1 && matches!(stmts.first(), Some(Statement::Query(_))) {
        fork.query_with_params(sql, named, pos)
    } else if let Some((state, parent)) = observer_ctx.filter(|_| is_script_stmts(&stmts)) {
        let mut obs = ServerScriptObserver {
            state: state.clone(),
            parent: parent.clone(),
        };
        let r = fork.exec_script_with_params_and_observer(sql, named, pos, Some(&mut obs));
        fork.clear_temp_objects();
        r
    } else {
        let r = fork.exec_script_with_params(sql, named, pos);
        fork.clear_temp_objects();
        r
    };
    fork.catalog_mut().set_default_dataset(prev_ds);
    res
}

fn run_copy_on_snapshot(
    state: &ServerState,
    start_epoch: u64,
    sources: &[TableRef],
    dest_ref: &TableRef,
    write_disp: &str,
    create_disp: &str,
) -> BqResult<()> {
    // Take an O(1) CoW read snapshot (pinning gc_token so shared chunks cannot be evicted
    // before commit) and assemble the destination snapshot from source chunk handles without
    // decoding rows or holding the engine write lock.
    let snapshot = state.engine.read().fork_isolated();
    let first_ref = sources
        .first()
        .ok_or_else(|| BqError::invalid_argument("Missing source table"))?;
    let first_meta = snapshot.catalog().get_table(first_ref)?.clone();
    let mut combined = TableSnapshot::default();
    for sref in sources {
        let _ = snapshot.catalog().get_table(sref)?;
        let canonical_src = snapshot.catalog().canonical_table_ref(sref);
        combined.extend_snapshot(snapshot.storage().current_snapshot(&canonical_src));
    }

    let write_guard = state.write_lock.lock();
    if state.reset_epoch() != start_epoch {
        drop(write_guard);
        drop(snapshot);
        return Err(BqError::internal("Server was reset during job execution"));
    }
    {
        let mut eng = state.engine.write();
        let res = write_snapshot_with_dispositions(
            &mut eng,
            dest_ref,
            &first_meta.columns,
            combined,
            write_disp,
            create_disp,
        );
        drop(snapshot);
        eng.storage_mut().gc_orphaned_chunks();
        drop(eng);
        res?;
    }
    drop(write_guard);
    state.persist_if_enabled();
    Ok(())
}

pub(super) async fn execute_copy_job(
    state: &ServerState,
    project_id: &str,
    job_id: String,
    location: String,
    copy_cfg: &JsonValue,
) -> BqResult<JobRecord> {
    let dest_ref = parse_table_ref(
        copy_cfg
            .get("destinationTable")
            .ok_or_else(|| BqError::invalid_argument("Copy job missing destinationTable"))?,
        project_id,
    )?;
    let mut sources = Vec::new();
    if let Some(src) = copy_cfg.get("sourceTable") {
        sources.push(parse_table_ref(src, project_id)?);
    }
    if let Some(arr) = copy_cfg.get("sourceTables").and_then(JsonValue::as_array) {
        for item in arr {
            sources.push(parse_table_ref(item, project_id)?);
        }
    }
    if sources.is_empty() {
        return Err(BqError::invalid_argument(
            "Copy job requires sourceTable or sourceTables",
        ));
    }
    let write_disp = copy_cfg
        .get("writeDisposition")
        .and_then(JsonValue::as_str)
        .unwrap_or("WRITE_EMPTY")
        .to_owned();
    let create_disp = copy_cfg
        .get("createDisposition")
        .and_then(JsonValue::as_str)
        .unwrap_or("CREATE_IF_NEEDED")
        .to_owned();

    let start_epoch = state.reset_epoch();
    let state_clone = state.clone();
    tokio::task::spawn_blocking(move || {
        run_copy_on_snapshot(
            &state_clone,
            start_epoch,
            &sources,
            &dest_ref,
            &write_disp,
            &create_disp,
        )
    })
    .await
    .map_err(|e| BqError::internal(format!("Copy worker join error: {e}")))??;

    let now = Utc::now();
    Ok(JobRecord {
        job_id,
        project_id: project_id.to_owned(),
        location,
        state: JobStatus::Done,
        created_at: now,
        started_at: Some(now),
        ended_at: Some(now),
        result: Some(Arc::new(QueryResult::empty())),
        error: None,
        total_bytes_processed: 0,
        query: None,
        configuration: Some(serde_json::json!({ "copy": copy_cfg })),
        load_output_rows: None,
        script_meta: JobScriptMeta::default(),
        query_progress: None,
        extract_stats: None,
    })
}

pub(super) fn apply_query_destination(
    eng: &mut Engine,
    default_project: &str,
    query_cfg: &JsonValue,
    qr: &QueryResult,
) -> BqResult<()> {
    let Some(dest_json) = query_cfg.get("destinationTable") else {
        return Ok(());
    };
    let dest_ref = parse_table_ref(dest_json, default_project)?;
    let write_disp = query_cfg
        .get("writeDisposition")
        .and_then(JsonValue::as_str)
        .unwrap_or("WRITE_EMPTY");
    let create_disp = query_cfg
        .get("createDisposition")
        .and_then(JsonValue::as_str)
        .unwrap_or("CREATE_IF_NEEDED");
    let cols: Vec<ColumnSchema> = qr
        .columns
        .iter()
        .map(|c| ColumnSchema::new(&c.name, c.ty.clone()))
        .collect();
    write_rows_with_dispositions(
        eng,
        &dest_ref,
        &cols,
        qr.rows.clone(),
        write_disp,
        create_disp,
    )
}

fn ensure_destination_table(
    eng: &mut Engine,
    dest_ref: &TableRef,
    columns: &[ColumnSchema],
    create_disp: &str,
) -> BqResult<TableRef> {
    if eng.catalog().get_table(dest_ref).is_err() {
        if create_disp.eq_ignore_ascii_case("CREATE_NEVER") {
            return Err(BqError::not_found(format!(
                "Not found: Table {}:{}.{}",
                dest_ref.project, dest_ref.dataset, dest_ref.table
            )));
        }
        let now = Utc::now();
        eng.create_table(
            dest_ref,
            TableMeta {
                name: dest_ref.table.clone(),
                kind: TableKind::Table,
                columns: columns.to_vec(),
                partition_by: None,
                cluster_by: Vec::new(),
                view_query: None,
                created_at: now,
                updated_at: now,
                options: BTreeMap::new(),
                description: None,
                friendly_name: None,
                labels: BTreeMap::new(),
                view_sql: None,
                expiration_ms: None,
                external_uris: Vec::new(),
                external_format: None,
                primary_key: Vec::new(),
            },
        )?;
    }
    Ok(eng.catalog().canonical_table_ref(dest_ref))
}

fn write_snapshot_with_dispositions(
    eng: &mut Engine,
    dest_ref: &TableRef,
    columns: &[ColumnSchema],
    snapshot: TableSnapshot,
    write_disp: &str,
    create_disp: &str,
) -> BqResult<()> {
    let canonical = ensure_destination_table(eng, dest_ref, columns, create_disp)?;
    match write_disp.to_ascii_uppercase().as_str() {
        "WRITE_TRUNCATE" => {
            eng.storage_mut()
                .replace_table_snapshot(&canonical, snapshot);
        }
        "WRITE_EMPTY" => {
            if eng.storage().row_count(&canonical) > 0 {
                return Err(BqError::already_exists(
                    "Destination table already has rows with WRITE_EMPTY",
                ));
            }
            eng.storage_mut().append_snapshot(&canonical, snapshot);
        }
        _ => {
            eng.storage_mut().append_snapshot(&canonical, snapshot);
        }
    }
    Ok(())
}

pub(super) fn write_rows_with_dispositions(
    eng: &mut Engine,
    dest_ref: &TableRef,
    columns: &[ColumnSchema],
    rows: Vec<Vec<BqValue>>,
    write_disp: &str,
    create_disp: &str,
) -> BqResult<()> {
    let canonical = ensure_destination_table(eng, dest_ref, columns, create_disp)?;
    match write_disp.to_ascii_uppercase().as_str() {
        "WRITE_TRUNCATE" => {
            eng.storage_mut().replace_rows(&canonical, rows);
            Ok(())
        }
        "WRITE_EMPTY" => {
            if eng.storage().row_count(&canonical) > 0 {
                return Err(BqError::already_exists(
                    "Destination table already has rows with WRITE_EMPTY",
                ));
            }
            eng.insert_rows(&canonical, rows)
        }
        _ => eng.insert_rows(&canonical, rows),
    }
}

use super::tabledata::split_partition_decorator;

pub(super) fn parse_table_ref(val: &JsonValue, default_proj: &str) -> BqResult<TableRef> {
    let ds = val
        .get("datasetId")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| BqError::invalid_argument("Missing tableReference.datasetId"))?;
    let tbl_raw = val
        .get("tableId")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| BqError::invalid_argument("Missing tableReference.tableId"))?;
    let (tbl, _) = split_partition_decorator(tbl_raw);
    let proj = val
        .get("projectId")
        .and_then(JsonValue::as_str)
        .unwrap_or(default_proj);
    Ok(TableRef::new(proj, ds, tbl))
}
