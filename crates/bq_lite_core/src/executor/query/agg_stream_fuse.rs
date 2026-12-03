use crate::ast::{ArrayAccessKind, BinaryOp, Expr, UnaryOp};
use crate::error::BqResult;
use crate::executor::context::{EvalRow, ExecContext};
use crate::types::BqType;

use super::agg_array::ArrayAggOutput;
use super::agg_stream_plan::{classify_stream_array_agg, PlanCtx, StreamAggKind, StreamExpr};
use super::type_infer::infer_expr_type;

fn unwrap_grouped(mut e: &Expr) -> &Expr {
    while let Expr::Grouped(inner) = e {
        e = inner;
    }
    e
}

pub(super) fn try_plan_array_agg_field_extract<'a>(
    inner: &'a Expr,
    field_name: &str,
    pctx: &PlanCtx<'a, '_, '_>,
    aggs: &mut Vec<StreamAggKind<'a>>,
) -> BqResult<Option<StreamExpr<'a>>> {
    let Expr::Subscript {
        expr: arr_expr,
        kind,
        index,
    } = unwrap_grouped(inner)
    else {
        return Ok(None);
    };
    if !matches!(
        kind,
        ArrayAccessKind::SafeOffset | ArrayAccessKind::Offset | ArrayAccessKind::Raw
    ) || !matches!(
        unwrap_grouped(index),
        Expr::Literal(crate::ast::Literal::Int(0))
    ) {
        return Ok(None);
    }
    let Expr::Function(fc) = unwrap_grouped(arr_expr) else {
        return Ok(None);
    };
    let [single] = fc.name.parts.as_slice() else {
        return Ok(None);
    };
    if !single.value.eq_ignore_ascii_case("ARRAY_AGG")
        || fc.over.is_some()
        || fc.safe_prefix
        || fc.having.is_some()
        || fc.distinct
        || fc.order_by.len() != 1
    {
        return Ok(None);
    }
    let Some(StreamAggKind::ArrayAgg(mut spec)) =
        classify_stream_array_agg(fc, pctx.schema, pctx.schema_row, pctx.exec)?
    else {
        return Ok(None);
    };
    if spec.limit != Some(1) {
        return Ok(None);
    }
    let Some((cond_guard, fields)) = extract_if_struct_fields(spec.arg_expr) else {
        return Ok(None);
    };
    let Some(target_field) = fields.iter().find(|f| {
        f.name.as_ref().map_or_else(
            || {
                crate::executor::evaluator::infer_expr_col_name(&f.expr)
                    .is_some_and(|n| n.eq_ignore_ascii_case(field_name))
            },
            |n| n.value.eq_ignore_ascii_case(field_name),
        )
    }) else {
        return Ok(None);
    };
    if !fields
        .iter()
        .all(|f| expr_is_infallible(&f.expr, pctx.schema_row, pctx.exec))
    {
        return Ok(None);
    }
    spec.arg_expr = &target_field.expr;
    spec.cond_guard = cond_guard;
    spec.output = ArrayAggOutput::ScalarDeferred;
    let idx = aggs.len();
    aggs.push(StreamAggKind::ArrayAgg(spec));
    Ok(Some(StreamExpr::AggResult(idx)))
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only StructLiteral and IF(..., StructLiteral, NULL) support field extraction"
)]
fn extract_if_struct_fields(
    expr: &Expr,
) -> Option<(Option<&Expr>, &[crate::ast::StructFieldExpr])> {
    match unwrap_grouped(expr) {
        Expr::StructLiteral {
            explicit_type: None,
            fields,
        } => Some((None, fields)),
        Expr::Function(fc)
            if fc.over.is_none()
                && !fc.safe_prefix
                && fc.name.parts.len() == 1
                && fc
                    .name
                    .parts
                    .first()
                    .is_some_and(|p| p.value.eq_ignore_ascii_case("IF"))
                && fc.args.len() == 3 =>
        {
            let [cond, then_a, else_a] = fc.args.as_slice() else {
                return None;
            };
            if !matches!(
                unwrap_grouped(&else_a.expr),
                Expr::Literal(crate::ast::Literal::Null)
            ) {
                return None;
            }
            if let Expr::StructLiteral {
                explicit_type: None,
                fields,
            } = unwrap_grouped(&then_a.expr)
            {
                Some((Some(&cond.expr), fields))
            } else {
                None
            }
        }
        _ => None,
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only simple scalar/column/comparison expressions are treated as infallible"
)]
fn expr_is_infallible(expr: &Expr, schema_row: &EvalRow, ctx: &ExecContext<'_>) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Ident(_) => true,
        Expr::Grouped(inner) | Expr::Is { expr: inner, .. } => {
            expr_is_infallible(inner, schema_row, ctx)
        }
        Expr::Unary {
            op: UnaryOp::Not,
            expr: inner,
        } => {
            expr_is_infallible(inner, schema_row, ctx)
                && matches!(infer_expr_type(inner, schema_row, ctx), BqType::Bool)
        }
        Expr::Unary {
            op: UnaryOp::Plus,
            expr: inner,
        } => {
            expr_is_infallible(inner, schema_row, ctx)
                && matches!(
                    infer_expr_type(inner, schema_row, ctx),
                    BqType::Int64 | BqType::Float64
                )
        }
        Expr::Binary { left, op, right } => {
            if !expr_is_infallible(left, schema_row, ctx)
                || !expr_is_infallible(right, schema_row, ctx)
            {
                return false;
            }
            match op {
                BinaryOp::And | BinaryOp::Or => {
                    matches!(infer_expr_type(left, schema_row, ctx), BqType::Bool)
                        && matches!(infer_expr_type(right, schema_row, ctx), BqType::Bool)
                }
                BinaryOp::Eq
                | BinaryOp::Neq
                | BinaryOp::Lt
                | BinaryOp::Lte
                | BinaryOp::Gt
                | BinaryOp::Gte => {
                    let lt = infer_expr_type(left, schema_row, ctx);
                    let rt = infer_expr_type(right, schema_row, ctx);
                    are_infallibly_comparable(&lt, &rt)
                }
                _ => false,
            }
        }
        _ => false,
    }
}

fn are_infallibly_comparable(lt: &BqType, rt: &BqType) -> bool {
    if lt == rt {
        return is_infallible_cmp_ty(lt);
    }
    matches!(
        (lt, rt),
        (BqType::Int64, BqType::Float64) | (BqType::Float64, BqType::Int64)
    )
}

const fn is_infallible_cmp_ty(ty: &BqType) -> bool {
    matches!(
        ty,
        BqType::Bool
            | BqType::Int64
            | BqType::Float64
            | BqType::String
            | BqType::Date
            | BqType::Datetime
            | BqType::Time
            | BqType::Timestamp
    )
}
