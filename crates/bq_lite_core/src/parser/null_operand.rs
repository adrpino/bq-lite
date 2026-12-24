//! Operators do not accept a literal NULL, not even in parentheses.

use crate::ast::{Expr, Literal};
use crate::error::{BqError, BqResult, SourceSpan};

use super::cursor::Parser;

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only parentheses keep an expression a literal"
)]
fn is_literal_null(expr: &Expr) -> bool {
    match expr {
        Expr::Grouped(inner) => is_literal_null(inner),
        _ => matches!(expr, Expr::Literal(Literal::Null)),
    }
}

/// `operator` is the position of the operator, which the message repeats as it was written.
pub(super) fn reject_null_operands(
    p: &Parser,
    operator: SourceSpan,
    operands: &[&Expr],
) -> BqResult<()> {
    if !operands.iter().any(|expr| is_literal_null(expr)) {
        return Ok(());
    }
    let written = p
        .source_text()
        .get(operator.offset..operator.offset + operator.length)
        .unwrap_or_default()
        .to_ascii_uppercase();
    Err(BqError::query(format!("Operands of {written} cannot be literal NULL")).with_span(operator))
}
