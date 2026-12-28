mod control;
mod errors;
mod observer;
mod vars;

use std::collections::BTreeMap;

use chrono::Utc;

use crate::ast::{DataTypeAst, Statement, TransactionStmt};
use crate::catalog::Catalog;
use crate::error::{BqError, BqResult};
use crate::executor::context::{ExecContext, ScriptBindings};
use crate::executor::ddl::execute_ddl_with_bindings;
use crate::executor::dml::execute_dml_with_bindings;
use crate::executor::output::finish_query_result;
use crate::executor::query::execute_query;
use crate::executor::result::QueryResult;
use crate::parser::SpannedStatement;
use crate::storage::StorageEngine;
use crate::types::{BqType, BqValue};

use control::{
    exec_assert, exec_begin_end, exec_call, exec_case_stmt, exec_execute_immediate, exec_for_in,
    exec_if, exec_loop, exec_raise, exec_repeat, exec_while,
};
use errors::RaisedError;
use vars::{exec_declare, exec_set};

pub use observer::{
    classify_sql, is_child_job_statement, is_script_statement, is_script_stmts,
    statement_type_name, ScriptStackFrame, ScriptStatementEvent, ScriptStatementObserver,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FlowSignal {
    Normal,
    Break,
    Continue,
    Return,
}

#[derive(Default)]
pub(in crate::executor) struct ScriptState<'obs> {
    pub vars: BTreeMap<String, BqValue>,
    pub var_types: BTreeMap<String, BqType>,
    pub var_params: BTreeMap<String, DataTypeAst>,
    raised: Option<RaisedError>,
    handling: Vec<RaisedError>,
    pub sys_vars: BTreeMap<String, BqValue>,
    pub params: BTreeMap<String, BqValue>,
    pub positional_params: Vec<BqValue>,
    pub txn_snapshot: Option<(Catalog, StorageEngine)>,
    pub last_result: QueryResult,
    pub governance: super::context::GovernanceConfig,
    pub call_depth: usize,
    pub observer: Option<&'obs mut dyn ScriptStatementObserver>,
    pub current_frame: Option<ScriptStackFrame>,
    pub parent_frames: Vec<ScriptStackFrame>,
}

impl ScriptState<'_> {
    pub(in crate::executor) fn make_ctx<'a>(
        &'a self,
        catalog: &'a Catalog,
        storage: &'a StorageEngine,
    ) -> ExecContext<'a> {
        ExecContext {
            catalog,
            storage,
            ctes: BTreeMap::new(),
            params: self.params.clone(),
            positional_params: self.positional_params.clone(),
            vars: self.vars.clone(),
            var_types: self.var_types.clone(),
            sys_vars: self.sys_vars.clone(),
            outer_rows: Vec::new(),
            now: Utc::now(),
            governance: self.governance.clone(),
            impure: None,
            subquery_cache: std::cell::RefCell::default(),
            active_frames: std::cell::RefCell::new(Vec::new()),
        }
    }

    fn build_stack_frames(&self) -> Vec<ScriptStackFrame> {
        let mut frames = Vec::with_capacity(self.parent_frames.len() + 1);
        if let Some(ref cur) = self.current_frame {
            frames.push(cur.clone());
        }
        frames.extend(self.parent_frames.iter().rev().cloned());
        frames
    }
}

pub(in crate::executor) fn execute_script_stmts(
    stmts: &[SpannedStatement],
    catalog: &mut Catalog,
    storage: &mut StorageEngine,
) -> BqResult<QueryResult> {
    execute_script_stmts_with_params(stmts, catalog, storage, &BTreeMap::new(), &[])
}

pub(in crate::executor) fn execute_script_stmts_with_params(
    stmts: &[SpannedStatement],
    catalog: &mut Catalog,
    storage: &mut StorageEngine,
    params: &BTreeMap<String, BqValue>,
    positional: &[BqValue],
) -> BqResult<QueryResult> {
    execute_script_stmts_with_governance(
        stmts,
        catalog,
        storage,
        params,
        positional,
        &super::context::GovernanceConfig::default(),
    )
}

/// One statement, also after `CREATE TEMP FUNCTION`, is a query and not a script.
fn is_script(stmts: &[SpannedStatement]) -> bool {
    let mut rest = stmts
        .iter()
        .skip_while(|s| matches!(&s.stmt, Statement::CreateFunction(function) if function.temp));
    match (rest.next(), rest.next()) {
        (Some(only), None) => !is_child_job_statement(&only.stmt),
        (None, _) => false,
        _ => true,
    }
}

pub(in crate::executor) fn execute_script_stmts_with_governance(
    stmts: &[SpannedStatement],
    catalog: &mut Catalog,
    storage: &mut StorageEngine,
    params: &BTreeMap<String, BqValue>,
    positional: &[BqValue],
    governance: &super::context::GovernanceConfig,
) -> BqResult<QueryResult> {
    let mut state = ScriptState {
        params: params.clone(),
        positional_params: positional.to_vec(),
        governance: governance.clone(),
        ..ScriptState::default()
    };
    state
        .sys_vars
        .insert("row_count".to_owned(), BqValue::Int64(0));
    let res = exec_block(stmts, catalog, storage, &mut state);
    rollback_open_txn(&mut state, catalog, storage);
    if let Err(err) = res {
        return Err(match state.raised.take() {
            Some(raised) if is_script(stmts) => raised.into_script_error(),
            _ => err,
        });
    }
    Ok(state.last_result)
}

pub(in crate::executor) fn execute_spanned_script_with_observer(
    stmts: &[SpannedStatement],
    catalog: &mut Catalog,
    storage: &mut StorageEngine,
    params: (&BTreeMap<String, BqValue>, &[BqValue]),
    governance: &super::context::GovernanceConfig,
    observer: Option<&mut dyn ScriptStatementObserver>,
) -> BqResult<QueryResult> {
    let mut state = ScriptState {
        params: params.0.clone(),
        positional_params: params.1.to_vec(),
        governance: governance.clone(),
        observer,
        ..ScriptState::default()
    };
    state
        .sys_vars
        .insert("row_count".to_owned(), BqValue::Int64(0));
    let res = exec_block(stmts, catalog, storage, &mut state);
    rollback_open_txn(&mut state, catalog, storage);
    if let Err(err) = res {
        return Err(match state.raised.take() {
            Some(raised) if is_script(stmts) => raised.into_script_error(),
            _ => err,
        });
    }
    Ok(state.last_result)
}

pub(super) fn rollback_open_txn(
    state: &mut ScriptState<'_>,
    catalog: &mut Catalog,
    storage: &mut StorageEngine,
) {
    if let Some((cat, st)) = state.txn_snapshot.take() {
        *catalog = cat;
        *storage = st;
    }
}

pub(super) fn exec_block(
    stmts: &[SpannedStatement],
    catalog: &mut Catalog,
    storage: &mut StorageEngine,
    state: &mut ScriptState<'_>,
) -> BqResult<FlowSignal> {
    for spanned in stmts {
        let prev = state.current_frame.replace(ScriptStackFrame {
            start_line: spanned.span.start_line,
            start_column: spanned.span.start_column,
            end_line: spanned.span.end_line,
            end_column: spanned.span.end_column,
            text: spanned.span.text.clone(),
            procedure_id: None,
        });
        let res = exec_single_stmt(&spanned.stmt, catalog, storage, state);
        if let Err(err) = &res {
            state.note_error(err, &spanned.stmt);
        }
        state.current_frame = prev;
        let sig = res?;
        if sig != FlowSignal::Normal {
            return Ok(sig);
        }
    }
    Ok(FlowSignal::Normal)
}

pub(super) fn exec_single_stmt(
    stmt: &Statement,
    catalog: &mut Catalog,
    storage: &mut StorageEngine,
    state: &mut ScriptState<'_>,
) -> BqResult<FlowSignal> {
    if state.observer.is_none() || !is_child_job_statement(stmt) {
        return exec_single_stmt_body(stmt, catalog, storage, state);
    }
    let event = ScriptStatementEvent {
        statement_type: statement_type_name(stmt),
        sql: state
            .current_frame
            .as_ref()
            .map(|f| f.text.clone())
            .unwrap_or_default(),
        stack_frames: state.build_stack_frames(),
    };
    let handle = state
        .observer
        .as_mut()
        .and_then(|obs| obs.on_statement_start(&event));
    match exec_single_stmt_body(stmt, catalog, storage, state) {
        Ok(sig) => {
            if let Some(obs) = state.observer.as_mut() {
                obs.on_statement_end(handle.as_deref(), Some(&state.last_result), None);
            }
            Ok(sig)
        }
        Err(err) => {
            if let Some(obs) = state.observer.as_mut() {
                obs.on_statement_end(handle.as_deref(), None, Some(&err));
            }
            Err(err)
        }
    }
}

fn exec_single_stmt_body(
    stmt: &Statement,
    catalog: &mut Catalog,
    storage: &mut StorageEngine,
    state: &mut ScriptState<'_>,
) -> BqResult<FlowSignal> {
    if state
        .governance
        .cancel
        .as_ref()
        .is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
    {
        return Err(BqError::stopped(
            "Job execution was cancelled: User requested cancellation",
        ));
    }
    if let Statement::Query(q) = stmt {
        let ctx = state.make_ctx(catalog, storage);
        let qr = execute_query(q, &ctx).and_then(finish_query_result)?;
        let cnt = i64::try_from(qr.rows.len()).unwrap_or(i64::MAX);
        state
            .sys_vars
            .insert("row_count".to_owned(), BqValue::Int64(cnt));
        state.last_result = qr;
        return Ok(FlowSignal::Normal);
    }
    let bindings = ScriptBindings {
        vars: Some(&state.vars),
        params: Some(&state.params),
        positional: &state.positional_params,
        allow_local_file_uris: state.governance.allow_local_file_uris,
        cancel: state.governance.cancel.as_ref(),
    };
    if let Some(res) = execute_ddl_with_bindings(stmt, catalog, storage, bindings)? {
        state.last_result = res;
        return Ok(FlowSignal::Normal);
    }
    if let Some(res) = execute_dml_with_bindings(stmt, catalog, storage, bindings)? {
        let cnt = i64::try_from(res.rows_affected).unwrap_or(i64::MAX);
        state
            .sys_vars
            .insert("row_count".to_owned(), BqValue::Int64(cnt));
        state.last_result = res;
        return Ok(FlowSignal::Normal);
    }

    match stmt {
        Statement::Declare(d) => exec_declare(d, catalog, storage, state),
        Statement::Set(s) => exec_set(s, catalog, storage, state),
        Statement::If(i) => exec_if(i, catalog, storage, state),
        Statement::Case(c) => exec_case_stmt(c, catalog, storage, state),
        Statement::Loop(body) => exec_loop(body, catalog, storage, state),
        Statement::While(w) => exec_while(w, catalog, storage, state),
        Statement::Repeat(r) => exec_repeat(r, catalog, storage, state),
        Statement::ForIn(f) => exec_for_in(f, catalog, storage, state),
        Statement::BeginEnd(b) => exec_begin_end(b, catalog, storage, state),
        Statement::ExecuteImmediate(ei) => exec_execute_immediate(ei, catalog, storage, state),
        Statement::Call(c) => exec_call(c, catalog, storage, state),
        Statement::Raise(r) => exec_raise(r, catalog, storage, state),
        Statement::Assert(a) => exec_assert(a, catalog, storage, state),
        Statement::Transaction(tx) => exec_transaction(*tx, catalog, storage, state),
        Statement::Break => Ok(FlowSignal::Break),
        Statement::Continue => Ok(FlowSignal::Continue),
        Statement::Return => Ok(FlowSignal::Return),
        Statement::Invalid(invalid) => Err(invalid.to_error()),
        Statement::Query(_)
        | Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_)
        | Statement::Merge(_)
        | Statement::Truncate(_)
        | Statement::CreateTable(_)
        | Statement::AlterTable(_)
        | Statement::AlterSchema(_)
        | Statement::AlterView(_)
        | Statement::Drop(_)
        | Statement::CreateSchema(_)
        | Statement::CreateConstant(_)
        | Statement::CreateView(_)
        | Statement::CreateFunction(_)
        | Statement::CreateProcedure(_)
        | Statement::CreateRowAccessPolicy(_)
        | Statement::ExportData(_)
        | Statement::LoadData(_) => Ok(FlowSignal::Normal),
    }
}

fn exec_transaction(
    tx: TransactionStmt,
    catalog: &mut Catalog,
    storage: &mut StorageEngine,
    state: &mut ScriptState<'_>,
) -> BqResult<FlowSignal> {
    let open = state.txn_snapshot.take();
    match (tx, open) {
        (TransactionStmt::Begin, None) => {
            state.txn_snapshot = Some((catalog.clone(), storage.clone()));
        }
        (TransactionStmt::Begin, open) => {
            state.txn_snapshot = open;
            return Err(BqError::query(
                "Cannot begin a nested transaction in an active transaction",
            ));
        }
        (TransactionStmt::Commit, Some(_)) => {}
        (TransactionStmt::Rollback, Some((cat, st))) => {
            *catalog = cat;
            *storage = st;
        }
        (TransactionStmt::Commit, None) => {
            return Err(BqError::query("There is no active transaction to commit"));
        }
        (TransactionStmt::Rollback, None) => {
            return Err(BqError::query("There is no active transaction to rollback"));
        }
    }
    Ok(FlowSignal::Normal)
}
