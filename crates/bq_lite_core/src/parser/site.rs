//! Finds parts of a statement in its text, for error positions.
#![expect(
    clippy::redundant_pub_crate,
    reason = "unreachable_pub rejects plain pub here"
)]

use std::collections::hash_map::DefaultHasher;
use std::fmt::{self, Write as _};
use std::hash::Hasher as _;

use crate::ast::{Expr, StatementSpan};
use crate::error::{BqError, SourceSpan};

use super::cursor::Parser;
use super::lexer::tokenize;
use super::token::TokenKind;

/// What comes before the value in `SET x = <value>` and `DECLARE x T DEFAULT <value>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ValueStart {
    Assigned,
    Default,
}

/// Position in the script of a part of the statement.
const fn position_in_script(statement: &StatementSpan, span: SourceSpan) -> (usize, usize) {
    if span.line == 1 {
        (
            statement.start_line,
            statement.start_column + span.column.saturating_sub(1),
        )
    } else {
        (statement.start_line + span.line - 1, span.column)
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
    Some(position_in_script(statement, token.span))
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
    let (line, column) = position_in_script(statement, value.span);
    let span = SourceSpan::new(value.span.offset, line, column, text.len());
    Some((text, span))
}

/// What a position belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SiteKind {
    Expr(u64),
    /// A function call, by its name in upper case.
    Call(String),
    GroupItem,
    OrderItem,
    WindowOrderItem,
    DistinctItem,
    Where,
    UsingColumn(String),
    InsertedValue,
    InsertedQuery,
    AssignedValue,
    CreateQuery,
}

/// Where a part of the query is, and where the operator, operands or arguments in it are.
#[derive(Debug, Clone)]
pub(super) struct Site {
    pub kind: SiteKind,
    pub start: SourceSpan,
    pub parts: Vec<SourceSpan>,
}

impl Site {
    fn position(&self, part: Option<usize>) -> Option<SourceSpan> {
        part.map_or(Some(self.start), |index| self.parts.get(index).copied())
    }
}

struct KeyWriter(DefaultHasher);

impl fmt::Write for KeyWriter {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.0.write(text.as_bytes());
        Ok(())
    }
}

/// Equal expressions have the same key.
pub(crate) fn site_key(expr: &Expr) -> u64 {
    let mut writer = KeyWriter(DefaultHasher::new());
    let _ = write!(writer, "{expr:?}");
    writer.0.finish()
}

/// `Argument 2 to NAME must ...` gives the name and the index of the argument.
fn argument_of(message: &str) -> Option<(SiteKind, Option<usize>)> {
    let (number, rest) = message.strip_prefix("Argument ")?.split_once(" to ")?;
    let (name, _) = rest.split_once(" must ")?;
    let index = number.parse::<usize>().ok()?.checked_sub(1)?;
    Some((SiteKind::Call(name.to_owned()), Some(index)))
}

/// The part of the query that an error message is about.
fn subject(message: &str) -> Option<(SiteKind, Option<usize>)> {
    let line = message.lines().next()?;
    if let Some(name) = line.strip_prefix("No matching signature for aggregate function ") {
        return Some((SiteKind::Call(name.to_owned()), None));
    }
    if line.starts_with("Window ") {
        let (_, name) = line.split_once(" is not allowed for analytic function ")?;
        return Some((SiteKind::Call(name.to_ascii_uppercase()), Some(2)));
    }
    if let Some((name, _)) = line
        .strip_prefix("Column '")
        .and_then(|rest| rest.split_once("' in USING has types that do not support equality"))
    {
        return Some((SiteKind::UsingColumn(name.to_ascii_uppercase()), None));
    }
    if line.starts_with("Column ") && line.ends_with(" cannot be used in SELECT DISTINCT") {
        return Some((SiteKind::DistinctItem, None));
    }
    [
        ("Grouping by expressions of type ", SiteKind::GroupItem),
        (
            "ORDER BY does not support expressions of type ",
            SiteKind::OrderItem,
        ),
        (
            "Ordering by expressions of type ",
            SiteKind::WindowOrderItem,
        ),
        ("WHERE clause should return type BOOL", SiteKind::Where),
        (
            "The argument to ARRAY_AGG must not be an array type",
            SiteKind::Call("ARRAY_AGG".to_owned()),
        ),
        ("MIN is not defined for ", SiteKind::Call("MIN".to_owned())),
        ("MAX is not defined for ", SiteKind::Call("MAX".to_owned())),
        ("Value has type ", SiteKind::InsertedValue),
        ("Query column ", SiteKind::InsertedQuery),
        ("Value of type ", SiteKind::AssignedValue),
        (
            "CREATE TABLE has columns with duplicate name ",
            SiteKind::CreateQuery,
        ),
    ]
    .into_iter()
    .find(|(start, _)| line.starts_with(start))
    .map(|(_, kind)| (kind, None))
    .or_else(|| argument_of(line))
}

fn read_sites(sql: &str) -> Option<Vec<Site>> {
    let mut p = Parser::with_source(tokenize(sql).ok()?, sql.to_owned());
    p.record_sites();
    while !p.at_eof() {
        if !p.eat(&TokenKind::Semicolon) {
            super::parse_single_statement(&mut p).ok()?;
        }
    }
    Some(p.take_sites())
}

/// Position of what the error is about: the first expression equal to the one that failed, or the
/// clause of the message when the query has only one.
pub(crate) fn locate(sql: &str, error: &BqError) -> Option<SourceSpan> {
    if let Some(site) = error.site {
        return read_sites(sql)?
            .iter()
            .filter(|found| found.kind == SiteKind::Expr(site.key))
            .filter_map(|found| found.position(site.part))
            .min_by_key(|span| span.offset);
    }
    let (kind, part) = subject(&error.message)?;
    let sites = read_sites(sql)?;
    let mut spans = sites
        .iter()
        .filter(|found| found.kind == kind)
        .filter_map(|found| found.position(part));
    let only = spans.next()?;
    spans.all(|other| other == only).then_some(only)
}

/// Position of the condition of `IF`.
pub(crate) fn condition_position(statement: &StatementSpan) -> Option<(usize, usize)> {
    let tokens = tokenize(&statement.text).ok()?;
    let condition = tokens
        .first()
        .filter(|token| token.is_kw("IF"))
        .and_then(|_| tokens.get(1))?;
    Some(position_in_script(statement, condition.span))
}

/// Position in the script of what the error of the statement is about.
pub(crate) fn locate_in_statement(
    statement: &StatementSpan,
    error: &BqError,
) -> Option<(usize, usize)> {
    let span = locate(&statement.text, error)?;
    Some(position_in_script(statement, span))
}
