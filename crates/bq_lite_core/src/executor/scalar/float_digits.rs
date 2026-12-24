//! Decimal digits of numbers for `FORMAT` and `CAST(... AS STRING FORMAT ...)`.
//!
//! `BigQuery` rounds a `FLOAT64` half away from zero after scaling its mantissa as a double, so
//! `1.45` prints as `1.5` with one decimal although the stored value is slightly below the tie.
//! `NUMERIC` and `BIGNUMERIC` round on their exact decimal digits.

use std::fmt::Write as _;

/// Shortest digits that round-trip and the decimal exponent of the first one.
fn shortest_digits(v: f64) -> (String, i32) {
    let raw = format!("{v:e}");
    let (mantissa, exp) = raw.split_once('e').unwrap_or((raw.as_str(), "0"));
    (mantissa.replace('.', ""), exp.parse().unwrap_or(0))
}

fn pow10(exp: i32) -> f64 {
    format!("1e{exp}").parse().unwrap_or(f64::INFINITY)
}

/// `round(v * 10^(decimals - exp))` as digits, where `exp` is the exponent of `v`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Both parts are finite, non-negative and below 10^17"
)]
fn scaled_digits(v: f64, digits: &str, exp: i32, decimals: usize) -> String {
    if digits.len() <= decimals + 1 {
        return format!("{digits:0<width$}", width = decimals + 1);
    }
    let mantissa = v * pow10(-exp);
    if !mantissa.is_finite() {
        let exact = format!("{v:.decimals$e}");
        return exact.split('e').next().unwrap_or("0").replace('.', "");
    }
    let whole = mantissa.floor();
    let scale = pow10(i32::try_from(decimals).unwrap_or(i32::MAX));
    let frac = (mantissa - whole).mul_add(scale, 0.5).floor();
    let unit = 10_u64.saturating_pow(u32::try_from(decimals).unwrap_or(u32::MAX));
    (whole as u64)
        .saturating_mul(unit)
        .saturating_add(frac as u64)
        .max(unit)
        .to_string()
}

fn place_point(digits: &str, decimals: usize) -> String {
    let padded = format!("{digits:0>width$}", width = decimals + 1);
    let split = padded.len() - decimals;
    let (whole, frac) = padded.split_at(split);
    if decimals == 0 {
        whole.to_owned()
    } else {
        format!("{whole}.{frac}")
    }
}

/// `%f` digits of a finite, non-negative value.
pub(in crate::executor) fn fixed_digits(v: f64, decimals: usize) -> String {
    if v == 0.0 {
        return place_point("0", decimals);
    }
    let (digits, exp) = shortest_digits(v);
    let kept = i64::try_from(decimals).unwrap_or(i64::MAX) + i64::from(exp);
    if kept < 0 {
        let half = pow10(-i32::try_from(decimals).unwrap_or(i32::MAX)) * 0.5;
        return place_point(if v >= half { "1" } else { "0" }, decimals);
    }
    let kept = usize::try_from(kept).unwrap_or(0);
    place_point(&scaled_digits(v, &digits, exp, kept), decimals)
}

/// `%e` digits of a finite, non-negative value: the mantissa and the exponent.
pub(in crate::executor) fn exponent_digits(v: f64, decimals: usize) -> (String, i32) {
    if v == 0.0 {
        return (place_point("0", decimals), 0);
    }
    let (digits, exp) = shortest_digits(v);
    let mut scaled = scaled_digits(v, &digits, exp, decimals);
    let carried = scaled.len() > decimals + 1;
    scaled.truncate(decimals + 1);
    (place_point(&scaled, decimals), exp + i32::from(carried))
}

pub(in crate::executor) fn exponent_suffix(exp: i32) -> String {
    let sign = if exp < 0 { '-' } else { '+' };
    format!("{sign}{:02}", exp.unsigned_abs())
}

fn trim_fraction(s: &str) -> &str {
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.')
    } else {
        s
    }
}

/// `%g` digits of a finite, non-negative value. `keep_zeros` is the `#` flag.
pub(super) fn general_digits(v: f64, precision: usize, keep_zeros: bool) -> String {
    let significant = precision.max(1);
    let (mantissa, exp) = exponent_digits(v, significant - 1);
    let limit = i32::try_from(significant).unwrap_or(i32::MAX);
    let shown = |s: &str| {
        if keep_zeros {
            s.to_owned()
        } else {
            trim_fraction(s).to_owned()
        }
    };
    if exp < -4 || exp >= limit {
        return format!("{}e{}", shown(&mantissa), exponent_suffix(exp));
    }
    shown(&fixed_digits(
        v,
        usize::try_from(limit - 1 - exp).unwrap_or(0),
    ))
}

/// Rounds plain decimal digits (no sign, no exponent) half away from zero.
pub(in crate::executor) fn round_decimal(text: &str, decimals: usize) -> String {
    let (whole, frac) = text.split_once('.').unwrap_or((text, ""));
    let kept = format!("{frac:0<decimals$}");
    let (kept, rest) = kept.split_at(decimals);
    let mut digits = format!("{whole}{kept}").into_bytes();
    if rest.as_bytes().first().is_some_and(|b| *b >= b'5') {
        let mut carry = true;
        for d in digits.iter_mut().rev() {
            if *d == b'9' {
                *d = b'0';
            } else {
                *d += 1;
                carry = false;
                break;
            }
        }
        if carry {
            digits.insert(0, b'1');
        }
    }
    place_point(&String::from_utf8(digits).unwrap_or_default(), decimals)
}

/// Inserts `sep` every `size` digits, counting from the right of the whole part.
pub(super) fn group_digits(text: &str, size: usize, sep: char) -> String {
    let end = text
        .find(|c: char| !c.is_ascii_hexdigit())
        .unwrap_or(text.len());
    let (whole, tail) = text.split_at(end);
    let mut out = String::with_capacity(text.len() + whole.len() / size);
    for (idx, ch) in whole.chars().enumerate() {
        if idx > 0 && (whole.len() - idx) % size == 0 {
            out.push(sep);
        }
        out.push(ch);
    }
    let _ = write!(out, "{tail}");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values recorded from `BigQuery`.
    #[test]
    fn fixed_digits_match_bigquery() {
        for (v, decimals, want) in [
            (1234.55, 1, "1234.6"),
            (1.45, 1, "1.5"),
            (0.35, 1, "0.4"),
            (1.005, 2, "1.00"),
            (2.675, 2, "2.67"),
            (0.125, 2, "0.13"),
            (0.125, 0, "0"),
            (0.5, 0, "1"),
            (1e22, 2, "10000000000000000000000.00"),
            (0.1, 20, "0.10000000000000000000"),
            (1.0 / 3.0, 20, "0.33333333333333330000"),
            (99.99, 1, "100.0"),
        ] {
            assert_eq!(fixed_digits(v, decimals), want, "{v} {decimals}");
        }
    }

    #[test]
    fn exponent_digits_match_bigquery() {
        for (v, decimals, want, exp) in [
            (2.25, 1, "2.3", 0),
            (1.45, 1, "1.5", 0),
            (9.9995, 3, "9.999", 0),
            (12_345.678, 6, "1.234568", 4),
            (1e100, 6, "1.000000", 100),
            (1e-300, 6, "1.000000", -300),
            (9.99, 1, "1.0", 1),
        ] {
            assert_eq!(exponent_digits(v, decimals), (want.to_owned(), exp));
        }
        assert_eq!(general_digits(1234.55, 5, false), "1234.6");
        assert_eq!(general_digits(15.0, 0, false), "2e+01");
        assert_eq!(general_digits(1.5, 6, true), "1.50000");
    }

    #[test]
    fn decimal_text_rounds_half_away_and_groups() {
        assert_eq!(round_decimal("1.005", 2), "1.01");
        assert_eq!(round_decimal("99.95", 1), "100.0");
        assert_eq!(round_decimal("7", 2), "7.00");
        assert_eq!(group_digits("1234567.891", 3, ','), "1,234,567.891");
        assert_eq!(group_digits("12d687", 4, ':'), "12:d687");
    }
}
