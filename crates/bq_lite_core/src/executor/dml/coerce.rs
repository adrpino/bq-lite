use crate::ast::{Expr, Literal};
use crate::error::{BqError, BqResult};
use crate::executor::evaluator::{cast_float_literal, is_float_literal_expr};
use crate::types::coercion::{can_implicitly_coerce, cast_value, coerce_value};
use crate::types::{BqStructFieldValue, BqType, BqValue};

/// Context describing the DML write site so coercion errors match `BigQuery` messages.
#[derive(Debug, Clone, Copy)]
pub(super) enum DmlCoerceCtx<'a> {
    InsertValue { col_name: &'a str },
    InsertSelect { col_pos: usize, col_name: &'a str },
    UpdateAssign { col_name: &'a str },
}

const fn is_temporal_type(ty: &BqType) -> bool {
    matches!(
        ty,
        BqType::Date | BqType::Datetime | BqType::Timestamp | BqType::Time
    )
}

fn unwrap_grouped(mut expr: &Expr) -> &Expr {
    while let Expr::Grouped(inner) = expr {
        expr = inner.as_ref();
    }
    expr
}

fn is_coercible_string_expr(expr: &Expr) -> bool {
    matches!(
        unwrap_grouped(expr),
        Expr::Literal(Literal::String(_)) | Expr::Parameter(_) | Expr::PositionalParam(_)
    )
}

fn format_mismatch_error(source: &BqType, target: &BqType, ctx: DmlCoerceCtx<'_>) -> BqError {
    let msg = match ctx {
        DmlCoerceCtx::InsertValue { col_name } => {
            format!(
                "Value has type {source} which cannot be inserted into column {col_name}, which has type {target}"
            )
        }
        DmlCoerceCtx::InsertSelect { col_pos, col_name } => {
            format!(
                "Query column {col_pos} has type {source} which cannot be inserted into column {col_name}, which has type {target}"
            )
        }
        DmlCoerceCtx::UpdateAssign { col_name } => {
            format!(
                "Value of type {source} cannot be assigned to {col_name}, which has type {target}"
            )
        }
    };
    *BqError::query(msg)
}

/// Coerces a DML value to `target`, allowing `BigQuery`'s AST-based string-literal / `STRING`-param
/// coercion into `DATE`, `DATETIME`, `TIMESTAMP`, and `TIME` (including inside `STRUCT(...)`).
pub(super) fn coerce_dml_value(
    val: BqValue,
    target: &BqType,
    expr: Option<&Expr>,
    ctx: DmlCoerceCtx<'_>,
) -> BqResult<BqValue> {
    if val.is_null() || matches!(target, BqType::UntypedNull) {
        return Ok(BqValue::Null);
    }
    if is_temporal_type(target) {
        if let BqValue::String(ref raw) = val {
            if expr.is_some_and(is_coercible_string_expr) {
                return cast_value(val.clone(), target).map_err(|_| {
                    BqError::query(format!("Could not cast literal \"{raw}\" to type {target}"))
                });
            }
            return Err(Box::new(format_mismatch_error(
                &BqType::String,
                target,
                ctx,
            )));
        }
    }
    let is_decimal = matches!(target, BqType::Numeric | BqType::BigNumeric);
    if let Some(literal) = expr.filter(|e| is_decimal && is_float_literal_expr(e)) {
        return cast_float_literal(literal, val, target);
    }
    if let (BqValue::Struct(val_fields), BqType::Struct(target_fields)) = (&val, target) {
        if let Some(Expr::StructLiteral {
            fields: expr_fields,
            ..
        }) = expr.map(unwrap_grouped)
        {
            if val_fields.len() == target_fields.len() && expr_fields.len() == target_fields.len() {
                let mut out_fields = Vec::with_capacity(target_fields.len());
                for ((vf, tf), ef) in val_fields.iter().zip(target_fields).zip(expr_fields) {
                    let coerced = coerce_dml_value(vf.value.clone(), &tf.ty, Some(&ef.expr), ctx)?;
                    out_fields.push(BqStructFieldValue {
                        name: tf.name.clone().or_else(|| vf.name.clone()),
                        value: coerced,
                    });
                }
                return Ok(BqValue::Struct(out_fields));
            }
        }
    }
    let source = val.infer_type()?;
    if &source == target {
        return Ok(val);
    }
    if !can_implicitly_coerce(&source, target) {
        return Err(Box::new(format_mismatch_error(&source, target, ctx)));
    }
    coerce_value(val, target)
}
