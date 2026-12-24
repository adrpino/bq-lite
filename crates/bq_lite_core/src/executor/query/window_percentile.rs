//! `PERCENTILE_CONT` and `PERCENTILE_DISC`.

use std::cmp::Ordering;

use crate::ast::{FunctionCall, NullHandling, WindowSpec};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext};
use crate::executor::evaluator::eval_expr;
use crate::types::coercion::coerce_value;
use crate::types::{BqType, BqValue};

use super::agg_approx::sort_approx_values;
use super::window_fns::{set_out, WindowPart};

pub(super) fn eval_percentile(
    name: &str,
    call: &FunctionCall,
    spec: &WindowSpec,
    part: WindowPart<'_>,
    ctx: &ExecContext<'_>,
    out: &mut [BqValue],
) -> BqResult<()> {
    let not_allowed = |clause: &str| {
        BqError::query(format!(
            "{clause} is not allowed for analytic function {}",
            name.to_ascii_lowercase()
        ))
    };
    if !spec.order_by.is_empty() {
        return Err(not_allowed("Window ORDER BY"));
    }
    if spec.frame.is_some() {
        return Err(not_allowed("Window framing clause"));
    }
    let [value_arg, percentile_arg] = call.args.as_slice() else {
        return Err(BqError::query(format!(
            "No matching signature for analytic function {name}"
        )));
    };
    let percentile = eval_expr(&percentile_arg.expr, &EvalRow::default(), ctx)?;
    if percentile.is_null() {
        return Err(BqError::query(format!(
            "Argument 2 to {name} must be non-NULL"
        )));
    }
    let BqValue::Float64(percentile) = coerce_value(percentile, &BqType::Float64)? else {
        return Err(BqError::internal("percentile is not a FLOAT64"));
    };
    if !(0.0..=1.0).contains(&percentile) {
        return Err(BqError::query(format!(
            "Argument 2 to {name} must be between 0 and 1"
        )));
    }
    let keep_nulls = call.null_handling == Some(NullHandling::RespectNulls);
    let mut values = Vec::with_capacity(part.indices.len());
    for &idx in part.indices {
        let row = part
            .rows
            .get(idx)
            .ok_or_else(|| BqError::internal("row idx"))?;
        let value = eval_expr(&value_arg.expr, row, ctx)?;
        if keep_nulls || !value.is_null() {
            values.push(value);
        }
    }
    sort_approx_values(&mut values)?;
    let result = if name == "PERCENTILE_CONT" {
        interpolate(&values, percentile)?
    } else {
        first_at_or_above(&values, percentile)
    };
    for &idx in part.indices {
        set_out(out, idx, result.clone());
    }
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Positions are between 0 and the number of rows"
)]
fn interpolate(values: &[BqValue], percentile: f64) -> BqResult<BqValue> {
    let Some(last) = values.len().checked_sub(1) else {
        return Ok(BqValue::Null);
    };
    let position = percentile * last as f64;
    let at = |position: f64| {
        let value = values
            .get(position as usize)
            .cloned()
            .unwrap_or(BqValue::Null);
        coerce_value(value, &BqType::Float64)
    };
    let (below, above) = (at(position.floor())?, at(position.ceil())?);
    Ok(match (&below, &above) {
        (BqValue::Float64(low), BqValue::Float64(high)) => {
            let fraction = position - position.floor();
            if fraction.partial_cmp(&0.0) == Some(Ordering::Equal) {
                below
            } else {
                BqValue::Float64(low * (1.0 - fraction) + high * fraction)
            }
        }
        (BqValue::Null, _) => above,
        _ => below,
    })
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Positions are between 0 and the number of rows"
)]
fn first_at_or_above(values: &[BqValue], percentile: f64) -> BqValue {
    let position = (percentile * values.len() as f64).ceil() as usize;
    values
        .get(position.saturating_sub(1))
        .cloned()
        .unwrap_or(BqValue::Null)
}
