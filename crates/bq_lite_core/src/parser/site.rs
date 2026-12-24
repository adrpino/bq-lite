//! Finds parts of a statement in its text, for error positions.
#![expect(
    clippy::redundant_pub_crate,
    reason = "unreachable_pub rejects plain pub here"
)]

use crate::ast::StatementSpan;
use crate::error::SourceSpan;

use super::lexer::tokenize;
use super::token::{Token, TokenKind};

/// What comes before the value in `SET x = <value>` and `DECLARE x T DEFAULT <value>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ValueStart {
    Assigned,
    Default,
}

/// Position in the script of a token of the statement.
const fn position_in_script(statement: &StatementSpan, token: &Token) -> (usize, usize) {
    if token.span.line == 1 {
        (
            statement.start_line,
            statement.start_column + token.span.column.saturating_sub(1),
        )
    } else {
        (
            statement.start_line + token.span.line - 1,
            token.span.column,
        )
    }
}

/// Position of a name that the statement uses.
#[expect(clippy::wildcard_enum_match_arm, reason = "Only identifiers are names")]
pub(crate) fn name_position(statement: &StatementSpan, name: &str) -> Option<(usize, usize)> {
    let first = name.split('.').next().unwrap_or(name);
    let tokens = tokenize(&statement.text).ok()?;
    let token = tokens.iter().find(|token| match &token.kind {
        TokenKind::Ident(ident) | TokenKind::QuotedIdent(ident) => {
            ident.eq_ignore_ascii_case(first)
        }
        _ => false,
    })?;
    Some(position_in_script(statement, token))
}

/// Text and position of the value that a statement assigns.
pub(crate) fn value_after(
    statement: &StatementSpan,
    start: ValueStart,
) -> Option<(String, SourceSpan)> {
    let tokens = tokenize(&statement.text).ok()?;
    let marker = tokens.iter().position(|token| match start {
        ValueStart::Assigned => token.kind == TokenKind::Eq,
        ValueStart::Default => token.is_kw("DEFAULT"),
    })?;
    let value = tokens.get(marker + 1)?;
    let text = statement
        .text
        .get(value.span.offset..)?
        .trim_end()
        .to_owned();
    let (line, column) = position_in_script(statement, value);
    let span = SourceSpan::new(value.span.offset, line, column, text.len());
    Some((text, span))
}
