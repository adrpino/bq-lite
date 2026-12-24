//! `BigQuery` text renderings of `FLOAT64`, `JSON`, `DATETIME` and `TIME` values.
#![expect(
    clippy::redundant_pub_crate,
    reason = "Re-exported pub(crate) via types::mod while satisfying unreachable_pub"
)]

use chrono::{NaiveDateTime, NaiveTime, Timelike as _};
use serde_json::ser::Formatter;
use serde_json::Value as JsonValue;

/// Fractional seconds: none, three or six digits, whichever is the shortest exact one.
fn fraction_text(nanos: u32) -> String {
    let micros = nanos / 1000;
    if micros == 0 {
        String::new()
    } else if micros % 1000 == 0 {
        format!(".{:03}", micros / 1000)
    } else {
        format!(".{micros:06}")
    }
}

#[must_use]
pub(crate) fn format_time_text(t: NaiveTime) -> String {
    format!("{}{}", t.format("%H:%M:%S"), fraction_text(t.nanosecond()))
}

#[must_use]
pub(crate) fn format_datetime_text(dt: NaiveDateTime, separator: char) -> String {
    format!(
        "{}{separator}{}",
        dt.format("%Y-%m-%d"),
        format_time_text(dt.time())
    )
}

/// C `%e`: `prec` fractional digits and an exponent of at least two digits.
fn format_exponent(v: f64, prec: usize) -> String {
    let raw = format!("{v:.prec$e}");
    let (mantissa, exp) = raw.split_once('e').unwrap_or((raw.as_str(), "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let sign = if exp < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{:02}", exp.unsigned_abs())
}

fn trim_fraction(s: &str) -> &str {
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.')
    } else {
        s
    }
}

/// C `%g`: `prec` significant digits, scientific below `1e-4` or from `10^prec`.
fn format_general(v: f64, prec: usize) -> String {
    let digits = prec.max(1);
    let sci = format_exponent(v, digits - 1);
    let (mantissa, exp_str) = sci.split_once('e').unwrap_or((sci.as_str(), "+00"));
    let exp: i64 = exp_str.parse().unwrap_or(0);
    let limit = i64::try_from(digits).unwrap_or(i64::MAX);
    if exp < -4 || exp >= limit {
        return format!("{}e{exp_str}", trim_fraction(mantissa));
    }
    let decimals = usize::try_from(limit - 1 - exp).unwrap_or(0);
    trim_fraction(&format!("{v:.decimals$}")).to_owned()
}

/// `FLOAT64` as `FORMAT`, `TO_JSON_STRING` and `CAST` print it: 15 significant digits, or 17 when
/// 15 do not round-trip. Keeps the sign of `-0.0`.
#[must_use]
pub(crate) fn format_float64(v: f64) -> String {
    if v.is_nan() {
        return "nan".to_owned();
    }
    if v.is_infinite() {
        return if v > 0.0 { "inf" } else { "-inf" }.to_owned();
    }
    let short = format_general(v, 15);
    if short
        .parse::<f64>()
        .is_ok_and(|back| back.to_bits() == v.to_bits())
    {
        short
    } else {
        format_general(v, 17)
    }
}

/// `FLOAT64` inside a `JSON` value: shortest digits, always with `.0` or an exponent.
fn format_json_float(v: f64) -> String {
    let raw = format!("{v:e}");
    let (mantissa, exp) = raw.split_once('e').unwrap_or((raw.as_str(), "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if v != 0.0 && !(-4..15).contains(&exp) {
        let sign = if exp < 0 { '-' } else { '+' };
        return format!("{mantissa}e{sign}{:02}", exp.unsigned_abs());
    }
    let fixed = v.to_string();
    if fixed.contains('.') {
        fixed
    } else {
        format!("{fixed}.0")
    }
}

struct BqJsonFormatter;

impl Formatter for BqJsonFormatter {
    fn write_f64<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        value: f64,
    ) -> std::io::Result<()> {
        writer.write_all(format_json_float(value).as_bytes())
    }
}

fn serialize_with<F: Formatter>(json: &JsonValue, formatter: F) -> String {
    let mut out = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut out, formatter);
    // Writing a `Value` into a `Vec` cannot fail.
    let _ = serde::Serialize::serialize(json, &mut ser);
    String::from_utf8(out).unwrap_or_default()
}

/// Compact text of a `JSON` value, with `BigQuery`'s number format (`1.0`, `1e+20`, `1e-05`).
#[must_use]
pub(crate) fn json_to_text(json: &JsonValue) -> String {
    serialize_with(json, BqJsonFormatter)
}

/// Like [`json_to_text`], one member per line with two-space indentation.
#[must_use]
pub(crate) fn json_to_pretty_text(json: &JsonValue) -> String {
    let mut out = String::new();
    write_pretty(json, 0, &mut out);
    out
}

fn push_line(out: &mut String, depth: usize) {
    out.push('\n');
    out.extend(std::iter::repeat_n(' ', depth * 2));
}

fn write_pretty(json: &JsonValue, depth: usize, out: &mut String) {
    match json {
        JsonValue::Array(items) if !items.is_empty() => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                push_line(out, depth + 1);
                write_pretty(item, depth + 1, out);
            }
            push_line(out, depth);
            out.push(']');
        }
        JsonValue::Object(map) if !map.is_empty() => {
            out.push('{');
            for (idx, (key, item)) in map.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                push_line(out, depth + 1);
                out.push_str(&json_to_text(&JsonValue::String(key.clone())));
                out.push_str(": ");
                write_pretty(item, depth + 1, out);
            }
            push_line(out, depth);
            out.push('}');
        }
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_) => out.push_str(&json_to_text(json)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float64_text_matches_bigquery() {
        for (v, want) in [
            (1e14, "100000000000000"),
            (1_234_567_890_123_456.0, "1234567890123456"),
            (1.5e15, "1.5e+15"),
            (0.0001, "0.0001"),
            (0.000_01, "1e-05"),
            (0.1 + 0.2, "0.30000000000000004"),
            (1.0 / 3.0, "0.33333333333333331"),
            (5e-324, "4.94065645841247e-324"),
            (f64::MAX, "1.7976931348623157e+308"),
            (-0.0, "-0"),
            (f64::NAN, "nan"),
            (f64::NEG_INFINITY, "-inf"),
        ] {
            assert_eq!(format_float64(v), want);
        }
    }

    #[test]
    fn json_text_matches_bigquery() {
        for (v, want) in [
            (1.0, "1.0"),
            (100.0, "100.0"),
            (1e15, "1e+15"),
            (1e20, "1e+20"),
            (0.000_01, "1e-05"),
            (-0.0, "-0.0"),
            (1.234_567_890_123_456_8e29, "1.2345678901234568e+29"),
        ] {
            assert_eq!(json_to_text(&serde_json::json!(v)), want);
        }
    }
}
