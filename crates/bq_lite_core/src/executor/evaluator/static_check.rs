//! Errors in expressions that the query does not need to run, such as `FALSE AND [1] = [1]`.

use crate::ast::{
    DataTypeAst, Expr, FunctionCall, InTarget, Literal, OrderByExpr, Select, SelectItem,
};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext};
use crate::executor::query::{any_child_expr, infer_expr_type_public};
use crate::types::BqType;

use super::error_site::{error_at, mark_error};
use super::ops::comparison_name;

/// Checks every expression of the query. `row` gives the types of the columns.
pub(in crate::executor) fn check_select(
    select: &Select,
    order_by: &[OrderByExpr],
    row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<()> {
    if !ctx.outer_rows.is_empty() {
        return Ok(());
    }
    let projected = select.projection.iter().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr.as_ref()),
        SelectItem::Wildcard { .. } => None,
    });
    let clauses = [&select.where_clause, &select.having, &select.qualify];
    projected
        .chain(clauses.into_iter().flatten())
        .chain(order_by.iter().map(|item| &item.expr))
        .try_for_each(|expr| check_expr(expr, row, ctx))
}

/// Checks the query again when the types of its columns are known.
pub(in crate::executor) fn check_columns(
    select: &Select,
    order_by: &[OrderByExpr],
    row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<()> {
    if select.from.is_empty() {
        return Ok(());
    }
    check_select(select, order_by, row, ctx)
}

fn check_expr(expr: &Expr, row: &EvalRow, ctx: &ExecContext<'_>) -> BqResult<()> {
    let mut failed = None;
    any_child_expr(expr, &mut |child| {
        failed = check_expr(child, row, ctx).err();
        failed.is_some()
    });
    if let Some(error) = failed {
        return Err(error);
    }
    check_node(expr, row, ctx).map_err(|mut error| {
        mark_error(expr, &mut error);
        error
    })
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only comparisons and casts have types to check"
)]
fn check_node(expr: &Expr, row: &EvalRow, ctx: &ExecContext<'_>) -> BqResult<()> {
    let infer = |e: &Expr| infer_expr_type_public(e, row, ctx);
    match expr {
        Expr::Binary { left, op, right } => {
            comparison_name(*op).map_or(Ok(()), |name| check_operands(name, left, right, &infer))
        }
        Expr::Between { expr, low, .. } => check_operands("BETWEEN", expr, low, &infer),
        Expr::In {
            expr,
            target: InTarget::List(list),
            ..
        } => list
            .first()
            .map_or(Ok(()), |item| check_operands("IN", expr, item, &infer)),
        Expr::ArrayLiteral {
            elem_type,
            elements,
        } => {
            if let Some(ty) = elem_type {
                DataTypeAst::Array(Box::new(ty.clone())).to_bq_type()?;
            }
            let nested = elements.iter().find_map(|element| match infer(element) {
                ty @ BqType::Array(_) if is_known(&ty) => Some((element, ty)),
                _ => None,
            });
            nested.map_or(Ok(()), |(element, ty)| Err(nested_array(element, &ty)))
        }
        Expr::Function(call) => check_extreme(call, &infer),
        Expr::Cast { expr, ty, .. }
            if !matches!(ty, DataTypeAst::Json)
                && !is_scalar_literal(expr)
                && infer(expr) == BqType::Json =>
        {
            Err(invalid_json_cast(ty)?)
        }
        _ => Ok(()),
    }
}

fn check_extreme(call: &FunctionCall, infer: &impl Fn(&Expr) -> BqType) -> BqResult<()> {
    let ([name], [first, second, ..]) = (call.name.parts.as_slice(), call.args.as_slice()) else {
        return Ok(());
    };
    let extreme = ["GREATEST", "LEAST"]
        .into_iter()
        .find(|extreme| name.value.eq_ignore_ascii_case(extreme));
    extreme.map_or(Ok(()), |name| {
        check_operands(name, &first.expr, &second.expr, infer)
    })
}

fn check_operands(
    name: &str,
    left: &Expr,
    right: &Expr,
    infer: &impl Fn(&Expr) -> BqType,
) -> BqResult<()> {
    let is_null = |e: &Expr| matches!(e, Expr::Literal(Literal::Null));
    if is_scalar_literal(left) || is_scalar_literal(right) {
        return Ok(());
    }
    let (left_ty, right_ty) = (infer(left), infer(right));
    let left_fails = !is_comparable(&left_ty);
    let right_fails = !is_comparable(&right_ty);
    let ty = match (left_fails, right_fails) {
        (true, true) if is_known(&left_ty) => left_ty,
        (true, true) => right_ty,
        (true, false) if is_null(right) => left_ty,
        (false, true) if is_null(left) => right_ty,
        _ => return Ok(()),
    };
    if !is_known(&ty) {
        return Ok(());
    }
    Err(BqError::query(format!(
        "{name} is not defined for arguments of type {ty}"
    )))
}

const fn is_scalar_literal(expr: &Expr) -> bool {
    if let Expr::Literal(literal) = expr {
        return !matches!(literal, Literal::Null | Literal::Json(_));
    }
    false
}

fn is_comparable(ty: &BqType) -> bool {
    if let BqType::Struct(fields) = ty {
        return fields.iter().all(|field| is_comparable(&field.ty));
    }
    !matches!(ty, BqType::Array(_) | BqType::Json)
}

fn is_known(ty: &BqType) -> bool {
    if let BqType::Struct(fields) = ty {
        return fields.iter().all(|field| is_known(&field.ty));
    }
    if let BqType::Array(elem) = ty {
        return is_known(elem);
    }
    *ty != BqType::UntypedNull
}

pub(super) fn invalid_json_cast(target: &DataTypeAst) -> BqResult<Box<BqError>> {
    Ok(BqError::query(format!(
        "Invalid cast from JSON to {}",
        target.to_bq_type()?
    )))
}

#[expect(
    clippy::unnecessary_box_returns,
    reason = "BqResult uses Box<BqError> directly"
)]
pub(super) fn nested_array(element: &Expr, ty: &BqType) -> Box<BqError> {
    let message = format!(
        "Cannot construct array with element type {ty} because nested arrays are not supported"
    );
    error_at(element, BqError::query(message))
}
