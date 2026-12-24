//! What `@@error.*` shows inside an exception handler.

use std::collections::BTreeMap;

use crate::ast::Statement;
use crate::error::{BqError, BqErrorKind};
use crate::parser::site::name_position;
use crate::types::BqValue;

use super::{ScriptStackFrame, ScriptState};

/// An error together with the innermost statement that raised it.
#[derive(Debug, Clone)]
pub(super) struct RaisedError {
    pub error: BqError,
    prefix: &'static str,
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
        let message = if is_raise || is_script_rule(error, stmt) {
            error.message.clone()
        } else {
            let (line, column) = error_position(error, frame);
            format!("{prefix}{} at [{line}:{column}]", error.message)
        };
        Self {
            error: error.clone(),
            prefix,
            message,
            statement_text: frame.text.clone(),
            stack_trace: format!("At [{}:{}]\n", frame.start_line, frame.start_column),
        }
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

/// The position of the unknown name or the coerced expression, otherwise the statement start.
fn error_position(error: &BqError, frame: &ScriptStackFrame) -> (usize, usize) {
    if let Some(span) = error.span {
        return (span.line, span.column);
    }
    error
        .message
        .strip_prefix("Unrecognized name: ")
        .and_then(|name| name_position(&frame.statement(), name))
        .unwrap_or((frame.start_line, frame.start_column))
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
