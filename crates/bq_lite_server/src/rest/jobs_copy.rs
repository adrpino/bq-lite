use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use bq_lite_core::ast::{CreateTableKind, CreateTableStmt, Statement};
use bq_lite_core::executor::{is_script_stmts, ScriptStatementEvent, ScriptStatementObserver};
use bq_lite_core::parser::parse_script;
use bq_lite_core::{BqError, BqResult, BqValue, Engine, ForkMergeStatus, QueryResult};
use serde_json::Value as JsonValue;

use crate::state::ServerState;

use super::jobs_dest::apply_query_destination;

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

/// Outcome of executing a query or script, tracking whether catalog/storage mutations were
/// committed even when a later statement in a non-transactional script failed.
pub(super) struct QueryExecOutcome {
    pub result: BqResult<QueryResult>,
    pub mutated: bool,
}

impl QueryExecOutcome {
    fn from_pair(res: BqResult<(QueryResult, bool)>) -> Self {
        match res {
            Ok((qr, mutated)) => Self {
                result: Ok(qr),
                mutated,
            },
            Err(err) => Self::err(err),
        }
    }

    const fn err(err: Box<BqError>) -> Self {
        Self {
            result: Err(err),
            mutated: false,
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
/// - Matching `BigQuery`, scripts without `BEGIN TRANSACTION` are **not** atomic: when a later
///   statement fails, mutations from earlier statements remain committed (while open
///   `BEGIN TRANSACTION` blocks are rolled back by the core script executor). Single statements
///   remain atomic on failure.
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
) -> QueryExecOutcome {
    let stmts = match parse_script(&req.sql) {
        Ok(stmts) => stmts,
        Err(err) => return QueryExecOutcome::err(err),
    };
    if stmts.len() == 1 {
        match stmts.first() {
            Some(Statement::Query(_)) => {
                let res = execute_single_query_lock_free(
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
                return QueryExecOutcome::from_pair(res);
            }
            Some(Statement::CreateTable(ct))
                if req.dest.is_none()
                    && !ct.temp
                    && ct.kind == CreateTableKind::Table
                    && ct.as_query.is_some() =>
            {
                let res = execute_ctas_lock_free(
                    state,
                    (**ct).clone(),
                    req.default_ds,
                    req.named,
                    req.pos,
                    req.progress,
                    req.cancel,
                )
                .await;
                return QueryExecOutcome::from_pair(res);
            }
            Some(Statement::ExportData(ed)) => {
                let res = super::gcs::execute_export_data_async(
                    state,
                    (**ed).clone(),
                    req.default_ds,
                    req.named,
                    req.pos,
                    req.cancel,
                )
                .await;
                return QueryExecOutcome::from_pair(res);
            }
            _ => {}
        }
    }

    let is_script = is_script_stmts(&stmts);
    let state_clone = state.clone();
    let start_epoch = state.reset_epoch();
    match tokio::task::spawn_blocking(move || {
        execute_mutating_optimistic(&state_clone, start_epoch, &req, is_script)
    })
    .await
    {
        Ok(outcome) => outcome,
        Err(e) => QueryExecOutcome::err(BqError::internal(format!("Query worker join error: {e}"))),
    }
}

const MAX_OPTIMISTIC_ATTEMPTS: usize = 3;

enum CommitAttempt {
    Done(QueryExecOutcome),
    Retry,
}

fn discard_and_gc(state: &ServerState, base: Engine, fork: Engine) {
    drop(fork);
    drop(base);
    state.engine.write().storage_mut().gc_orphaned_chunks();
}

fn try_commit_fork(
    state: &ServerState,
    start_epoch: u64,
    req: &ParallelQueryReq,
    forks: (Engine, Engine),
    qr_res: BqResult<QueryResult>,
) -> CommitAttempt {
    let (base, fork) = forks;
    let _w = state.write_lock.lock();
    if state.reset_epoch() != start_epoch {
        discard_and_gc(state, base, fork);
        return CommitAttempt::Done(QueryExecOutcome::err(BqError::internal(
            "Server was reset during job execution",
        )));
    }
    if is_cancelled(req.cancel.as_ref()) {
        discard_and_gc(state, base, fork);
        return CommitAttempt::Done(QueryExecOutcome::err(Box::new(cancelled_error())));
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
        ForkMergeStatus::Unchanged => CommitAttempt::Done(QueryExecOutcome {
            result: qr_res,
            mutated: false,
        }),
        ForkMergeStatus::Merged => CommitAttempt::Done(QueryExecOutcome {
            result: qr_res,
            mutated: true,
        }),
        ForkMergeStatus::Conflict => CommitAttempt::Retry,
    }
}

fn execute_mutating_optimistic(
    state: &ServerState,
    start_epoch: u64,
    req: &ParallelQueryReq,
    is_script: bool,
) -> QueryExecOutcome {
    for attempt in 0..MAX_OPTIMISTIC_ATTEMPTS {
        if attempt > 0 {
            if let Some(ref parent) = req.script_parent {
                state.clear_child_jobs(&parent.job_id);
            }
        }
        let base = state.engine.read().fork_isolated();
        let mut fork = base.fork_isolated();
        let qr_res = run_sql_and_dest(state, &mut fork, req);
        if qr_res.is_err() && !is_script {
            discard_and_gc(state, base, fork);
            return QueryExecOutcome {
                result: qr_res,
                mutated: false,
            };
        }
        match try_commit_fork(state, start_epoch, req, (base, fork), qr_res) {
            CommitAttempt::Done(out) => return out,
            CommitAttempt::Retry => {}
        }
    }

    // All optimistic attempts conflicted on the same object: run one final isolated fork while
    // holding `state.engine.write()` so no concurrent commit can land and be overwritten.
    execute_mutating_serial_fallback(state, start_epoch, req, is_script)
}

fn execute_mutating_serial_fallback(
    state: &ServerState,
    start_epoch: u64,
    req: &ParallelQueryReq,
    is_script: bool,
) -> QueryExecOutcome {
    let _w = state.write_lock.lock();
    if state.reset_epoch() != start_epoch {
        return QueryExecOutcome::err(BqError::internal("Server was reset during job execution"));
    }
    if is_cancelled(req.cancel.as_ref()) {
        return QueryExecOutcome::err(Box::new(cancelled_error()));
    }
    if let Some(ref parent) = req.script_parent {
        state.clear_child_jobs(&parent.job_id);
    }
    let mut eng = state.engine.write();
    let base = eng.fork_isolated();
    let mut final_fork = base.fork_isolated();
    let qr_res = run_sql_and_dest(state, &mut final_fork, req);
    if is_cancelled(req.cancel.as_ref()) {
        drop(final_fork);
        drop(base);
        eng.storage_mut().gc_orphaned_chunks();
        drop(eng);
        return QueryExecOutcome::err(Box::new(cancelled_error()));
    }
    let mutated = if qr_res.is_ok() || is_script {
        let status = eng.try_merge_fork(&base, &final_fork);
        !matches!(status, ForkMergeStatus::Unchanged)
    } else {
        false
    };
    drop(final_fork);
    drop(base);
    eng.storage_mut().gc_orphaned_chunks();
    drop(eng);
    QueryExecOutcome {
        result: qr_res,
        mutated,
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

/// Temporary tables and transactions end with the script, so they need more than one statement.
fn reject_script_only_statement(stmts: &[Statement]) -> BqResult<()> {
    let message = match stmts {
        [Statement::CreateTable(table)] if table.temp => {
            "Use of CREATE TEMPORARY TABLE requires a script or session"
        }
        [Statement::Transaction(_)] => {
            "Transaction control statements are supported only in scripts or sessions"
        }
        _ => return Ok(()),
    };
    Err(BqError::query(message))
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
    reject_script_only_statement(&stmts)?;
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
