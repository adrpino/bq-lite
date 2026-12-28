//! What `@@error.*` shows inside an exception handler.

use std::collections::BTreeMap;

use crate::ast::Statement;
use crate::error::{BqError, BqErrorKind, SourceSpan};
use crate::parser::site::{
    condition_position, locate_in_statement, name_position, value_after, ValueStart,
};
use crate::types::BqValue;

use super::{ScriptStackFrame, ScriptState};

/// An error together with the innermost statement that raised it.
#[derive(Debug, Clone)]
pub(super) struct RaisedError {
    pub error: BqError,
    prefix: &'static str,
    /// No handler catches the errors of `BEGIN`, `COMMIT` and `ROLLBACK TRANSACTION`.
    in_transaction: bool,
    message: String,
    statement_text: String,
    stack_trace: String,
}

impl RaisedError {
    pub(super) fn new(error: &BqError, stmt: &Statement, frame: &ScriptStackFrame) -> Self {
        let is_raise = matches!(stmt, Statement::Raise(raise) if raise.message.is_some());
        let prefix = match error.kind {
            _ if is_raise || is_script_rule(error, stmt) => "",
            BqErrorKind::Syntax
            | BqErrorKind::Query
            | BqErrorKind::Semantic
            | BqErrorKind::InvalidArgument => "Query error: ",
            BqErrorKind::PermissionDenied
            | BqErrorKind::NotFound
            | BqErrorKind::AlreadyExists
            | BqErrorKind::Stopped
            | BqErrorKind::Unimplemented
            | BqErrorKind::Internal => "",
        };
        let (line, column) = error_position(error, stmt, frame);
        let message = if is_raise || is_script_rule(error, stmt) {
            error.message.clone()
        } else {
            format!("{prefix}{} at [{line}:{column}]", error.message)
        };
        let mut error = error.clone();
        error.span = Some(SourceSpan::new(0, line, column, 0));
        Self {
            error,
            prefix,
            in_transaction: matches!(stmt, Statement::Transaction(_)),
            message,
            statement_text: frame.text.clone(),
            stack_trace: format!("At [{}:{}]\n", frame.start_line, frame.start_column),
        }
    }

    pub(super) const fn is_uncatchable(&self) -> bool {
        self.in_transaction
    }

    /// The error that the job of the whole script ends with.
    #[expect(
        clippy::unnecessary_box_returns,
        reason = "BqResult uses Box<BqError> directly"
    )]
    pub(super) fn into_script_error(self) -> Box<BqError> {
        let mut error = self.error;
        error.message.insert_str(0, self.prefix);
        Box::new(error)
    }

    pub(super) fn publish(&self, sys_vars: &mut BTreeMap<String, BqValue>) {
        for (name, value) in [
            ("error.message", &self.message),
            ("error.statement_text", &self.statement_text),
            ("error.formatted_stack_trace", &self.stack_trace),
        ] {
            sys_vars.insert(name.to_owned(), BqValue::String(value.clone()));
        }
    }
}

/// Rules of the script itself, not of the SQL in it, are reported as they are.
fn is_script_rule(error: &BqError, stmt: &Statement) -> bool {
    let is_assignment = matches!(stmt, Statement::Set(_) | Statement::Declare(_));
    matches!(stmt, Statement::Transaction(_))
        || (is_assignment && error.message.contains(" but got a value "))
        || [
            "Undeclared variable: ",
            "Variable '",
            "Variables returned by Dynamic SQL ",
            "Value returned by Dynamic SQL ",
            "DynamicSQL may only return ",
        ]
        .iter()
        .any(|start| error.message.starts_with(start))
}

/// The position of what the message is about, otherwise the statement start.
fn error_position(error: &BqError, stmt: &Statement, frame: &ScriptStackFrame) -> (usize, usize) {
    let message = error.message.as_str();
    if message.starts_with("Variables returned by Dynamic SQL ")
        || message.starts_with("Value returned by Dynamic SQL ")
        || message.starts_with("DynamicSQL may only return ")
    {
        return (1, 1);
    }
    let start = (frame.start_line, frame.start_column);
    if let Some(span) = error.span {
        return (span.line, span.column);
    }
    if message == "Parameterized types are not allowed in CAST expressions." {
        return start;
    }
    let statement = frame.statement();
    if message.contains(" has maximum length ") {
        let value = if matches!(stmt, Statement::Set(_)) {
            value_after(&statement, ValueStart::Assigned)
        } else if matches!(stmt, Statement::Declare(_)) {
            value_after(&statement, ValueStart::Default)
        } else {
            None
        };
        return value.map_or(start, |(_, span)| (span.line, span.column));
    }
    let name = message
        .strip_prefix("Unrecognized name: ")
        .or_else(|| message.strip_prefix("Undeclared variable: "))
        .or_else(|| {
            message
                .strip_prefix("Variable '")
                .and_then(|rest| rest.strip_suffix("' redeclaration"))
        });
    locate_in_statement(&statement, error)
        .or_else(|| name.and_then(|name| name_position(&statement, name)))
        .or_else(|| condition_position(&statement))
        .unwrap_or(start)
}

impl ScriptState<'_> {
    /// Remembers the innermost failing statement; the outer ones see the same error pass by.
    pub(super) fn note_error(&mut self, error: &BqError, stmt: &Statement) {
        if self.raised.is_some() {
            return;
        }
        if let Some(frame) = &self.current_frame {
            self.raised = Some(RaisedError::new(error, stmt, frame));
        }
    }

    /// Shows the error of the enclosing handler again, or none.
    pub(super) fn restore_error_vars(&mut self) {
        if let Some(outer) = self.handling.last() {
            outer.publish(&mut self.sys_vars);
        } else {
            self.sys_vars.retain(|name, _| !name.starts_with("error."));
        }
    }
}
