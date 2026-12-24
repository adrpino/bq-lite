//! `MOD`, `DIV`, trigonometric functions and `GENERATE_ARRAY`.

use num_bigint::BigInt;
use num_traits::{Signed, ToPrimitive, Zero};

use crate::error::{BqError, BqResult};
use crate::types::coercion::{coerce_value, common_supertype};
use crate::types::{BqBigNumeric, BqNumeric, BqType, BqValue};

const MAX_GENERATED_ARRAY_LEN: usize = 1_000_000;

pub(super) const MATH_EXTRA_FUNCTIONS: &[&str] = &[
    "ACOS",
    "ACOSH",
    "ASIN",
    "ASINH",
    "ATAN",
    "ATAN2",
    "ATANH",
    "COS",
    "COSH",
    "COT",
    "COTH",
    "CSC",
    "CSCH",
    "DIV",
    "GENERATE_ARRAY",
    "MOD",
    "SEC",
    "SECH",
    "SIN",
    "SINH",
    "TAN",
    "TANH",
];

pub(super) fn eval_math_extra_fn(name: &str, args: &[BqValue]) -> BqResult<Option<BqValue>> {
    match name {
        "MOD" => eval_mod(args).map(Some),
        "DIV" => eval_div(args).map(Some),
        "GENERATE_ARRAY" => eval_generate_array(args).map(Some),
        "ATAN2" => eval_atan2(args).map(Some),
        _ => trig_function(name).map_or(Ok(None), |f| eval_trig(name, f, args).map(Some)),
    }
}

fn trig_function(name: &str) -> Option<fn(f64) -> f64> {
    Some(match name {
        "ACOS" => f64::acos,
        "ACOSH" => f64::acosh,
        "ASIN" => f64::asin,
        "ASINH" => f64::asinh,
        "ATAN" => f64::atan,
        "ATANH" => f64::atanh,
        "COS" => f64::cos,
        "COSH" => f64::cosh,
        "COT" => |x| x.tan().recip(),
        "COTH" => |x| x.tanh().recip(),
        "CSC" => |x| x.sin().recip(),
        "CSCH" => |x| x.sinh().recip(),
        "SEC" => |x| x.cos().recip(),
        "SECH" => |x| x.cosh().recip(),
        "SIN" => f64::sin,
        "SINH" => f64::sinh,
        "TAN" => f64::tan,
        "TANH" => f64::tanh,
        _ => return None,
    })
}

#[expect(
    clippy::unnecessary_box_returns,
    reason = "BqResult uses Box<BqError> directly"
)]
fn no_signature(name: &str, args: &[BqValue]) -> Box<BqError> {
    let types: Vec<String> = args
        .iter()
        .map(|arg| {
            arg.infer_type()
                .map_or_else(|_| "NULL".to_owned(), |ty| ty.to_string())
        })
        .collect();
    BqError::query(format!(
        "No matching signature for function {name}\n  Argument types: {}",
        types.join(", ")
    ))
}

fn float_arg(name: &str, args: &[BqValue], position: usize) -> BqResult<Option<f64>> {
    let arg = args.get(position).ok_or_else(|| no_signature(name, args))?;
    if arg.is_null() {
        return Ok(None);
    }
    match coerce_value(arg.clone(), &BqType::Float64) {
        Ok(BqValue::Float64(x)) => Ok(Some(x)),
        _ => Err(no_signature(name, args)),
    }
}

/// A finite input must give a finite result; NaN and infinity pass through.
fn eval_trig(name: &str, f: fn(f64) -> f64, args: &[BqValue]) -> BqResult<BqValue> {
    if args.len() != 1 {
        return Err(no_signature(name, args));
    }
    let Some(x) = float_arg(name, args, 0)? else {
        return Ok(BqValue::Null);
    };
    let result = f(x);
    if x.is_finite() && !result.is_finite() {
        let problem = if matches!(name, "SINH" | "COSH") {
            "overflow"
        } else {
            "error"
        };
        return Err(BqError::semantic(format!(
            "Floating point {problem} in function: {name}({})",
            BqValue::Float64(x)
        )));
    }
    Ok(BqValue::Float64(result))
}

fn eval_atan2(args: &[BqValue]) -> BqResult<BqValue> {
    if args.len() != 2 {
        return Err(no_signature("ATAN2", args));
    }
    let (y, x) = (float_arg("ATAN2", args, 0)?, float_arg("ATAN2", args, 1)?);
    Ok(y.zip(x)
        .map_or(BqValue::Null, |(y, x)| BqValue::Float64(y.atan2(x))))
}

/// Two exact numbers of the same type, or `None` when one is NULL.
fn exact_operands(name: &str, args: &[BqValue]) -> BqResult<Option<(BqValue, BqValue)>> {
    let [a, b] = args else {
        return Err(no_signature(name, args));
    };
    let ty = common_supertype(&[a.infer_type()?, b.infer_type()?])
        .map_err(|_| no_signature(name, args))?;
    if !matches!(
        ty,
        BqType::Int64 | BqType::Numeric | BqType::BigNumeric | BqType::UntypedNull
    ) {
        return Err(no_signature(name, args));
    }
    if a.is_null() || b.is_null() {
        return Ok(None);
    }
    Ok(Some((
        coerce_value(a.clone(), &ty)?,
        coerce_value(b.clone(), &ty)?,
    )))
}

#[expect(
    clippy::unnecessary_box_returns,
    reason = "BqResult uses Box<BqError> directly"
)]
fn zero_divisor(name: &str, a: &BqValue, b: &BqValue) -> Box<BqError> {
    BqError::semantic(format!("division by zero: {name}({a}, {b})"))
}

fn eval_mod(args: &[BqValue]) -> BqResult<BqValue> {
    let Some((a, b)) = exact_operands("MOD", args)? else {
        return Ok(BqValue::Null);
    };
    let zero = || zero_divisor("MOD", &a, &b);
    match (&a, &b) {
        (BqValue::Int64(_), BqValue::Int64(0)) => Err(zero()),
        (BqValue::Int64(x), BqValue::Int64(y)) => Ok(BqValue::Int64(x.wrapping_rem(*y))),
        (BqValue::Numeric(x), BqValue::Numeric(y)) => {
            let rest = x
                .raw_scaled()
                .checked_rem(y.raw_scaled())
                .ok_or_else(zero)?;
            Ok(BqValue::Numeric(BqNumeric::from_scaled(rest)?))
        }
        (BqValue::BigNumeric(x), BqValue::BigNumeric(y)) => {
            if y.raw_scaled().is_zero() {
                return Err(zero());
            }
            let rest = x.raw_scaled() % y.raw_scaled();
            Ok(BqValue::BigNumeric(Box::new(BqBigNumeric::from_scaled(
                rest,
            )?)))
        }
        _ => Err(no_signature("MOD", args)),
    }
}

fn eval_div(args: &[BqValue]) -> BqResult<BqValue> {
    let Some((a, b)) = exact_operands("DIV", args)? else {
        return Ok(BqValue::Null);
    };
    match (&a, &b) {
        (BqValue::Int64(x), BqValue::Int64(0)) => {
            Err(BqError::semantic(format!("division by zero: {x} / 0")))
        }
        (BqValue::Int64(x), BqValue::Int64(y)) => x
            .checked_div(*y)
            .map(BqValue::Int64)
            .ok_or_else(|| BqError::semantic("Integer Overflow")),
        (BqValue::Numeric(x), BqValue::Numeric(y)) => {
            let quotient = x
                .raw_scaled()
                .checked_div(y.raw_scaled())
                .ok_or_else(|| zero_divisor("DIV", &a, &b))?;
            let one = BqNumeric::from_i64(1).raw_scaled();
            quotient
                .checked_mul(one)
                .ok_or_else(|| BqError::semantic("numeric overflow: DIV"))
                .and_then(BqNumeric::from_scaled)
                .map(BqValue::Numeric)
        }
        (BqValue::BigNumeric(x), BqValue::BigNumeric(y)) => {
            if y.raw_scaled().is_zero() {
                return Err(zero_divisor("DIV", &a, &b));
            }
            let quotient = x.raw_scaled() / y.raw_scaled();
            let scaled = quotient * BqBigNumeric::from_i64(1).raw_scaled();
            Ok(BqValue::BigNumeric(Box::new(BqBigNumeric::from_scaled(
                scaled,
            )?)))
        }
        _ => Err(no_signature("DIV", args)),
    }
}

#[expect(
    clippy::unnecessary_box_returns,
    reason = "BqResult uses Box<BqError> directly"
)]
fn too_long() -> Box<BqError> {
    BqError::semantic(format!(
        "GENERATE_ARRAY result exceeds maximum length of {MAX_GENERATED_ARRAY_LEN} elements"
    ))
}

/// The bounds and the step share one type: `INT64`, `NUMERIC`, `BIGNUMERIC` or `FLOAT64`.
fn eval_generate_array(args: &[BqValue]) -> BqResult<BqValue> {
    let (start, end, step) = match args {
        [start, end] => (start, end, BqValue::Int64(1)),
        [start, end, step] => (start, end, step.clone()),
        _ => return Err(no_signature("GENERATE_ARRAY", args)),
    };
    if start.is_null() || end.is_null() || step.is_null() {
        return Ok(BqValue::Null);
    }
    let ty = common_supertype(&[start.infer_type()?, end.infer_type()?, step.infer_type()?])
        .map_err(|_| no_signature("GENERATE_ARRAY", args))?;
    let start = coerce_value(start.clone(), &ty)?;
    let end = coerce_value(end.clone(), &ty)?;
    let step = coerce_value(step, &ty)?;
    let items = match (&start, &end, &step) {
        (BqValue::Int64(a), BqValue::Int64(b), BqValue::Int64(s)) => {
            exact_series(&(*a).into(), &(*b).into(), &(*s).into())?
                .iter()
                .filter_map(ToPrimitive::to_i64)
                .map(BqValue::Int64)
                .collect()
        }
        (BqValue::Numeric(a), BqValue::Numeric(b), BqValue::Numeric(s)) => exact_series(
            &a.raw_scaled().into(),
            &b.raw_scaled().into(),
            &s.raw_scaled().into(),
        )?
        .iter()
        .filter_map(ToPrimitive::to_i128)
        .map(|raw| BqNumeric::from_scaled(raw).map(BqValue::Numeric))
        .collect::<BqResult<_>>()?,
        (BqValue::BigNumeric(a), BqValue::BigNumeric(b), BqValue::BigNumeric(s)) => {
            exact_series(a.raw_scaled(), b.raw_scaled(), s.raw_scaled())?
                .into_iter()
                .map(|raw| BqBigNumeric::from_scaled(raw).map(|n| BqValue::BigNumeric(Box::new(n))))
                .collect::<BqResult<_>>()?
        }
        (BqValue::Float64(a), BqValue::Float64(b), BqValue::Float64(s)) => {
            float_series(*a, *b, *s)?
        }
        _ => return Err(no_signature("GENERATE_ARRAY", args)),
    };
    Ok(BqValue::Array(items))
}

#[expect(
    clippy::unnecessary_box_returns,
    reason = "BqResult uses Box<BqError> directly"
)]
fn zero_step() -> Box<BqError> {
    BqError::semantic("GENERATE_ARRAY step cannot be 0.")
}

fn exact_series(start: &BigInt, end: &BigInt, step: &BigInt) -> BqResult<Vec<BigInt>> {
    if step.is_zero() {
        return Err(zero_step());
    }
    let span = end - start;
    if !span.is_zero() && span.is_negative() != step.is_negative() {
        return Ok(Vec::new());
    }
    let last = (span / step)
        .to_usize()
        .filter(|&n| n < MAX_GENERATED_ARRAY_LEN)
        .ok_or_else(too_long)?;
    Ok((0..=last).map(|i| start + step * BigInt::from(i)).collect())
}

/// Every element is `start + i * step`, so rounding errors do not add up.
fn float_series(start: f64, end: f64, step: f64) -> BqResult<Vec<BqValue>> {
    if step.classify() == std::num::FpCategory::Zero {
        return Err(zero_step());
    }
    let mut out = Vec::new();
    for i in 0_u32.. {
        let offset = f64::from(i) * step;
        let value = start + offset;
        let inside = if step > 0.0 {
            value <= end
        } else {
            value >= end
        };
        if !inside {
            break;
        }
        if out.len() >= MAX_GENERATED_ARRAY_LEN {
            return Err(too_long());
        }
        out.push(BqValue::Float64(value));
    }
    Ok(out)
}
