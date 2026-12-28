//! Operators do not accept a literal NULL, not even in parentheses.

use crate::ast::{Expr, Literal};
use crate::error::SourceSpan;

use super::cursor::Parser;

/// How many parentheses are around a literal NULL.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only parentheses keep an expression a literal"
)]
fn null_depth(expr: &Expr) -> Option<usize> {
    match expr {
        Expr::Grouped(inner) => null_depth(inner).map(|depth| depth + 1),
        Expr::Literal(Literal::Null) => Some(0),
        _ => None,
    }
}

/// The message repeats the operator as it was written and points to the first NULL. The operands
/// come with the position of their first token.
pub(super) fn reject_null_operands(
    p: &mut Parser,
    operator: SourceSpan,
    operands: &[(&Expr, usize)],
) {
    let Some(null) = operands
        .iter()
        .find_map(|(expr, start)| Some(start + null_depth(expr)?))
    else {
        return;
    };
    let written = p
        .source_text()
        .get(operator.offset..operator.offset + operator.length)
        .unwrap_or_default()
        .to_ascii_uppercase();
    p.defer(
        format!("Operands of {written} cannot be literal NULL"),
        p.span_at(null),
    );
}
