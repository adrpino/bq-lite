//! Expressions that a Storage API `row_restriction` may contain.

use crate::ast::{Expr, Ident, InTarget};
use crate::error::{BqError, BqResult};

fn validate_in_target(target: &InTarget) -> BqResult<()> {
    match target {
        InTarget::List(items) => {
            for item in items {
                validate_row_restriction_expr(item)?;
            }
            Ok(())
        }
        InTarget::Unnest(e) => validate_row_restriction_expr(e),
        InTarget::Subquery(_) => Err(BqError::invalid_argument(
            "Subqueries are not allowed in row_restriction",
        )),
    }
}

pub(super) fn validate_opt_expr(expr: Option<&Expr>) -> BqResult<()> {
    expr.map_or(Ok(()), validate_row_restriction_expr)
}

pub(super) fn validate_row_restriction_expr(expr: &Expr) -> BqResult<()> {
    match expr {
        Expr::Subquery(_) | Expr::Exists(_) | Expr::ArraySubquery(_) => Err(
            BqError::invalid_argument("Subqueries are not allowed in row_restriction"),
        ),
        Expr::Literal(_)
        | Expr::Ident(_)
        | Expr::CompoundIdent(_)
        | Expr::Parameter(_)
        | Expr::PositionalParam(_)
        | Expr::SystemVar(_)
        | Expr::Star
        | Expr::QualifiedStar(_) => Ok(()),
        Expr::ExprStar(e)
        | Expr::Unary { expr: e, .. }
        | Expr::Is { expr: e, .. }
        | Expr::FieldAccess { expr: e, .. }
        | Expr::Interval { value: e, .. }
        | Expr::Lambda { body: e, .. }
        | Expr::Grouped(e) => validate_row_restriction_expr(e),
        Expr::Binary { left, right, .. }
        | Expr::Like {
            expr: left,
            pattern: right,
            ..
        }
        | Expr::Subscript {
            expr: left,
            index: right,
            ..
        }
        | Expr::RangeLiteral {
            start: left,
            end: right,
            ..
        } => {
            validate_row_restriction_expr(left)?;
            validate_row_restriction_expr(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            validate_row_restriction_expr(expr)?;
            validate_row_restriction_expr(low)?;
            validate_row_restriction_expr(high)
        }
        Expr::In { expr, target, .. } | Expr::LikeQuantified { expr, target, .. } => {
            validate_row_restriction_expr(expr)?;
            validate_in_target(target)
        }
        Expr::Cast {
            expr,
            format,
            time_zone,
            ..
        } => validate_expr_triple(expr, format.as_deref(), time_zone.as_deref()),
        Expr::Extract {
            expr, time_zone, ..
        } => validate_expr_triple(expr, time_zone.as_deref(), None),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => validate_case_restriction(operand.as_deref(), whens, else_result.as_deref()),
        Expr::Function(fc) => validate_fn_restriction(fc),
        Expr::ArrayLiteral { elements, .. } => {
            elements.iter().try_for_each(validate_row_restriction_expr)
        }
        Expr::StructLiteral { fields, .. } => fields
            .iter()
            .try_for_each(|f| validate_row_restriction_expr(&f.expr)),
        Expr::WithExpr { bindings, body } => validate_with_restriction(bindings, body),
    }
}

fn validate_fn_restriction(fc: &crate::ast::FunctionCall) -> BqResult<()> {
    if fc.over.is_some() {
        return Err(BqError::invalid_argument(
            "Window functions are not allowed in row_restriction",
        ));
    }
    fc.args
        .iter()
        .try_for_each(|a| validate_row_restriction_expr(&a.expr))?;
    fc.order_by
        .iter()
        .try_for_each(|ob| validate_row_restriction_expr(&ob.expr))?;
    if let Some((_, ref having_expr)) = fc.having {
        validate_row_restriction_expr(having_expr)?;
    }
    validate_opt_expr(fc.limit.as_deref())
}

fn validate_expr_triple(a: &Expr, b: Option<&Expr>, c: Option<&Expr>) -> BqResult<()> {
    validate_row_restriction_expr(a)?;
    validate_opt_expr(b)?;
    validate_opt_expr(c)
}

fn validate_with_restriction(bindings: &[(Ident, Expr)], body: &Expr) -> BqResult<()> {
    bindings
        .iter()
        .try_for_each(|(_, e)| validate_row_restriction_expr(e))?;
    validate_row_restriction_expr(body)
}

fn validate_case_restriction(
    operand: Option<&Expr>,
    whens: &[crate::ast::WhenBranch],
    else_result: Option<&Expr>,
) -> BqResult<()> {
    if let Some(op) = operand {
        validate_row_restriction_expr(op)?;
    }
    for w in whens {
        validate_row_restriction_expr(&w.condition)?;
        validate_row_restriction_expr(&w.result)?;
    }
    if let Some(el) = else_result {
        validate_row_restriction_expr(el)?;
    }
    Ok(())
}
