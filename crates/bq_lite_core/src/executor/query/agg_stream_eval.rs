use std::cmp::Ordering;

use crate::ast::{BinaryOp, Expr, FunctionCall};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowRef};
use crate::executor::evaluator::{
    access_struct_field, coerce_to_expr_supertype, combine_logical, compare_values, eval_binary,
    eval_expr, eval_expr_ref, eval_is_test, eval_subscript_values, eval_unary, to_opt_bool,
    values_equal,
};
use crate::executor::scalar::eval_scalar_builtin;
use crate::types::coercion::cast_value;
use crate::types::{BqStructFieldValue, BqValue};

use super::agg_array::ArrayAggAcc;
use super::agg_stream_plan::{StreamAggKind, StreamExpr};

pub(super) enum StreamAggState {
    Count(i64),
    SumInt {
        sum: i64,
        any: bool,
    },
    SumFloat {
        sum: f64,
        any: bool,
    },
    AvgFloat {
        sum: f64,
        count: u64,
    },
    MinMax {
        best: Option<BqValue>,
        has_nan: bool,
        is_min: bool,
    },
    AnyValue(Option<BqValue>),
    Logical {
        val: Option<bool>,
        is_and: bool,
    },
    Bitwise {
        val: Option<i64>,
        op: u8,
    },
    ArrayAgg(ArrayAggAcc),
}

impl StreamAggState {
    pub(super) fn new(kind: &StreamAggKind<'_>) -> Self {
        match kind {
            StreamAggKind::CountStar | StreamAggKind::Count(_) | StreamAggKind::CountIf(_) => {
                Self::Count(0)
            }
            StreamAggKind::SumInt(_) => Self::SumInt { sum: 0, any: false },
            StreamAggKind::SumFloat(_) => Self::SumFloat {
                sum: 0.0,
                any: false,
            },
            StreamAggKind::AvgFloat(_) => Self::AvgFloat { sum: 0.0, count: 0 },
            StreamAggKind::Min(_) => Self::MinMax {
                best: None,
                has_nan: false,
                is_min: true,
            },
            StreamAggKind::Max(_) => Self::MinMax {
                best: None,
                has_nan: false,
                is_min: false,
            },
            StreamAggKind::AnyValue(_) => Self::AnyValue(None),
            StreamAggKind::LogicalAnd(_) => Self::Logical {
                val: None,
                is_and: true,
            },
            StreamAggKind::LogicalOr(_) => Self::Logical {
                val: None,
                is_and: false,
            },
            StreamAggKind::BitAnd(_) => Self::Bitwise { val: None, op: 0 },
            StreamAggKind::BitOr(_) => Self::Bitwise { val: None, op: 1 },
            StreamAggKind::BitXor(_) => Self::Bitwise { val: None, op: 2 },
            StreamAggKind::ArrayAgg(spec) => Self::ArrayAgg(ArrayAggAcc::new(spec)),
        }
    }

    pub(super) fn update_row(
        &mut self,
        kind: &StreamAggKind<'_>,
        row: RowRef<'_>,
        ctx: &ExecContext<'_>,
    ) -> BqResult<()> {
        match (self, kind) {
            (Self::ArrayAgg(acc), StreamAggKind::ArrayAgg(spec)) => acc.push_row(spec, row, ctx),
            (Self::Count(c), StreamAggKind::CountStar) => {
                *c += 1;
                Ok(())
            }
            (Self::Count(c), StreamAggKind::Count(e)) => {
                if !eval_expr_ref(e, row, ctx)?.is_null() {
                    *c += 1;
                }
                Ok(())
            }
            (Self::Count(c), StreamAggKind::CountIf(e)) => {
                if matches!(eval_expr_ref(e, row, ctx)?, BqValue::Bool(true)) {
                    *c += 1;
                }
                Ok(())
            }
            (Self::SumInt { sum, any }, StreamAggKind::SumInt(e)) => {
                if let BqValue::Int64(n) = eval_expr_ref(e, row, ctx)? {
                    *sum = sum
                        .checked_add(n)
                        .ok_or_else(|| BqError::semantic("INT64 overflow in SUM"))?;
                    *any = true;
                }
                Ok(())
            }
            (Self::SumFloat { sum, any }, StreamAggKind::SumFloat(e)) => {
                let val = eval_expr_ref(e, row, ctx)?;
                if let Some(f) = as_f64(&val) {
                    *sum = checked_float_sum(*sum, f)?;
                    *any = true;
                }
                Ok(())
            }
            (Self::AvgFloat { sum, count }, StreamAggKind::AvgFloat(e)) => {
                let val = eval_expr_ref(e, row, ctx)?;
                if let Some(f) = as_f64(&val) {
                    *sum += f;
                    *count += 1;
                }
                Ok(())
            }
            (
                Self::MinMax {
                    best,
                    has_nan,
                    is_min,
                },
                StreamAggKind::Min(e) | StreamAggKind::Max(e),
            ) => {
                let val = eval_expr_ref(e, row, ctx)?;
                update_min_max(best, has_nan, *is_min, val)
            }
            (state, kind) => update_misc_state(state, kind, row, ctx),
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "BigQuery AVG returns IEEE-754 FLOAT64 divided by row count"
    )]
    pub(super) fn finalize(self, kind: &StreamAggKind<'_>) -> BqResult<BqValue> {
        match (self, kind) {
            (Self::Count(c), _) => Ok(BqValue::Int64(c)),
            (Self::SumInt { sum, any }, _) => Ok(if any {
                BqValue::Int64(sum)
            } else {
                BqValue::Null
            }),
            (Self::SumFloat { sum, any }, _) => Ok(if any {
                BqValue::Float64(sum)
            } else {
                BqValue::Null
            }),
            (Self::AvgFloat { sum, count }, _) => Ok(if count == 0 {
                BqValue::Null
            } else {
                BqValue::Float64(sum / (count as f64))
            }),
            (Self::MinMax { best, .. }, _) => Ok(best.unwrap_or(BqValue::Null)),
            (Self::AnyValue(v), _) => Ok(v.unwrap_or(BqValue::Null)),
            (Self::Logical { val, .. }, _) => Ok(val.map_or(BqValue::Null, BqValue::Bool)),
            (Self::Bitwise { val, .. }, _) => Ok(val.map_or(BqValue::Null, BqValue::Int64)),
            (Self::ArrayAgg(acc), StreamAggKind::ArrayAgg(spec)) => acc.finalize(spec),
            _ => Err(BqError::internal("Mismatched streaming aggregate finalize")),
        }
    }
}

fn update_misc_state(
    state: &mut StreamAggState,
    kind: &StreamAggKind<'_>,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<()> {
    match (state, kind) {
        (StreamAggState::AnyValue(slot), StreamAggKind::AnyValue(e)) => {
            if slot.is_none() {
                let val = eval_expr_ref(e, row, ctx)?;
                if !val.is_null() {
                    *slot = Some(val);
                }
            }
            Ok(())
        }
        (
            StreamAggState::Logical { val: slot, is_and },
            StreamAggKind::LogicalAnd(e) | StreamAggKind::LogicalOr(e),
        ) => {
            if let BqValue::Bool(b) = eval_expr_ref(e, row, ctx)? {
                *slot = Some(slot.map_or(b, |cur| if *is_and { cur && b } else { cur || b }));
            }
            Ok(())
        }
        (
            StreamAggState::Bitwise { val: slot, op },
            StreamAggKind::BitAnd(e) | StreamAggKind::BitOr(e) | StreamAggKind::BitXor(e),
        ) => {
            if let BqValue::Int64(n) = eval_expr_ref(e, row, ctx)? {
                let op_code = *op;
                *slot = Some(slot.map_or(n, |cur| match op_code {
                    0 => cur & n,
                    1 => cur | n,
                    _ => cur ^ n,
                }));
            }
            Ok(())
        }
        _ => Err(BqError::internal("Mismatched streaming aggregate state")),
    }
}

fn update_min_max(
    best: &mut Option<BqValue>,
    has_nan: &mut bool,
    is_min: bool,
    v: BqValue,
) -> BqResult<()> {
    if v.is_null() || *has_nan {
        return Ok(());
    }
    super::key_types::check_min_max_arg(&v, is_min)?;
    if matches!(v, BqValue::Float64(f) if f.is_nan()) {
        *has_nan = true;
        *best = Some(v);
        return Ok(());
    }
    *best = match best.take() {
        None => Some(v),
        Some(cur) => {
            let ord = compare_values(&v, &cur)?;
            let take_new = if is_min {
                ord == Some(Ordering::Less)
            } else {
                ord == Some(Ordering::Greater)
            };
            Some(if take_new { v } else { cur })
        }
    };
    Ok(())
}

/// Adds `value` to a `SUM(FLOAT64)` accumulator. Like `BigQuery`, a finite sum that overflows
/// to infinity is an error, while infinite inputs propagate as `inf`/`NaN`.
fn checked_float_sum(sum: f64, value: f64) -> BqResult<f64> {
    let next = sum + value;
    if next.is_infinite() && sum.is_finite() && value.is_finite() {
        return Err(BqError::semantic("FLOAT64 overflow in SUM"));
    }
    Ok(next)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "BigQuery AVG promotes INT64 to FLOAT64"
)]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only INT64 and FLOAT64 contribute to floating-point SUM/AVG accumulators"
)]
const fn as_f64(v: &BqValue) -> Option<f64> {
    match v {
        BqValue::Int64(n) => Some(*n as f64),
        BqValue::Float64(f) => Some(*f),
        _ => None,
    }
}

pub(super) struct StreamEvalCtx<'a> {
    pub keys: &'a [BqValue],
    pub agg_vals: &'a [BqValue],
    pub schema_row: &'a EvalRow,
    pub exec: &'a ExecContext<'a>,
}

pub(super) fn eval_stream_expr(
    expr: &StreamExpr<'_>,
    sctx: &StreamEvalCtx<'_>,
) -> BqResult<BqValue> {
    match expr {
        StreamExpr::GroupKey(idx) => Ok(sctx.keys.get(*idx).cloned().unwrap_or(BqValue::Null)),
        StreamExpr::AggResult(idx) => Ok(sctx.agg_vals.get(*idx).cloned().unwrap_or(BqValue::Null)),
        StreamExpr::Const(e) => eval_expr(e, &EvalRow::default(), sctx.exec),
        StreamExpr::Grouped(inner) => eval_stream_expr(inner, sctx),
        StreamExpr::FieldAccess { base, field } => {
            let v = eval_stream_expr(base, sctx)?;
            access_struct_field(&v, field)
        }
        StreamExpr::Subscript { base, kind, index } => {
            let bv = eval_stream_expr(base, sctx)?;
            let iv = eval_stream_expr(index, sctx)?;
            eval_subscript_values(bv, *kind, iv)
        }
        StreamExpr::Unary { op, inner } => eval_unary(*op, eval_stream_expr(inner, sctx)?),
        StreamExpr::Binary { left, op, right } => eval_stream_binary(*op, left, right, sctx),
        StreamExpr::Is { inner, test } => Ok(eval_is_test(&eval_stream_expr(inner, sctx)?, *test)),
        StreamExpr::Cast { inner, ty, safe } => {
            let v = eval_stream_expr(inner, sctx)?;
            let target = ty.to_bq_type()?;
            match cast_value(v, &target) {
                Ok(out) => Ok(out),
                Err(e) if *safe && e.is_safe_suppressible() => Ok(BqValue::Null),
                Err(e) => Err(e),
            }
        }
        StreamExpr::Function { call, upper, args } => eval_stream_fn(call, upper, args, sctx),
        StreamExpr::Case {
            operand,
            whens,
            else_res,
            branch_exprs,
        } => eval_stream_case(
            operand.as_deref(),
            whens,
            else_res.as_deref(),
            branch_exprs,
            sctx,
        ),
        StreamExpr::StructLit(fields) => {
            let mut out = Vec::with_capacity(fields.len());
            for (name, fe) in fields {
                let value = eval_stream_expr(fe, sctx)?;
                out.push(BqStructFieldValue {
                    name: name.clone(),
                    value,
                });
            }
            Ok(BqValue::Struct(out))
        }
    }
}

fn eval_stream_binary(
    op: BinaryOp,
    left: &StreamExpr<'_>,
    right: &StreamExpr<'_>,
    sctx: &StreamEvalCtx<'_>,
) -> BqResult<BqValue> {
    if matches!(op, BinaryOp::And | BinaryOp::Or) {
        let lv = eval_stream_expr(left, sctx)?;
        let lb = to_opt_bool(&lv)?;
        if (op == BinaryOp::And && lb == Some(false)) || (op == BinaryOp::Or && lb == Some(true)) {
            return Ok(BqValue::Bool(lb.unwrap_or(false)));
        }
        let rv = eval_stream_expr(right, sctx)?;
        let rb = to_opt_bool(&rv)?;
        return Ok(combine_logical(op, lb, rb));
    }
    let lv = eval_stream_expr(left, sctx)?;
    let rv = eval_stream_expr(right, sctx)?;
    eval_binary(op, lv, rv)
}

fn eval_stream_case(
    operand: Option<&StreamExpr<'_>>,
    whens: &[(StreamExpr<'_>, StreamExpr<'_>)],
    else_res: Option<&StreamExpr<'_>>,
    branch_exprs: &[&Expr],
    sctx: &StreamEvalCtx<'_>,
) -> BqResult<BqValue> {
    let op_val = operand.map(|e| eval_stream_expr(e, sctx)).transpose()?;
    let mut val = BqValue::Null;
    let mut matched = false;
    for (cond_e, res_e) in whens {
        let cv = eval_stream_expr(cond_e, sctx)?;
        let ok = match &op_val {
            Some(ov) => !ov.is_null() && !cv.is_null() && values_equal(ov, &cv)?,
            None => matches!(cv, BqValue::Bool(true)),
        };
        if ok {
            val = eval_stream_expr(res_e, sctx)?;
            matched = true;
            break;
        }
    }
    if !matched {
        if let Some(el) = else_res {
            val = eval_stream_expr(el, sctx)?;
        }
    }
    coerce_to_expr_supertype(val, branch_exprs, sctx.schema_row, sctx.exec)
}

fn eval_stream_fn(
    call: &FunctionCall,
    upper: &str,
    args: &[StreamExpr<'_>],
    sctx: &StreamEvalCtx<'_>,
) -> BqResult<BqValue> {
    if matches!(upper, "IF" | "COALESCE" | "IFNULL" | "NULLIF") {
        let val = eval_stream_short_circuit(upper, args, sctx)?;
        let branch_exprs: Vec<&Expr> = if upper == "IF" {
            call.args.iter().skip(1).map(|a| &a.expr).collect()
        } else {
            call.args.iter().map(|a| &a.expr).collect()
        };
        return coerce_to_expr_supertype(val, &branch_exprs, sctx.schema_row, sctx.exec);
    }
    let mut vals = Vec::with_capacity(args.len());
    for a in args {
        vals.push(eval_stream_expr(a, sctx)?);
    }
    eval_scalar_builtin(upper, vals, sctx.exec)?
        .ok_or_else(|| BqError::unimplemented(format!("Function '{upper}' is not implemented")))
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "IF condition only accepts BOOL or NULL"
)]
fn eval_stream_short_circuit(
    upper: &str,
    args: &[StreamExpr<'_>],
    sctx: &StreamEvalCtx<'_>,
) -> BqResult<BqValue> {
    match upper {
        "IF" => {
            let [c, t, f] = args else {
                return Err(BqError::query("IF expects 3 arguments"));
            };
            match eval_stream_expr(c, sctx)? {
                BqValue::Bool(true) => eval_stream_expr(t, sctx),
                BqValue::Bool(false) | BqValue::Null => eval_stream_expr(f, sctx),
                other => Err(BqError::query(format!(
                    "IF condition must be BOOL, got {}",
                    other.infer_type()?
                ))),
            }
        }
        "IFNULL" => {
            let [a, b] = args else {
                return Err(BqError::query("IFNULL expects 2 arguments"));
            };
            let av = eval_stream_expr(a, sctx)?;
            if av.is_null() {
                eval_stream_expr(b, sctx)
            } else {
                Ok(av)
            }
        }
        "NULLIF" => {
            let [a, b] = args else {
                return Err(BqError::query("NULLIF expects 2 arguments"));
            };
            let av = eval_stream_expr(a, sctx)?;
            let bv = eval_stream_expr(b, sctx)?;
            if av.is_null() || bv.is_null() {
                Ok(av)
            } else if values_equal(&av, &bv)? {
                Ok(BqValue::Null)
            } else {
                Ok(av)
            }
        }
        _ => {
            for a in args {
                let v = eval_stream_expr(a, sctx)?;
                if !v.is_null() {
                    return Ok(v);
                }
            }
            Ok(BqValue::Null)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::checked_float_sum;
    use crate::error::BqErrorKind;

    #[test]
    fn finite_sum_is_exact() {
        assert_eq!(
            checked_float_sum(1.5, 2.25).unwrap().to_bits(),
            3.75_f64.to_bits()
        );
        assert_eq!(
            checked_float_sum(0.0, -0.0).unwrap().to_bits(),
            0.0_f64.to_bits()
        );
    }

    #[test]
    fn finite_overflow_is_semantic_error() {
        for (sum, value) in [
            (1.1e308, 1.2e308),
            (-1.1e308, -1.2e308),
            (f64::MAX, f64::MAX),
        ] {
            let err = checked_float_sum(sum, value).unwrap_err();
            assert_eq!(err.kind, BqErrorKind::Semantic);
            assert_eq!(err.message, "FLOAT64 overflow in SUM");
        }
    }

    #[test]
    fn infinite_and_nan_inputs_propagate() {
        assert!(checked_float_sum(1.0, f64::INFINITY).unwrap().is_infinite());
        assert!(checked_float_sum(f64::INFINITY, 1.0e308)
            .unwrap()
            .is_infinite());
        assert!(checked_float_sum(f64::INFINITY, f64::NEG_INFINITY)
            .unwrap()
            .is_nan());
        assert!(checked_float_sum(f64::NAN, 1.0).unwrap().is_nan());
    }
}
