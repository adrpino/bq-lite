//! Marks the expression that raised an error, for the errors that `BigQuery` reports with a position.

use crate::ast::{Expr, Literal};
use crate::error::{BqError, BqErrorKind, ErrorSite};
use crate::executor::context::{ExecContext, RowRef};
use crate::executor::query::any_child_expr;
use crate::parser::interval_arg::cast_text;
use crate::parser::site::site_key;

use super::eval_node;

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
    ("Arrays of arrays are not supported", None),
    ("GREATEST is not defined for arguments", None),
    ("LEAST is not defined for arguments", None),
    ("NULLIF is not defined for arguments", None),
    ("A valid date part name is required ", Some(0)),
    ("TIMESTAMP_ADD does not support the ", None),
    ("TIMESTAMP_SUB does not support the ", None),
    ("TIMESTAMP_TRUNC does not support the ", None),
    ("Column name ", None),
    ("Cannot construct array with element type ", None),
    ("Cannot use array subquery with column of type ", None),
    ("Invalid interval literal. ", Some(0)),
    ("Interval value must be coercible to INT64 type", Some(0)),
    ("Collation is not allowed on argument ", None),
    ("No matching signature for function COLLATE", None),
    ("The second argument of COLLATE() ", None),
];

/// Errors of literals, which `BigQuery` also reads before it runs the query. The same messages have
/// no position when a cast fails.
const LOCATED_LITERALS: &[&str] = &[
    "Invalid INTERVAL value ",
    "Interval field ",
    "Invalid JSON literal: ",
];

fn is_text_literal(expr: &Expr) -> bool {
    let Expr::Interval { value, .. } = expr else {
        return matches!(expr, Expr::Literal(Literal::String(_) | Literal::Json(_)));
    };
    matches!(value.as_ref(), Expr::Literal(Literal::String(_))) || cast_text(value).is_some()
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

/// The error with the position of `expr`.
#[expect(
    clippy::unnecessary_box_returns,
    reason = "BqResult uses Box<BqError> directly"
)]
pub(in crate::executor) fn error_at(expr: &Expr, mut error: Box<BqError>) -> Box<BqError> {
    error.site = Some(ErrorSite {
        key: site_key(expr),
        part: None,
    });
    error
}

/// Adds the position of `expr` to an error that has none.
pub(super) fn mark_error(expr: &Expr, error: &mut BqError) {
    if error.site.is_none() && error.span.is_none() {
        error.site = error_site(expr, error);
    }
}

/// Finds the innermost part of `expr` that fails with `error`, by evaluating the parts again.
#[cold]
pub(super) fn mark_failed_part(
    expr: &Expr,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
    error: &mut BqError,
) {
    if error.site.is_some() || error.span.is_some() || !has_position(error) {
        return;
    }
    any_child_expr(expr, &mut |part| {
        let Err(found) = eval_node(part, row, ctx) else {
            return false;
        };
        if found.message != error.message {
            return false;
        }
        error.site = found.site;
        mark_failed_part(part, row, ctx, error);
        true
    });
    if error.site.is_none() {
        error.site = error_site(expr, error);
    }
}

fn has_position(error: &BqError) -> bool {
    let is_literal_error = LOCATED_LITERALS
        .iter()
        .any(|start| error.message.starts_with(start));
    is_literal_error
        || LOCATED
            .iter()
            .any(|(start, _)| error.message.starts_with(start))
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
