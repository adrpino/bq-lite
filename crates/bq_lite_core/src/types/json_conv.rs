use std::fmt::Write as _;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde_json::{Map, Number, Value as JsonValue};

use crate::error::{BqError, BqResult};

use super::text_fmt::{format_datetime_text, format_time_text};
use super::{BqInterval, BqRange, BqValue};

/// Converts a [`BqValue`] into a [`serde_json::Value`].
/// When `strict` is `true` (`CAST(... AS JSON)`), non-finite `FLOAT64` (`NaN`/`±Infinity`)
/// produces a semantic error (suppressible by `SAFE_CAST`).
/// When `strict` is `false` (`TO_JSON` / `JSON_ARRAY` / `JSON_OBJECT`), non-finite floats
/// serialize as `"NaN"`, `"Infinity"`, or `"-Infinity"`.
#[expect(
    clippy::redundant_pub_crate,
    reason = "Re-exported pub(crate) via types::mod while satisfying unreachable_pub"
)]
pub(crate) fn bq_value_to_json(val: &BqValue, strict: bool) -> BqResult<JsonValue> {
    match val {
        BqValue::Null => Ok(JsonValue::Null),
        BqValue::Bool(b) => Ok(JsonValue::Bool(*b)),
        BqValue::Int64(n) => Ok(JsonValue::Number((*n).into())),
        BqValue::Float64(f) => float_to_json(*f, strict),
        BqValue::Numeric(n) => Ok(decimal_str_to_json(&n.to_string(), n.to_f64())),
        BqValue::BigNumeric(bn) => Ok(decimal_str_to_json(&bn.to_string(), bn.to_f64())),
        BqValue::String(s) | BqValue::StringCi(s) | BqValue::Geography(s) => {
            Ok(JsonValue::String(s.clone()))
        }
        BqValue::Bytes(b) => Ok(JsonValue::String(BASE64.encode(b))),
        BqValue::Date(d) => Ok(JsonValue::String(d.format("%Y-%m-%d").to_string())),
        BqValue::Datetime(dt) => Ok(JsonValue::String(format_datetime_text(*dt, 'T'))),
        BqValue::Time(t) => Ok(JsonValue::String(format_time_text(*t))),
        BqValue::Timestamp(ts) => Ok(JsonValue::String(format!(
            "{}Z",
            format_datetime_text(ts.naive_utc(), 'T')
        ))),
        BqValue::Interval(iv) => Ok(JsonValue::String(format_interval_iso8601(*iv))),
        BqValue::Json(j) => Ok((**j).clone()),
        BqValue::Range(r) => range_to_json(r, strict),
        BqValue::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(bq_value_to_json(item, strict)?);
            }
            Ok(JsonValue::Array(out))
        }
        BqValue::Struct(fields) => {
            let mut map = Map::new();
            for f in fields {
                let k = f.name.clone().unwrap_or_default();
                if !map.contains_key(&k) {
                    map.insert(k, bq_value_to_json(&f.value, strict)?);
                }
            }
            Ok(JsonValue::Object(map))
        }
    }
}

fn range_to_json(r: &BqRange, strict: bool) -> BqResult<JsonValue> {
    let mut map = Map::new();
    let start_j = match &r.start {
        Some(v) => bq_value_to_json(v, strict)?,
        None => JsonValue::Null,
    };
    let end_j = match &r.end {
        Some(v) => bq_value_to_json(v, strict)?,
        None => JsonValue::Null,
    };
    map.insert("start".to_owned(), start_j);
    map.insert("end".to_owned(), end_j);
    Ok(JsonValue::Object(map))
}

fn float_to_json(f: f64, strict: bool) -> BqResult<JsonValue> {
    if !f.is_finite() {
        if strict {
            let label = if f.is_nan() {
                "NaN"
            } else if f.is_sign_positive() {
                "Infinity"
            } else {
                "-Infinity"
            };
            return Err(BqError::semantic(format!(
                "{label} is not a valid JSON number"
            )));
        }
        let s = if f.is_nan() {
            "NaN"
        } else if f.is_sign_positive() {
            "Infinity"
        } else {
            "-Infinity"
        };
        return Ok(JsonValue::String(s.to_owned()));
    }
    Ok(Number::from_f64(f).map_or_else(|| JsonValue::String(f.to_string()), JsonValue::Number))
}

fn decimal_str_to_json(raw: &str, as_f64: f64) -> JsonValue {
    if raw.contains('.') {
        let trimmed = raw.trim_end_matches('0');
        if let Some(int_str) = trimmed.strip_suffix('.') {
            if let Ok(n) = int_str.parse::<i64>() {
                return JsonValue::Number(n.into());
            }
        }
    } else if let Ok(n) = raw.parse::<i64>() {
        return JsonValue::Number(n.into());
    }
    Number::from_f64(as_f64).map_or_else(|| JsonValue::String(raw.to_owned()), JsonValue::Number)
}

fn format_interval_iso8601(iv: BqInterval) -> String {
    let mut out = String::from("P");
    let years = iv.months / 12;
    let months = iv.months % 12;
    if years != 0 {
        let _ = write!(out, "{years}Y");
    }
    if months != 0 {
        let _ = write!(out, "{months}M");
    }
    if iv.days != 0 {
        let _ = write!(out, "{}D", iv.days);
    }
    let time = iv.time_nanos();
    if time != 0 {
        out.push('T');
        let hours = time / 3_600_000_000_000;
        let rem_h = time % 3_600_000_000_000;
        let mins = rem_h / 60_000_000_000;
        let rem_m = rem_h % 60_000_000_000;
        let secs = rem_m / 1_000_000_000;
        let fraction = (rem_m % 1_000_000_000).abs();
        if hours != 0 {
            let _ = write!(out, "{hours}H");
        }
        if mins != 0 {
            let _ = write!(out, "{mins}M");
        }
        if secs != 0 || fraction != 0 {
            if fraction == 0 {
                let _ = write!(out, "{secs}S");
            } else {
                let sign = if rem_m < 0 && secs == 0 { "-" } else { "" };
                let frac_raw = format!("{fraction:09}");
                let frac = frac_raw.trim_end_matches('0');
                let _ = write!(out, "{sign}{secs}.{frac}S");
            }
        }
    }
    if out == "P" {
        out.push_str("0D");
    }
    out
}
