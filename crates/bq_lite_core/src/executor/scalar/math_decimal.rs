//! `NUMERIC` and `BIGNUMERIC` results of `CEIL`, `FLOOR`, `SQRT`, `CBRT`, `EXP`, `LN`, `LOG`,
//! `LOG10` and `POW`, computed with fixed-point integers.

use num_bigint::BigInt;
use num_integer::Integer;
use num_traits::{One, Signed, ToPrimitive, Zero};

use crate::error::{BqError, BqResult};
use crate::types::coercion::{coerce_value, common_supertype};
use crate::types::{BqBigNumeric, BqNumeric, BqType, BqValue};

/// Digits after the decimal point in intermediate results. `BIGNUMERIC` has at most 77 digits.
const WORKING_DIGITS: u32 = 130;
const BIGNUMERIC_DIGITS: u32 = 38;
const NUMERIC_DIGITS: u32 = 9;
/// e^90 is above the largest `BIGNUMERIC`.
const MAX_EXPONENT: u32 = 90;

const DECIMAL_FUNCTIONS: &[&str] = &[
    "CBRT", "CEIL", "CEILING", "EXP", "FLOOR", "LN", "LOG", "LOG10", "POW", "POWER", "SQRT",
];

fn pow10(digits: u32) -> BigInt {
    BigInt::from(10_u8).pow(digits)
}

fn one() -> BigInt {
    pow10(WORKING_DIGITS)
}

fn mul(a: &BigInt, b: &BigInt) -> BigInt {
    a * b / one()
}

fn div(a: &BigInt, b: &BigInt) -> BigInt {
    a * one() / b
}

/// Whether an argument is a `NUMERIC` or `BIGNUMERIC` and none is a `FLOAT64` or NULL.
pub(super) fn is_decimal_call(name: &str, args: &[BqValue]) -> BqResult<bool> {
    let has_decimal = args
        .iter()
        .any(|a| matches!(a, BqValue::Numeric(_) | BqValue::BigNumeric(_)));
    if !has_decimal || !DECIMAL_FUNCTIONS.contains(&name) || args.iter().any(BqValue::is_null) {
        return Ok(false);
    }
    Ok(matches!(
        result_type(args)?,
        BqType::Numeric | BqType::BigNumeric
    ))
}

fn result_type(args: &[BqValue]) -> BqResult<BqType> {
    let types = args
        .iter()
        .map(BqValue::infer_type)
        .collect::<BqResult<Vec<_>>>()?;
    common_supertype(&types)
}

pub(super) fn eval_decimal_fn(name: &str, args: &[BqValue]) -> BqResult<BqValue> {
    let ty = result_type(args)?;
    let inputs = args
        .iter()
        .map(|arg| to_fixed(arg.clone()))
        .collect::<BqResult<Vec<_>>>()?;
    let result = match (name, inputs.as_slice()) {
        ("CEIL" | "CEILING", [x]) => -((-x).div_floor(&one())) * one(),
        ("FLOOR", [x]) => x.div_floor(&one()) * one(),
        ("SQRT", [x]) => (x * one()).sqrt(),
        ("CBRT", [x]) => (x * one() * one()).cbrt(),
        ("EXP", [x]) => exp(x)?,
        ("LN" | "LOG", [x]) => ln(x),
        ("LOG10", [x]) => div(&ln(x), &ln(&(one() * 10))),
        ("LOG", [x, base]) => div(&ln(x), &ln(base)),
        ("POW" | "POWER", [x, y]) => pow(x, y)?,
        _ => {
            return Err(BqError::query(format!(
                "No matching signature for function {name}"
            )))
        }
    };
    from_fixed(&result, &ty)
}

fn to_fixed(val: BqValue) -> BqResult<BigInt> {
    let BqValue::BigNumeric(n) = coerce_value(val, &BqType::BigNumeric)? else {
        return Err(BqError::internal("value is not a BIGNUMERIC"));
    };
    Ok(n.raw_scaled() * pow10(WORKING_DIGITS - BIGNUMERIC_DIGITS))
}

/// Rounds half away from zero to the digits of the type.
fn from_fixed(val: &BigInt, ty: &BqType) -> BqResult<BqValue> {
    let is_numeric = matches!(ty, BqType::Numeric);
    let digits = if is_numeric {
        NUMERIC_DIGITS
    } else {
        BIGNUMERIC_DIGITS
    };
    let unit = pow10(WORKING_DIGITS - digits);
    let doubled: BigInt = val.abs() * 2_u8 + &unit;
    let rounded: BigInt = doubled / (unit * 2_u8) * val.signum();
    if is_numeric {
        let raw = rounded
            .to_i128()
            .ok_or_else(|| BqError::semantic("numeric overflow"))?;
        return BqNumeric::from_scaled(raw).map(BqValue::Numeric);
    }
    BqBigNumeric::from_scaled(rounded).map(|n| BqValue::BigNumeric(Box::new(n)))
}

/// `2 * atanh(z)` for small `z`.
fn two_atanh(z: &BigInt) -> BigInt {
    let square = mul(z, z);
    let mut power = z.clone();
    let mut sum = BigInt::zero();
    let mut divisor = 1_u32;
    while !power.is_zero() {
        sum += &power / divisor;
        power = mul(&power, &square);
        divisor += 2;
    }
    sum * 2
}

/// Natural logarithm of a positive number: `x = m * 2^k` with `m` close to 1.
fn ln(x: &BigInt) -> BigInt {
    let mut mantissa = x.clone();
    let mut twos = 0_i32;
    while mantissa > one() * 3 / 2 {
        mantissa /= 2;
        twos += 1;
    }
    while mantissa < one() * 3 / 4 {
        mantissa *= 2;
        twos -= 1;
    }
    let ln_2 = two_atanh(&(one() / 3));
    two_atanh(&div(&(&mantissa - one()), &(&mantissa + one()))) + ln_2 * twos
}

/// Taylor series after dividing by 2^12, then squaring 12 times.
fn exp(x: &BigInt) -> BqResult<BigInt> {
    const HALVINGS: u32 = 12;
    if *x > one() * MAX_EXPONENT {
        return Err(BqError::semantic("numeric overflow"));
    }
    if *x < -(one() * WORKING_DIGITS) {
        return Ok(BigInt::zero());
    }
    let small = x / BigInt::from(2_u8).pow(HALVINGS);
    let mut term = one();
    let mut sum = one();
    let mut n = 1_u32;
    while !term.is_zero() {
        term = mul(&term, &small) / n;
        sum += &term;
        n += 1;
    }
    for _ in 0..HALVINGS {
        sum = mul(&sum, &sum);
    }
    Ok(sum)
}

fn pow(x: &BigInt, y: &BigInt) -> BqResult<BigInt> {
    let (whole, fraction) = y.div_rem(&one());
    if fraction.is_zero() {
        if let Some(n) = whole.abs().to_u32() {
            return whole_power(x, n, whole.is_negative());
        }
    }
    if x.is_zero() {
        return Ok(BigInt::zero());
    }
    if x.is_negative() {
        return Err(BqError::semantic(
            "POW of a negative base needs a whole exponent",
        ));
    }
    exp(&mul(y, &ln(x)))
}

fn whole_power(x: &BigInt, n: u32, invert: bool) -> BqResult<BigInt> {
    if invert && x.is_zero() {
        return Err(BqError::semantic("division by zero in POW"));
    }
    let limit = one() * pow10(BIGNUMERIC_DIGITS + 1);
    let mut base = if invert { div(&one(), x) } else { x.clone() };
    let mut left = n;
    let mut result = one();
    while !left.is_zero() {
        if (left & 1).is_one() {
            result = mul(&result, &base);
        }
        left >>= 1;
        if result.abs() > limit || (!left.is_zero() && base.abs() > limit) {
            return Err(BqError::semantic("numeric overflow"));
        }
        base = mul(&base, &base);
    }
    Ok(result)
}
