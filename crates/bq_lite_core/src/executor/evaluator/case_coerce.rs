use crate::ast::Expr;
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowRef};
use crate::types::BqValue;

use super::eval_node;

pub(super) fn eval_case_expr(
    operand: Option<&Expr>,
    whens: &[crate::ast::WhenBranch],
    else_result: Option<&Expr>,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let op_val = operand.map(|e| eval_node(e, row, ctx)).transpose()?;
    if let Some(op) = op_val
        .as_ref()
        .filter(|v| super::reject_arrays("CASE", v).is_err())
    {
        return Err(BqError::query(format!(
            "Argument 1 to CASE must support equality; Type {} does not",
            op.infer_type()?
        )));
    }
    if matches!(op_val, Some(BqValue::Interval(_))) {
        return Err(BqError::query(
            "Unsupported type in function CASE_WITH_VALUE",
        ));
    }
    let mut chosen: Option<BqValue> = None;
    for branch in whens {
        let cond = eval_node(&branch.condition, row, ctx)?;
        let matched = match &op_val {
            Some(ov) => !ov.is_null() && !cond.is_null() && super::values_equal(ov, &cond)?,
            None => matches!(cond, BqValue::Bool(true)),
        };
        if matched {
            chosen = Some(eval_node(&branch.result, row, ctx)?);
            break;
        }
    }
    let val = match chosen {
        Some(v) => v,
        None => else_result.map_or(Ok(BqValue::Null), |e| eval_node(e, row, ctx))?,
    };
    if val.is_null() || all_case_branches_match_value_type(&val, whens, else_result, row) {
        return Ok(val);
    }
    let mut result_exprs: Vec<&Expr> =
        Vec::with_capacity(whens.len() + usize::from(else_result.is_some()));
    for w in whens {
        result_exprs.push(&w.result);
    }
    if let Some(e) = else_result {
        result_exprs.push(e);
    }
    coerce_to_expr_supertype_ref(val, &result_exprs, row, ctx)
}

const fn expr_literal_matches_value(val: &BqValue, expr: &Expr) -> bool {
    let Expr::Literal(lit) = expr else {
        return false;
    };
    matches!(
        (val, lit),
        (_, crate::ast::Literal::Null)
            | (BqValue::String(_), crate::ast::Literal::String(_))
            | (BqValue::Int64(_), crate::ast::Literal::Int(_))
            | (
                BqValue::Float64(_),
                crate::ast::Literal::Float(_) | crate::ast::Literal::LongFloat(_)
            )
            | (BqValue::Bool(_), crate::ast::Literal::Bool(_))
            | (BqValue::Bytes(_), crate::ast::Literal::Bytes(_))
    )
}

const fn value_matches_bq_type(val: &BqValue, ty: &crate::types::BqType) -> bool {
    use crate::types::BqType;
    matches!(
        (val, ty),
        (_, BqType::UntypedNull)
            | (BqValue::Int64(_), BqType::Int64)
            | (BqValue::Float64(_), BqType::Float64)
            | (BqValue::String(_), BqType::String)
            | (BqValue::StringCi(_), BqType::StringCi)
            | (BqValue::Bool(_), BqType::Bool)
            | (BqValue::Bytes(_), BqType::Bytes)
            | (BqValue::Date(_), BqType::Date)
            | (BqValue::Time(_), BqType::Time)
            | (BqValue::Datetime(_), BqType::Datetime)
            | (BqValue::Timestamp(_), BqType::Timestamp)
            | (BqValue::Numeric(_), BqType::Numeric)
            | (BqValue::BigNumeric(_), BqType::BigNumeric)
            | (BqValue::Interval(_), BqType::Interval)
            | (BqValue::Json(_), BqType::Json)
            | (BqValue::Geography(_), BqType::Geography)
    )
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only literals, direct column refs, and grouped wrappers are checked without full type inference"
)]
pub(super) fn expr_matches_value_type(val: &BqValue, expr: &Expr, row: RowRef<'_>) -> bool {
    match expr {
        Expr::Literal(_) => expr_literal_matches_value(val, expr),
        Expr::Grouped(inner) => expr_matches_value_type(val, inner, row),
        Expr::Ident(id) => {
            matches!(row.resolve_ident(&id.value), Ok(Some(b)) if value_matches_bq_type(val, b.ty))
        }
        Expr::CompoundIdent(parts) => match parts.as_slice() {
            [q, c] => row
                .resolve_qualified(&q.value, &c.value)
                .is_some_and(|b| value_matches_bq_type(val, b.ty)),
            _ => false,
        },
        _ => false,
    }
}

fn all_case_branches_match_value_type(
    val: &BqValue,
    whens: &[crate::ast::WhenBranch],
    else_result: Option<&Expr>,
    row: RowRef<'_>,
) -> bool {
    whens
        .iter()
        .all(|w| expr_matches_value_type(val, &w.result, row))
        && else_result.is_none_or(|e| expr_matches_value_type(val, e, row))
}

pub(in crate::executor) fn coerce_to_expr_supertype_ref(
    val: BqValue,
    exprs: &[&Expr],
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let non_null_count = exprs
        .iter()
        .filter(|e| !matches!(e, Expr::Literal(crate::ast::Literal::Null)))
        .count();
    if non_null_count <= 1 {
        return Ok(val);
    }
    if !val.is_null() && exprs.iter().all(|e| expr_matches_value_type(&val, e, row)) {
        return Ok(val);
    }
    let owned = row.as_eval_row();
    coerce_to_expr_supertype(val, exprs, owned.as_ref(), ctx)
}

pub(in crate::executor) fn coerce_to_expr_supertype(
    val: BqValue,
    exprs: &[&Expr],
    row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let non_null_count = exprs
        .iter()
        .filter(|e| !matches!(e, Expr::Literal(crate::ast::Literal::Null)))
        .count();
    if non_null_count <= 1 {
        return Ok(val);
    }
    if !val.is_null() && exprs.iter().all(|e| expr_literal_matches_value(&val, e)) {
        return Ok(val);
    }
    let mut tys: Vec<crate::types::BqType> = exprs
        .iter()
        .map(|e| crate::executor::query::infer_expr_type_public(e, row, ctx))
        .collect();
    super::adapt_literal_types(exprs.iter().copied(), &mut tys);
    let super_ty = crate::types::coercion::common_supertype(&tys)?;
    if val.is_null() {
        return Ok(val);
    }
    if matches!(val, BqValue::Float64(_))
        && matches!(
            super_ty,
            crate::types::BqType::Numeric | crate::types::BqType::BigNumeric
        )
    {
        return super::cast_chosen_literal(exprs, val, &super_ty);
    }
    let val_ty = val.infer_type()?;
    if !matches!(super_ty, crate::types::BqType::UntypedNull)
        && val_ty != super_ty
        && crate::types::coercion::can_implicitly_coerce(&val_ty, &super_ty)
    {
        return crate::types::coercion::coerce_value(val, &super_ty);
    }
    Ok(val)
}
