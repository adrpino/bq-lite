//! Marks the expression that raised an error, for the errors that `BigQuery` reports with a position.

use crate::ast::{Expr, Literal};
use crate::error::{BqError, BqErrorKind, BqResult, ErrorSite};
use crate::parser::site::site_key;

/// Messages of errors that `BigQuery` finds before it runs the query. Errors that depend on the
/// data have no position.
const LOCATED: &[(&str, Option<usize>)] = &[
    ("Unrecognized name: ", None),
    ("No matching signature for function ", None),
    ("No matching signature for operator ", None),
    ("Equality is not defined for arguments", None),
    ("Inequality is not defined for arguments", None),
    ("Less than is not defined for arguments", None),
    ("Greater than is not defined for arguments", None),
    ("IN is not defined for arguments", Some(0)),
    ("BETWEEN is not defined for arguments", Some(0)),
    ("First argument to IN UNNEST ", Some(0)),
    ("Invalid cast from ", Some(0)),
    ("Casting between arrays ", Some(0)),
    ("FORMAT is not allowed for cast ", Some(1)),
    ("Invalid type for argument ", None),
    ("Invalid format specifier character ", None),
    ("EXTRACT from ", None),
    ("Argument 1 to CASE must support equality", Some(0)),
    ("NULLIF is not defined for arguments", None),
    ("A valid date part name is required ", Some(0)),
    ("TIMESTAMP_ADD does not support the ", None),
    ("TIMESTAMP_SUB does not support the ", None),
    ("Column name ", None),
];

/// Errors of literals, which `BigQuery` also reads before it runs the query. The same messages have
/// no position when a cast fails.
const LOCATED_LITERALS: &[&str] = &[
    "Invalid INTERVAL value ",
    "Interval field ",
    "Invalid JSON literal: ",
];

fn is_text_literal(expr: &Expr) -> bool {
    let value = if let Expr::Interval { value, .. } = expr {
        value
    } else {
        expr
    };
    matches!(value, Expr::Literal(Literal::String(_) | Literal::Json(_)))
}

/// Where the message points to in the failed expression, if it has a position.
fn error_site(expr: &Expr, error: &BqError) -> Option<ErrorSite> {
    let site = |part| ErrorSite {
        key: site_key(expr),
        part,
    };
    let is_literal_error = LOCATED_LITERALS
        .iter()
        .any(|start| error.message.starts_with(start));
    if is_literal_error {
        return is_text_literal(expr).then(|| site(None));
    }
    if error.kind != BqErrorKind::Query {
        return None;
    }
    LOCATED
        .iter()
        .find(|(start, _)| error.message.starts_with(start))
        .map(|(_, part)| site(*part))
}

/// Keeps the innermost expression: the outer ones see an error that is marked already.
pub(in crate::executor) fn mark_site<T>(expr: &Expr, result: BqResult<T>) -> BqResult<T> {
    result.map_err(|mut error| {
        if error.site.is_none() && error.span.is_none() {
            error.site = error_site(expr, &error);
        }
        error
    })
}

/// Finds the position of the error in the query.
#[expect(
    clippy::unnecessary_box_returns,
    reason = "BqResult uses Box<BqError> directly"
)]
pub(in crate::executor) fn locate_error(sql: &str, mut error: Box<BqError>) -> Box<BqError> {
    if error.span.is_none() {
        error.span = crate::parser::site::locate(sql, &error);
    }
    error
}
