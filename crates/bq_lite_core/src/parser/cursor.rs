use crate::ast::{Expr, Ident, ObjectName, OptionEntry};
use crate::error::{BqError, BqResult, SourceSpan};

use super::site::{site_key, Site, SiteKind};
use super::token::{is_reserved_keyword, Token, TokenKind};

const MAX_PARSE_DEPTH: usize = 48;
pub(super) const IN_CAST: &str = "Parameterized types are not allowed in CAST expressions.";

pub(super) struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
    pending_gt: usize,
    source: String,
    /// Inside `EXCEPTION WHEN ERROR THEN`, where `RAISE` alone is allowed.
    pub(super) in_handler: bool,
    /// Inside the type of a table column, where `COLLATE` is allowed.
    pub(super) in_column_type: bool,
    /// The first error of the current statement that is not a syntax error.
    deferred: Option<Box<BqError>>,
    /// Where every expression is, when a failed query is read again to find the error.
    sites: Option<Vec<Site>>,
}

impl Parser {
    #[must_use]
    pub(super) const fn new(tokens: Vec<Token>) -> Self {
        Self {
            tokens,
            pos: 0,
            depth: 0,
            pending_gt: 0,
            source: String::new(),
            in_handler: false,
            deferred: None,
            sites: None,
            in_column_type: false,
        }
    }

    #[must_use]
    pub(super) const fn with_source(tokens: Vec<Token>, source: String) -> Self {
        Self {
            tokens,
            pos: 0,
            depth: 0,
            pending_gt: 0,
            source,
            in_handler: false,
            deferred: None,
            sites: None,
            in_column_type: false,
        }
    }

    #[must_use]
    pub(super) fn slice_from(&self, start_offset: usize) -> Option<String> {
        let end = self.prev_end_offset();
        self.source
            .get(start_offset..end)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    #[must_use]
    pub(super) fn prev_end_offset(&self) -> usize {
        self.pos
            .checked_sub(1)
            .and_then(|idx| self.tokens.get(idx))
            .map_or(self.source.len(), |t| t.span.offset + t.span.length)
    }

    #[must_use]
    pub(super) fn source_text(&self) -> &str {
        &self.source
    }

    pub(super) fn with_depth<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> BqResult<T>,
    ) -> BqResult<T> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(BqError::syntax(
                "Maximum query nesting depth exceeded",
                self.current_span(),
            ));
        }
        self.depth += 1;
        let res = f(self);
        self.depth -= 1;
        res
    }

    #[must_use]
    pub(super) const fn save_pos(&self) -> usize {
        self.pos
    }

    pub(super) fn restore_pos(&mut self, pos: usize) {
        self.pos = pos;
        self.pending_gt = 0;
        let start = self.peek().span.offset;
        if self
            .deferred
            .as_ref()
            .and_then(|err| err.span)
            .is_some_and(|span| span.offset >= start)
        {
            self.deferred = None;
        }
    }

    /// Records an error that `BigQuery` reports only when the statement runs, after the syntax of
    /// the whole script is checked. The first one of a statement wins.
    pub(super) fn defer(&mut self, message: impl Into<String>, span: SourceSpan) {
        if self.deferred.is_none() {
            self.deferred = Some(BqError::query(message).with_span(span));
        }
    }

    pub(super) fn defer_without_position(&mut self, message: impl Into<String>) {
        if self.deferred.is_none() {
            self.deferred = Some(BqError::query(message));
        }
    }

    /// `BigQuery` gives no position for types with parameters in `CAST`.
    pub(super) fn take_deferred(&mut self) -> Option<Box<BqError>> {
        let mut error = self.deferred.take()?;
        if error.message == IN_CAST {
            error.span = None;
        }
        Some(error)
    }

    pub(super) fn set_deferred(&mut self, error: Option<Box<BqError>>) {
        self.deferred = error;
    }

    /// The recorded error, once all the input is read.
    pub(super) fn finish<T>(&mut self, parsed: T) -> BqResult<T> {
        self.take_deferred().map_or(Ok(parsed), Err)
    }

    pub(super) fn record_sites(&mut self) {
        self.sites = Some(Vec::new());
    }

    pub(super) fn take_sites(&mut self) -> Vec<Site> {
        self.sites.take().unwrap_or_default()
    }

    /// Notes where an expression starts and where the parts are that errors point to.
    pub(super) fn record(&mut self, expr: &Expr, start: usize, parts: &[usize]) {
        if self.sites.is_some() {
            self.record_kind(SiteKind::Expr(site_key(expr)), start, parts);
        }
    }

    pub(super) fn record_kind(&mut self, kind: SiteKind, start: usize, parts: &[usize]) {
        if self.sites.is_none() {
            return;
        }
        let site = Site {
            kind,
            start: self.span_at(start),
            parts: parts.iter().map(|&pos| self.span_at(pos)).collect(),
        };
        if let Some(sites) = &mut self.sites {
            sites.push(site);
        }
    }

    /// Notes where the next expression starts.
    pub(super) fn record_next(&mut self, kind: SiteKind) {
        let start = self.save_pos();
        self.record_kind(kind, start, &[]);
    }

    #[must_use]
    pub(super) fn kind_at(&self, pos: usize) -> Option<&TokenKind> {
        self.tokens.get(pos).map(|token| &token.kind)
    }

    /// Span of the token at a saved position.
    #[must_use]
    pub(super) fn span_at(&self, pos: usize) -> SourceSpan {
        self.tokens.get(pos).unwrap_or(&EOF_TOKEN).span
    }

    #[must_use]
    pub(super) fn peek(&self) -> &Token {
        self.tokens
            .get(self.pos)
            .or_else(|| self.tokens.last())
            .unwrap_or(&EOF_TOKEN)
    }

    #[must_use]
    pub(super) fn peek_n(&self, n: usize) -> &Token {
        self.tokens
            .get(self.pos + n)
            .or_else(|| self.tokens.last())
            .unwrap_or(&EOF_TOKEN)
    }

    #[must_use]
    pub(super) fn current_span(&self) -> SourceSpan {
        self.peek().span
    }

    #[must_use]
    pub(super) fn at_eof(&self) -> bool {
        self.pending_gt == 0 && matches!(self.peek().kind, TokenKind::Eof)
    }

    pub(super) fn advance(&mut self) -> Token {
        let tok = self.peek().clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    #[must_use]
    pub(super) fn is_kw(&self, kw: &str) -> bool {
        self.pending_gt == 0 && self.peek().is_kw(kw)
    }

    #[must_use]
    pub(super) fn is_kw_n(&self, n: usize, kw: &str) -> bool {
        self.pending_gt == 0 && self.peek_n(n).is_kw(kw)
    }

    pub(super) fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.advance();
            true
        } else {
            false
        }
    }

    pub(super) fn expect_kw(&mut self, kw: &str) -> BqResult<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(BqError::syntax(
                format!("Expected keyword '{kw}'"),
                self.current_span(),
            ))
        }
    }

    #[must_use]
    pub(super) fn check(&self, kind: &TokenKind) -> bool {
        self.pending_gt == 0 && &self.peek().kind == kind
    }

    pub(super) fn eat(&mut self, kind: &TokenKind) -> bool {
        if self.check(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    pub(super) fn expect(&mut self, kind: &TokenKind, label: &str) -> BqResult<Token> {
        if self.check(kind) {
            Ok(self.advance())
        } else {
            Err(BqError::syntax(
                format!("Expected {label}"),
                self.current_span(),
            ))
        }
    }

    /// Consumes a single `>` inside angle-bracket type lists, splitting `>>` if encountered.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "Only Gt and ShiftRight can close angle-bracket type lists"
    )]
    pub(super) fn expect_gt_angle(&mut self) -> BqResult<()> {
        if self.pending_gt > 0 {
            self.pending_gt -= 1;
            return Ok(());
        }
        match self.peek().kind {
            TokenKind::Gt => {
                self.advance();
                Ok(())
            }
            TokenKind::ShiftRight => {
                self.advance();
                self.pending_gt += 1;
                Ok(())
            }
            _ => Err(BqError::syntax("Expected '>'", self.current_span())),
        }
    }

    #[must_use]
    pub(super) fn at_gt_angle(&self) -> bool {
        self.pending_gt > 0 || matches!(self.peek().kind, TokenKind::Gt | TokenKind::ShiftRight)
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "Only Ident and QuotedIdent represent identifiers"
    )]
    pub(super) fn parse_ident(&mut self) -> BqResult<Ident> {
        let tok = self.peek().clone();
        match tok.kind {
            TokenKind::Ident(s) => {
                self.advance();
                Ok(Ident::unquoted(s))
            }
            TokenKind::QuotedIdent(s) => {
                self.advance();
                Ok(Ident::quoted(s))
            }
            _ => Err(BqError::syntax("Expected identifier", tok.span)),
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "Only unreserved Ident or QuotedIdent are valid unquoted aliases"
    )]
    pub(super) fn parse_unreserved_ident(&mut self) -> BqResult<Ident> {
        let tok = self.peek().clone();
        match tok.kind {
            TokenKind::Ident(ref s) if !is_reserved_keyword(s) => {
                let val = s.clone();
                self.advance();
                Ok(Ident::unquoted(val))
            }
            TokenKind::Ident(ref s) => Err(BqError::syntax(
                format!(
                    "Syntax error: Unexpected keyword {}",
                    s.to_ascii_uppercase()
                ),
                tok.span,
            )),
            TokenKind::QuotedIdent(ref s) => {
                let val = s.clone();
                self.advance();
                Ok(Ident::quoted(val))
            }
            _ => Err(BqError::syntax("Expected unreserved identifier", tok.span)),
        }
    }

    pub(super) fn parse_object_name(&mut self) -> BqResult<ObjectName> {
        let mut parts = vec![self.parse_ident()?];
        while self.eat(&TokenKind::Dot) {
            parts.push(self.parse_ident()?);
        }
        Ok(ObjectName::new(parts))
    }

    /// Parses a table/dataset/region object name allowing unquoted hyphenated segments like `region-us` or `my-proj`.
    pub(super) fn parse_table_object_name(&mut self) -> BqResult<ObjectName> {
        let first = self.parse_hyphenated_ident()?;
        if !first.quoted && !first.value.contains('-') && is_reserved_keyword(&first.value) {
            return Err(BqError::syntax(
                format!("Unexpected keyword {} in table name", first.value),
                self.current_span(),
            ));
        }
        let mut parts = vec![first];
        while self.eat(&TokenKind::Dot) {
            parts.push(self.parse_hyphenated_ident()?);
        }
        Ok(ObjectName::new(parts))
    }

    fn parse_hyphenated_ident(&mut self) -> BqResult<Ident> {
        let mut ident = self.parse_ident()?;
        if ident.quoted {
            return Ok(ident);
        }
        while self.check(&TokenKind::Minus)
            && matches!(
                self.peek_n(1).kind,
                TokenKind::Ident(_) | TokenKind::Number(_)
            )
        {
            self.advance();
            if let TokenKind::Ident(next) | TokenKind::Number(next) = self.advance().kind {
                ident.value.push('-');
                ident.value.push_str(&next);
            }
        }
        Ok(ident)
    }

    pub(super) fn parse_comma_list<T>(
        &mut self,
        mut item: impl FnMut(&mut Self) -> BqResult<T>,
    ) -> BqResult<Vec<T>> {
        let mut out = vec![item(self)?];
        while self.eat(&TokenKind::Comma) {
            out.push(item(self)?);
        }
        Ok(out)
    }

    pub(super) fn parse_options_clause(&mut self) -> BqResult<Vec<OptionEntry>> {
        if !self.eat_kw("OPTIONS") {
            return Ok(Vec::new());
        }
        self.expect(&TokenKind::LParen, "'('")?;
        if self.eat(&TokenKind::RParen) {
            return Ok(Vec::new());
        }
        let entries = self.parse_comma_list(|p| {
            let name = p.parse_ident()?;
            p.expect(&TokenKind::Eq, "'='")?;
            let value = super::expr::parse_expr(p)?;
            Ok(OptionEntry { name, value })
        })?;
        self.expect(&TokenKind::RParen, "')'")?;
        Ok(entries)
    }
}

static EOF_TOKEN: Token = Token {
    kind: TokenKind::Eof,
    span: SourceSpan::new(0, 1, 1, 0),
};
