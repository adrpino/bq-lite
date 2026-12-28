use crate::ast::{CreateTableKind, DropObjectKind, FunctionKind, Statement, StatementSpan};
use crate::error::BqError;
use crate::executor::result::QueryResult;
use crate::parser::parse_script;

/// A single frame in a `BigQuery` `scriptStatistics.stackFrames` trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptStackFrame {
    pub start_line: usize,
    pub start_column: usize,
    pub end_line: usize,
    pub end_column: usize,
    pub text: String,
    pub procedure_id: Option<String>,
}

impl ScriptStackFrame {
    pub(super) fn statement(&self) -> StatementSpan {
        StatementSpan {
            start_line: self.start_line,
            start_column: self.start_column,
            end_line: self.end_line,
            end_column: self.end_column,
            text: self.text.clone(),
        }
    }
}

/// Metadata emitted when a script statement starts executing.
#[derive(Debug, Clone)]
pub struct ScriptStatementEvent {
    pub statement_type: &'static str,
    pub sql: String,
    pub stack_frames: Vec<ScriptStackFrame>,
}

/// Lifecycle callback for observing child statements executed inside a script.
pub trait ScriptStatementObserver {
    /// Invoked immediately before a child statement begins executing.
    /// Returns an optional opaque handle (e.g. child job ID) passed back to [`Self::on_statement_end`].
    fn on_statement_start(&mut self, event: &ScriptStatementEvent) -> Option<String>;

    /// Invoked immediately after the child statement finishes (whether `Ok` or `Err`).
    fn on_statement_end(
        &mut self,
        handle: Option<&str>,
        result: Option<&QueryResult>,
        error: Option<&BqError>,
    );
}

/// Maps a parsed [`Statement`] to its `BigQuery` `statistics.query.statementType` name.
#[must_use]
pub fn statement_type_name(stmt: &Statement) -> &'static str {
    match stmt {
        Statement::Query(_) => "SELECT",
        Statement::Insert(_) => "INSERT",
        Statement::Update(_) => "UPDATE",
        Statement::Delete(_) => "DELETE",
        Statement::Merge(_) => "MERGE",
        Statement::Truncate(_) => "TRUNCATE_TABLE",
        Statement::CreateTable(ct) => {
            if ct.as_query.is_some() {
                "CREATE_TABLE_AS_SELECT"
            } else {
                match ct.kind {
                    CreateTableKind::External => "CREATE_EXTERNAL_TABLE",
                    CreateTableKind::Snapshot => "CREATE_SNAPSHOT_TABLE",
                    CreateTableKind::Table
                    | CreateTableKind::Like
                    | CreateTableKind::Copy
                    | CreateTableKind::Clone => "CREATE_TABLE",
                }
            }
        }
        Statement::AlterTable(_) => "ALTER_TABLE",
        Statement::AlterSchema(_) => "ALTER_SCHEMA",
        Statement::AlterView(_) => "ALTER_VIEW",
        Statement::Drop(d) => match d.kind {
            DropObjectKind::Table => "DROP_TABLE",
            DropObjectKind::ExternalTable => "DROP_EXTERNAL_TABLE",
            DropObjectKind::Schema => "DROP_SCHEMA",
            DropObjectKind::View => "DROP_VIEW",
            DropObjectKind::MaterializedView => "DROP_MATERIALIZED_VIEW",
            DropObjectKind::Function => "DROP_FUNCTION",
            DropObjectKind::TableFunction => "DROP_TABLE_FUNCTION",
            DropObjectKind::Procedure => "DROP_PROCEDURE",
            DropObjectKind::SnapshotTable => "DROP_SNAPSHOT_TABLE",
            DropObjectKind::RowAccessPolicy => "DROP_ROW_ACCESS_POLICY",
        },
        Statement::CreateSchema(_) => "CREATE_SCHEMA",
        Statement::CreateConstant(_) => "CREATE_CONSTANT",
        Statement::CreateView(cv) => {
            if cv.materialized {
                "CREATE_MATERIALIZED_VIEW"
            } else {
                "CREATE_VIEW"
            }
        }
        Statement::CreateFunction(cf) => match cf.kind {
            FunctionKind::Scalar => "CREATE_FUNCTION",
            FunctionKind::Table => "CREATE_TABLE_FUNCTION",
        },
        Statement::CreateProcedure(_) => "CREATE_PROCEDURE",
        Statement::CreateRowAccessPolicy(_) => "CREATE_ROW_ACCESS_POLICY",
        Statement::ExportData(_) => "EXPORT_DATA",
        Statement::LoadData(_) => "LOAD_DATA",
        Statement::Assert(_) => "ASSERT",
        Statement::Declare(_)
        | Statement::Set(_)
        | Statement::If(_)
        | Statement::Case(_)
        | Statement::Loop(_)
        | Statement::While(_)
        | Statement::Repeat(_)
        | Statement::ForIn(_)
        | Statement::BeginEnd(_)
        | Statement::ExecuteImmediate(_)
        | Statement::Call(_)
        | Statement::Raise(_)
        | Statement::Transaction(_)
        | Statement::Break
        | Statement::Continue
        | Statement::Return
        | Statement::Invalid(_) => "SCRIPT",
    }
}

/// Returns `true` for procedural scripting statements that run as a `BigQuery` `SCRIPT` job.
#[must_use]
pub const fn is_script_statement(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Declare(_)
            | Statement::Set(_)
            | Statement::If(_)
            | Statement::Case(_)
            | Statement::Loop(_)
            | Statement::While(_)
            | Statement::Repeat(_)
            | Statement::ForIn(_)
            | Statement::BeginEnd(_)
            | Statement::ExecuteImmediate(_)
            | Statement::Call(_)
            | Statement::Raise(_)
            | Statement::Assert(_)
            | Statement::Transaction(_)
            | Statement::Break
            | Statement::Continue
            | Statement::Return
    )
}

/// Returns `true` for statements that produce an observable child job when executed inside a script.
#[must_use]
pub const fn is_child_job_statement(stmt: &Statement) -> bool {
    matches!(
        stmt,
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
            | Statement::LoadData(_)
            | Statement::Assert(_)
    )
}

/// Returns `true` when the parsed statements represent a `BigQuery` `SCRIPT` job rather than a
/// single non-procedural statement.
#[must_use]
pub fn is_script_stmts(stmts: &[Statement]) -> bool {
    stmts.len() > 1 || stmts.first().is_some_and(is_script_statement)
}

/// Classifies a SQL string as `(is_script, statement_type)`.
/// Returns `(false, None)` if the SQL fails to parse or is empty.
#[must_use]
pub fn classify_sql(sql: &str) -> (bool, Option<&'static str>) {
    let Ok(stmts) = parse_script(sql) else {
        return (false, None);
    };
    if stmts.is_empty() {
        return (false, None);
    }
    if is_script_stmts(&stmts) {
        (true, Some("SCRIPT"))
    } else {
        (false, stmts.first().map(statement_type_name))
    }
}
