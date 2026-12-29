//! Renders one `FORMAT` argument for its specifier.

use crate::error::BqResult;
use crate::types::{format_float64, json_to_pretty_text, json_to_text, BqRange, BqValue};

use super::float_digits::{
    exponent_digits, exponent_suffix, fixed_digits, general_digits, group_digits, round_decimal,
};
use super::string_fmt::{output_too_long, FormatSpec};

/// Returns the text and its length in characters, or `None` when the argument is `NULL` and the
/// specifier does not print it.
pub(super) fn format_value_with_spec(
    val: &BqValue,
    spec: FormatSpec,
    remaining_budget: usize,
) -> BqResult<Option<(String, usize)>> {
    if val.is_null() && !matches!(spec.kind, 't' | 'T') {
        return Ok(None);
    }
    let numeric = !matches!(spec.kind, 's' | 't' | 'T' | 'p' | 'P');
    let is_finite = !matches!(val, BqValue::Float64(f) if !f.is_finite());
    if numeric && is_finite && spec.precision.is_some_and(|p| p > remaining_budget) {
        return output_too_long();
    }
    let mut raw = match (spec.kind, val) {
        ('t', _) => format_t_human(val),
        ('T', _) => format_t_literal(val),
        ('p', BqValue::Json(j)) => json_to_text(j),
        ('P', BqValue::Json(j)) => json_to_pretty_text(j),
        (_, BqValue::Int64(n)) => format_int(*n, spec),
        (_, _) if numeric => format_real(val, spec),
        _ => val.to_string(),
    };
    if !numeric {
        if let Some(prec) = spec.precision {
            raw = raw.chars().take(prec).collect();
        }
    }
    let raw_chars = raw.chars().count();
    let width = spec.width.unwrap_or(0);
    if raw_chars.max(width) > remaining_budget {
        return output_too_long();
    }
    if raw_chars >= width {
        return Ok(Some((raw, raw_chars)));
    }
    let pad_len = width - raw_chars;
    let is_int = matches!(val, BqValue::Int64(_));
    let finite = raw.bytes().any(|b| b.is_ascii_digit());
    let zero_fill = numeric
        && finite
        && spec.zero_pad()
        && !spec.left_align()
        && !(is_int && spec.precision.is_some());
    let padded = if spec.left_align() {
        format!("{raw}{}", " ".repeat(pad_len))
    } else if zero_fill {
        let sign_len = usize::from(raw.starts_with(['-', '+', ' ']));
        let (sign, rest) = raw.split_at(sign_len);
        format!("{sign}{}{rest}", "0".repeat(pad_len))
    } else {
        format!("{}{raw}", " ".repeat(pad_len))
    };
    Ok(Some((padded, width)))
}

const fn sign_text(negative: bool, spec: FormatSpec) -> &'static str {
    if negative {
        "-"
    } else if spec.plus_sign() {
        "+"
    } else if spec.space_sign() {
        " "
    } else {
        ""
    }
}

fn format_int(n: i64, spec: FormatSpec) -> String {
    let abs = n.unsigned_abs();
    let digits = match spec.kind {
        'o' => format!("{abs:o}"),
        'x' => format!("{abs:x}"),
        'X' => format!("{abs:X}"),
        _ => abs.to_string(),
    };
    let mut digits = match spec.precision {
        Some(0) if n == 0 => String::new(),
        Some(p) => format!("{digits:0>p$}"),
        None => digits,
    };
    if spec.grouped() {
        digits = match spec.kind {
            'o' => group_digits(&digits, 4, ','),
            'x' | 'X' => group_digits(&digits, 4, ':'),
            _ => group_digits(&digits, 3, ','),
        };
    }
    let prefix = match spec.kind {
        'x' if spec.alt_form() && n != 0 => "0x",
        'X' if spec.alt_form() && n != 0 => "0X",
        'o' if spec.alt_form() && !digits.starts_with('0') => "0",
        _ => "",
    };
    format!("{}{prefix}{digits}", sign_text(n < 0, spec))
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only FLOAT64, NUMERIC and BIGNUMERIC reach the float specifiers"
)]
fn format_real(val: &BqValue, spec: FormatSpec) -> String {
    let text = val.to_string();
    let (value, exact) = match val {
        BqValue::Float64(f) => (*f, None),
        BqValue::Numeric(n) => (n.to_f64(), Some(text.trim_start_matches('-'))),
        BqValue::BigNumeric(n) => (n.to_f64(), Some(text.trim_start_matches('-'))),
        _ => return text,
    };
    let sign = sign_text(value.is_sign_negative() && !value.is_nan(), spec);
    let abs = value.abs();
    let prec = spec.precision.unwrap_or(6);
    let mut body = if abs.is_nan() {
        "nan".to_owned()
    } else if abs.is_infinite() {
        "inf".to_owned()
    } else {
        match spec.kind {
            'f' | 'F' => {
                let fixed =
                    exact.map_or_else(|| fixed_digits(abs, prec), |text| round_decimal(text, prec));
                if prec == 0 && spec.alt_form() {
                    format!("{fixed}.")
                } else {
                    fixed
                }
            }
            'e' | 'E' => {
                let (mantissa, exp) = exponent_digits(abs, prec);
                format!("{mantissa}e{}", exponent_suffix(exp))
            }
            _ => general_digits(abs, prec, spec.alt_form()),
        }
    };
    if spec.grouped() && abs.is_finite() && !body.contains('e') {
        body = group_digits(&body, 3, ',');
    }
    if spec.kind.is_ascii_uppercase() {
        body.make_ascii_uppercase();
    }
    format!("{sign}{body}")
}

/// `FLOAT64` in `%t` and `%T`: integral values keep a `.0`.
fn float_text(v: f64) -> String {
    let text = format_float64(v);
    if v.is_finite() && !text.contains(['.', 'e']) {
        format!("{text}.0")
    } else {
        text
    }
}

fn range_text(range: &BqRange, unbounded: &str) -> String {
    let bound = |v: Option<&BqValue>| v.map_or_else(|| unbounded.to_owned(), format_t_human);
    format!(
        "[{}, {})",
        bound(range.start.as_ref()),
        bound(range.end.as_ref())
    )
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Remaining variants use their canonical Display representation for %t"
)]
fn format_t_human(val: &BqValue) -> String {
    match val {
        BqValue::Float64(f) => float_text(*f),
        BqValue::Bytes(b) => encode_bytes_literal(b, None),
        BqValue::Range(r) => range_text(r, "NULL"),
        BqValue::Array(items) => {
            let parts: Vec<String> = items.iter().map(format_t_human).collect();
            format!("[{}]", parts.join(", "))
        }
        BqValue::Struct(fields) => {
            let parts: Vec<String> = fields.iter().map(|f| format_t_human(&f.value)).collect();
            format!("({})", parts.join(", "))
        }
        other => other.to_string(),
    }
}

fn format_t_literal(val: &BqValue) -> String {
    match val {
        BqValue::Null | BqValue::Bool(_) | BqValue::Int64(_) => val.to_string(),
        BqValue::Float64(f) if f.is_finite() => float_text(*f),
        BqValue::Float64(f) => format!("CAST(\"{}\" AS FLOAT64)", format_float64(*f)),
        BqValue::Numeric(n) => format!("NUMERIC \"{n}\""),
        BqValue::BigNumeric(bn) => format!("BIGNUMERIC \"{bn}\""),
        BqValue::String(s) | BqValue::StringCi(s) => quote_string(s),
        BqValue::Bytes(b) => {
            let quote = literal_quote(b.contains(&b'"'), b.contains(&b'\''));
            format!("b{quote}{}{quote}", encode_bytes_literal(b, Some(quote)))
        }
        BqValue::Date(_) => format!("DATE \"{val}\""),
        BqValue::Datetime(_) => format!("DATETIME \"{val}\""),
        BqValue::Time(_) => format!("TIME \"{val}\""),
        BqValue::Timestamp(_) => format!("TIMESTAMP \"{val}\""),
        BqValue::Interval(iv) => format!("INTERVAL \"{iv}\" YEAR TO SECOND"),
        BqValue::Range(r) => format!(
            "RANGE<{}> \"{}\"",
            r.elem_type.to_bq_type(),
            range_text(r, "UNBOUNDED")
        ),
        BqValue::Geography(g) => format!("ST_GeogFromText({})", quote_string(g)),
        BqValue::Json(j) => format!("JSON {}", quote_string(&json_to_text(j))),
        BqValue::Array(items) => {
            let parts: Vec<String> = items.iter().map(format_t_literal).collect();
            format!("[{}]", parts.join(", "))
        }
        BqValue::Struct(fields) => {
            let parts: Vec<String> = fields.iter().map(|f| format_t_literal(&f.value)).collect();
            let keyword = if parts.len() == 1 { "STRUCT" } else { "" };
            format!("{keyword}({})", parts.join(", "))
        }
    }
}

/// Literals use double quotes, unless the text has double quotes and no single quotes.
const fn literal_quote(has_double: bool, has_single: bool) -> char {
    if has_double && !has_single {
        '\''
    } else {
        '"'
    }
}

fn quote_string(s: &str) -> String {
    use std::fmt::Write as _;
    let quote = literal_quote(s.contains('"'), s.contains('\''));
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_ascii_control() => {
                let _ = write!(out, "\\x{:02x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn encode_bytes_literal(bytes: &[u8], quote: Option<char>) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for &b in bytes {
        let ch = char::from(b);
        if b == b'\\' || Some(ch) == quote {
            out.push('\\');
            out.push(ch);
        } else if (0x20..=0x7e).contains(&b) {
            out.push(ch);
        } else {
            let _ = write!(out, "\\x{b:02x}");
        }
    }
    out
}
