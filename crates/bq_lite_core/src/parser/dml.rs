use crate::ast::{
    ArrayAccessKind, DeleteStmt, DmlReturning, Expr, Ident, InsertMode, InsertSource, InsertStmt,
    MergeAction, MergeClause, MergeConditionKind, MergeStmt, TruncateStmt, UpdateAssignment,
    UpdatePathStep, UpdateStmt,
};
use crate::error::{BqError, BqResult};

use super::cursor::Parser;
use super::expr::parse_expr;
use super::query::{parse_optional_alias, parse_query, parse_select_item};
use super::query_from::{parse_from_list, parse_table_factor};
use super::token::TokenKind;

pub(super) fn parse_insert(p: &mut Parser) -> BqResult<InsertStmt> {
    p.expect_kw("INSERT")?;
    let had_or = p.eat_kw("OR");
    let mode = if p.eat_kw("IGNORE") {
        InsertMode::Ignore
    } else if p.eat_kw("REPLACE") {
        InsertMode::Replace
    } else if p.eat_kw("UPDATE") {
        InsertMode::Update
    } else if had_or {
        return Err(BqError::syntax(
            "Expected IGNORE, REPLACE, or UPDATE after INSERT OR",
            p.current_span(),
        ));
    } else {
        InsertMode::Default
    };
    p.eat_kw("INTO");
    let table = p.parse_object_name()?;
    let columns = if p.eat(&TokenKind::LParen) {
        let cols = p.parse_comma_list(Parser::parse_ident)?;
        p.expect(&TokenKind::RParen, "')'")?;
        cols
    } else {
        Vec::new()
    };
    let source = if p.eat_kw("VALUES") {
        let rows = p.parse_comma_list(|p| {
            p.expect(&TokenKind::LParen, "'('")?;
            let vals = p.parse_comma_list(parse_dml_value_expr)?;
            p.expect(&TokenKind::RParen, "')'")?;
            Ok(vals)
        })?;
        InsertSource::Values(rows)
    } else {
        InsertSource::Query(Box::new(parse_query(p)?))
    };
    let (assert_rows_modified, returning) = parse_dml_tail_clauses(p)?;
    Ok(InsertStmt {
        mode,
        table,
        columns,
        source,
        assert_rows_modified,
        returning,
    })
}

/// `UPDATE` and `DELETE` need a condition, also when they join other tables.
fn parse_required_where(
    p: &mut Parser,
    statement: &str,
    start: crate::error::SourceSpan,
) -> BqResult<Option<Expr>> {
    if !p.eat_kw("WHERE") {
        return Err(
            BqError::query(format!("{statement} must have a WHERE clause")).with_span(start),
        );
    }
    parse_expr(p).map(Some)
}

pub(super) fn parse_update(p: &mut Parser) -> BqResult<UpdateStmt> {
    let start = p.current_span();
    p.expect_kw("UPDATE")?;
    let table = p.parse_object_name()?;
    let alias = parse_update_alias(p)?;
    p.expect_kw("SET")?;
    let assignments = p.parse_comma_list(parse_assignment)?;
    let from = if p.eat_kw("FROM") {
        parse_from_list(p)?
    } else {
        Vec::new()
    };
    let where_clause = parse_required_where(p, "UPDATE", start)?;
    let (assert_rows_modified, returning) = parse_dml_tail_clauses(p)?;
    Ok(UpdateStmt {
        table,
        alias,
        assignments,
        from,
        where_clause,
        assert_rows_modified,
        returning,
    })
}

fn parse_update_alias(p: &mut Parser) -> BqResult<Option<Ident>> {
    if p.is_kw("SET") {
        return Ok(None);
    }
    parse_optional_alias(p)
}

fn parse_assignment(p: &mut Parser) -> BqResult<UpdateAssignment> {
    let mut path = vec![UpdatePathStep::Field(p.parse_ident()?)];
    loop {
        if p.eat(&TokenKind::Dot) {
            path.push(UpdatePathStep::Field(p.parse_ident()?));
        } else if p.eat(&TokenKind::LBracket) {
            let kind = if p.eat_kw("OFFSET") {
                ArrayAccessKind::Offset
            } else if p.eat_kw("SAFE_OFFSET") {
                ArrayAccessKind::SafeOffset
            } else if p.eat_kw("ORDINAL") {
                ArrayAccessKind::Ordinal
            } else if p.eat_kw("SAFE_ORDINAL") {
                ArrayAccessKind::SafeOrdinal
            } else {
                ArrayAccessKind::Raw
            };
            let index = if kind == ArrayAccessKind::Raw {
                parse_expr(p)?
            } else {
                p.expect(&TokenKind::LParen, "'('")?;
                let idx = parse_expr(p)?;
                p.expect(&TokenKind::RParen, "')'")?;
                idx
            };
            p.expect(&TokenKind::RBracket, "']'")?;
            path.push(UpdatePathStep::Index { kind, index });
        } else {
            break;
        }
    }
    p.expect(&TokenKind::Eq, "'='")?;
    let value = parse_dml_value_expr(p)?;
    Ok(UpdateAssignment { path, value })
}

fn parse_dml_value_expr(p: &mut Parser) -> BqResult<Expr> {
    if p.eat_kw("DEFAULT") {
        return Ok(Expr::SystemVar("__bq_default__".to_owned()));
    }
    parse_expr(p)
}

pub(super) fn parse_delete(p: &mut Parser) -> BqResult<DeleteStmt> {
    let start = p.current_span();
    p.expect_kw("DELETE")?;
    p.eat_kw("FROM");
    let table = p.parse_object_name()?;
    let alias = if p.is_kw("USING")
        || p.is_kw("WHERE")
        || p.is_kw("THEN")
        || p.is_kw("ASSERT_ROWS_MODIFIED")
        || p.at_eof()
        || p.check(&TokenKind::Semicolon)
    {
        None
    } else {
        parse_optional_alias(p)?
    };
    let using = if p.eat_kw("USING") {
        parse_from_list(p)?
    } else {
        Vec::new()
    };
    let where_clause = parse_required_where(p, "DELETE", start)?;
    let (assert_rows_modified, returning) = parse_dml_tail_clauses(p)?;
    Ok(DeleteStmt {
        table,
        alias,
        using,
        where_clause,
        assert_rows_modified,
        returning,
    })
}

pub(super) fn parse_merge(p: &mut Parser) -> BqResult<MergeStmt> {
    p.expect_kw("MERGE")?;
    p.eat_kw("INTO");
    let target = p.parse_object_name()?;
    let target_alias = if p.is_kw("USING") {
        None
    } else {
        parse_optional_alias(p)?
    };
    p.expect_kw("USING")?;
    let source = parse_table_factor(p)?;
    p.expect_kw("ON")?;
    let on = parse_expr(p)?;
    let mut clauses = Vec::new();
    while p.eat_kw("WHEN") {
        clauses.push(parse_merge_clause(p)?);
    }
    if clauses.is_empty() {
        return Err(BqError::syntax(
            "MERGE statement requires at least one WHEN clause",
            p.current_span(),
        ));
    }
    Ok(MergeStmt {
        target,
        target_alias,
        source,
        on,
        clauses,
    })
}

fn parse_merge_clause(p: &mut Parser) -> BqResult<MergeClause> {
    let kind = if p.eat_kw("MATCHED") {
        MergeConditionKind::Matched
    } else {
        p.expect_kw("NOT")?;
        p.expect_kw("MATCHED")?;
        if p.eat_kw("BY") {
            if p.eat_kw("SOURCE") {
                MergeConditionKind::NotMatchedBySource
            } else {
                p.expect_kw("TARGET")?;
                MergeConditionKind::NotMatchedByTarget
            }
        } else {
            MergeConditionKind::NotMatchedByTarget
        }
    };
    let predicate = if p.eat_kw("AND") {
        Some(parse_expr(p)?)
    } else {
        None
    };
    p.expect_kw("THEN")?;
    let action = if p.eat_kw("UPDATE") {
        p.expect_kw("SET")?;
        MergeAction::Update(p.parse_comma_list(parse_assignment)?)
    } else if p.eat_kw("DELETE") {
        MergeAction::Delete
    } else if p.eat_kw("INSERT") {
        parse_merge_insert_action(p)?
    } else {
        return Err(BqError::syntax(
            "Expected UPDATE, DELETE, or INSERT in MERGE THEN clause",
            p.current_span(),
        ));
    };
    Ok(MergeClause {
        kind,
        predicate,
        action,
    })
}

fn parse_merge_insert_action(p: &mut Parser) -> BqResult<MergeAction> {
    let columns = if p.eat(&TokenKind::LParen) {
        let cols = p.parse_comma_list(Parser::parse_ident)?;
        p.expect(&TokenKind::RParen, "')'")?;
        cols
    } else {
        Vec::new()
    };
    let values = if p.eat_kw("ROW") {
        None
    } else {
        p.expect_kw("VALUES")?;
        p.expect(&TokenKind::LParen, "'('")?;
        let vals = p.parse_comma_list(parse_expr)?;
        p.expect(&TokenKind::RParen, "')'")?;
        Some(vals)
    };
    Ok(MergeAction::Insert { columns, values })
}

pub(super) fn parse_truncate(p: &mut Parser) -> BqResult<TruncateStmt> {
    p.expect_kw("TRUNCATE")?;
    p.expect_kw("TABLE")?;
    Ok(TruncateStmt {
        table: p.parse_object_name()?,
    })
}

fn parse_dml_tail_clauses(p: &mut Parser) -> BqResult<(Option<Expr>, Option<DmlReturning>)> {
    let mut assert_rows_modified = None;
    let mut returning = None;
    loop {
        if assert_rows_modified.is_none() && p.eat_kw("ASSERT_ROWS_MODIFIED") {
            assert_rows_modified = Some(parse_expr(p)?);
        } else if returning.is_none() && p.is_kw("THEN") {
            returning = parse_optional_then_return(p)?;
        } else {
            break;
        }
    }
    Ok((assert_rows_modified, returning))
}

fn parse_optional_then_return(p: &mut Parser) -> BqResult<Option<DmlReturning>> {
    if !p.eat_kw("THEN") {
        return Ok(None);
    }
    p.expect_kw("RETURN")?;
    let with_action = if p.eat_kw("WITH") {
        p.expect_kw("ACTION")?;
        let alias = if p.eat_kw("AS") {
            Some(p.parse_unreserved_ident()?)
        } else {
            None
        };
        Some(alias)
    } else {
        None
    };
    let items = p.parse_comma_list(parse_select_item)?;
    Ok(Some(DmlReturning { with_action, items }))
}
