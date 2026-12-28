//! Decimal literals take the `NUMERIC` or `BIGNUMERIC` type of the values they are used with.

use crate::ast::{Expr, Literal, UnaryOp};
use crate::error::{BqError, BqResult};
use crate::types::coercion::{cast_value, common_supertype};
use crate::types::{BqType, BqValue};

/// A decimal literal, also with a sign or inside parentheses.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only signs and parentheses keep an expression a literal"
)]
pub(in crate::executor) fn is_float_literal_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(Literal::Float(_) | Literal::LongFloat(_)) => true,
        Expr::Grouped(inner) => is_float_literal_expr(inner),
        Expr::Unary {
            op: UnaryOp::Minus | UnaryOp::Plus,
            expr: inner,
        } => matches!(
            inner.as_ref(),
            Expr::Literal(Literal::Float(_) | Literal::LongFloat(_))
        ),
        _ => false,
    }
}

/// The digits as written, when `FLOAT64` does not keep all of them.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only signs and parentheses keep an expression a literal"
)]
pub(in crate::executor) fn long_float_text(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Literal(Literal::LongFloat(text)) => Some(text.clone()),
        Expr::Grouped(inner)
        | Expr::Unary {
            op: UnaryOp::Plus,
            expr: inner,
        } => long_float_text(inner),
        Expr::Unary {
            op: UnaryOp::Minus,
            expr: inner,
        } => long_float_text(inner).map(|text| format!("-{text}")),
        _ => None,
    }
}

const fn is_decimal(ty: &BqType) -> bool {
    matches!(ty, BqType::Numeric | BqType::BigNumeric)
}

/// Gives decimal literals the exact numeric type of the other expressions.
pub(in crate::executor) fn adapt_literal_types<'a>(
    exprs: impl Iterator<Item = &'a Expr> + Clone,
    types: &mut [BqType],
) {
    if !types.iter().any(is_decimal) {
        return;
    }
    let others: Vec<BqType> = exprs
        .clone()
        .zip(types.iter())
        .filter(|(expr, _)| !is_float_literal_expr(expr))
        .map(|(_, ty)| ty.clone())
        .collect();
    let Ok(target) = common_supertype(&others) else {
        return;
    };
    if !is_decimal(&target) {
        return;
    }
    for (expr, ty) in exprs.zip(types.iter_mut()) {
        if is_float_literal_expr(expr) {
            *ty = target.clone();
        }
    }
}

/// Converts the value of a decimal literal.
pub(in crate::executor) fn cast_float_literal(
    expr: &Expr,
    val: BqValue,
    target: &BqType,
) -> BqResult<BqValue> {
    cast_float_text(long_float_text(expr), val, target)
}

/// Converts the value of the decimal literal among `exprs` that gave it.
pub(in crate::executor) fn cast_chosen_literal(
    exprs: &[&Expr],
    val: BqValue,
    target: &BqType,
) -> BqResult<BqValue> {
    let is_chosen = |text: &String| {
        let parsed = text.parse::<f64>().map(f64::to_bits);
        matches!((&val, parsed), (BqValue::Float64(v), Ok(bits)) if v.to_bits() == bits)
    };
    let text = exprs
        .iter()
        .filter_map(|expr| long_float_text(expr))
        .find(is_chosen);
    cast_float_text(text, val, target)
}

/// [`cast_float_literal`] with the digits from [`long_float_text`].
pub(in crate::executor) fn cast_float_text(
    text: Option<String>,
    val: BqValue,
    target: &BqType,
) -> BqResult<BqValue> {
    if let Some(text) = text.filter(|_| is_decimal(target) && !val.is_null()) {
        let value = BqValue::String(text.clone());
        return cast_value(value, target)
            .map_err(|_| BqError::query(format!("Invalid {target} value: {text}")));
    }
    let BqValue::Float64(raw) = val else {
        return Ok(val);
    };
    cast_value(val, target).map_err(|_| BqError::query(format!("Invalid {target} value: {raw:e}")))
}

/// Applies [`adapt_literal_types`] to values that are already evaluated.
pub(in crate::executor) fn adapt_literal_values<'a>(
    exprs: impl Iterator<Item = &'a Expr> + Clone,
    values: &mut [BqValue],
) -> BqResult<()> {
    if !values
        .iter()
        .any(|v| matches!(v, BqValue::Numeric(_) | BqValue::BigNumeric(_)))
        || !exprs.clone().any(is_float_literal_expr)
    {
        return Ok(());
    }
    let mut types = values
        .iter()
        .map(BqValue::infer_type)
        .collect::<BqResult<Vec<_>>>()?;
    adapt_literal_types(exprs.clone(), &mut types);
    for ((val, ty), expr) in values.iter_mut().zip(&types).zip(exprs) {
        if is_decimal(ty) && matches!(val, BqValue::Float64(_)) {
            *val = cast_float_literal(expr, std::mem::replace(val, BqValue::Null), ty)?;
        }
    }
    Ok(())
}

/// [`adapt_literal_values`] for the two operands of a binary operator.
pub(in crate::executor) fn adapt_literal_operands(
    left: &Expr,
    right: &Expr,
    l: BqValue,
    r: BqValue,
) -> BqResult<(BqValue, BqValue)> {
    let target = |other: &BqValue| {
        if matches!(other, BqValue::Numeric(_)) {
            Some(BqType::Numeric)
        } else {
            matches!(other, BqValue::BigNumeric(_)).then_some(BqType::BigNumeric)
        }
    };
    if matches!(l, BqValue::Float64(_)) {
        if let Some(ty) = target(&r).filter(|_| is_float_literal_expr(left)) {
            return Ok((cast_float_literal(left, l, &ty)?, r));
        }
    } else if matches!(r, BqValue::Float64(_)) {
        if let Some(ty) = target(&l).filter(|_| is_float_literal_expr(right)) {
            let r = cast_float_literal(right, r, &ty)?;
            return Ok((l, r));
        }
    }
    Ok((l, r))
}
