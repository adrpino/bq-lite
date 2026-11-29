use std::cmp::Ordering;

use crate::error::{BqError, BqResult};
use crate::types::BqValue;

use super::bytes_fn::{
    eval_bytes_concat, eval_bytes_left_right, eval_bytes_pad, eval_bytes_repeat,
    eval_bytes_replace, eval_bytes_split, eval_bytes_strpos, eval_bytes_substr, eval_bytes_trim,
    eval_reverse, eval_safe_convert_bytes_to_string,
};
use super::string_fmt::{
    eval_format, eval_from_base64, eval_from_hex, eval_to_base64, eval_to_hex,
};
use super::string_instr::{
    eval_chr, eval_initcap, eval_instr, eval_parse_numeric_fn, eval_soundex, eval_split_substr,
    eval_translate,
};

pub(super) const STRING_FUNCTIONS: &[&str] = &[
    "BYTE_LENGTH",
    "CHAR_LENGTH",
    "CHR",
    "CONCAT",
    "ENDS_WITH",
    "FORMAT",
    "FROM_BASE64",
    "FROM_HEX",
    "INITCAP",
    "INSTR",
    "LCASE",
    "LEFT",
    "LENGTH",
    "LOWER",
    "LPAD",
    "LTRIM",
    "PARSE_BIGNUMERIC",
    "PARSE_NUMERIC",
    "REPEAT",
    "REPLACE",
    "REVERSE",
    "RIGHT",
    "RPAD",
    "RTRIM",
    "SAFE_CONVERT_BYTES_TO_STRING",
    "SOUNDEX",
    "SPLIT",
    "SPLIT_SUBSTR",
    "STARTS_WITH",
    "STRPOS",
    "SUBSTR",
    "SUBSTRING",
    "TO_BASE64",
    "TO_HEX",
    "TRANSLATE",
    "TRIM",
    "UCASE",
    "UPPER",
];

pub(super) fn eval_string_fn(name: &str, args: Vec<BqValue>) -> BqResult<Option<BqValue>> {
    match name {
        "CONCAT" => eval_concat_fn(args).map(Some),
        "SUBSTR" | "SUBSTRING" => eval_substr(args).map(Some),
        "LENGTH" | "CHAR_LENGTH" => eval_length(args, false).map(Some),
        "BYTE_LENGTH" => eval_length(args, true).map(Some),
        "LOWER" | "LCASE" => eval_case_change(args, name, true).map(Some),
        "UPPER" | "UCASE" => eval_case_change(args, name, false).map(Some),
        "INITCAP" => eval_initcap(args).map(Some),
        "REVERSE" => eval_reverse(args).map(Some),
        "STRPOS" => eval_strpos(args).map(Some),
        "INSTR" => eval_instr(args).map(Some),
        "CHR" => eval_chr(&args).map(Some),
        "SOUNDEX" => eval_soundex(&args).map(Some),
        "SPLIT" => eval_split(args).map(Some),
        "SPLIT_SUBSTR" => eval_split_substr(&args).map(Some),
        "PARSE_NUMERIC" => eval_parse_numeric_fn(&args, false).map(Some),
        "PARSE_BIGNUMERIC" => eval_parse_numeric_fn(&args, true).map(Some),
        "TRIM" => eval_trim(args, true, true).map(Some),
        "LTRIM" => eval_trim(args, true, false).map(Some),
        "RTRIM" => eval_trim(args, false, true).map(Some),
        "LPAD" => eval_pad(args, true).map(Some),
        "RPAD" => eval_pad(args, false).map(Some),
        "REPLACE" => eval_replace(args).map(Some),
        "TRANSLATE" => eval_translate(args).map(Some),
        "REPEAT" => eval_repeat(args).map(Some),
        "LEFT" => eval_left_right(args, true).map(Some),
        "RIGHT" => eval_left_right(args, false).map(Some),
        "STARTS_WITH" => eval_starts_ends(args, true).map(Some),
        "ENDS_WITH" => eval_starts_ends(args, false).map(Some),
        "FORMAT" => eval_format(args).map(Some),
        "TO_BASE64" => eval_to_base64(args).map(Some),
        "FROM_BASE64" => eval_from_base64(args).map(Some),
        "TO_HEX" => eval_to_hex(args).map(Some),
        "FROM_HEX" => eval_from_hex(args).map(Some),
        "SAFE_CONVERT_BYTES_TO_STRING" => eval_safe_convert_bytes_to_string(&args).map(Some),
        _ => Ok(None),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Remaining scalar BqValue variants format via Display for CONCAT"
)]
fn eval_concat_fn(args: Vec<BqValue>) -> BqResult<BqValue> {
    if args.is_empty() {
        return Err(BqError::query("CONCAT requires at least 1 argument"));
    }
    if args.iter().any(|a| matches!(a, BqValue::Bytes(_))) {
        return eval_bytes_concat(args);
    }
    let mut out = String::new();
    for a in args {
        match a {
            BqValue::Null => return Ok(BqValue::Null),
            BqValue::String(s) => out.push_str(&s),
            BqValue::Array(_) | BqValue::Struct(_) => {
                return Err(BqError::query(format!(
                    "CONCAT expects STRING or BYTES, got {}",
                    a.infer_type()?
                )))
            }
            BqValue::Float64(f) => out.push_str(&format_float_for_concat(f)),
            BqValue::Timestamp(ts) => {
                out.push_str(&crate::types::current_default_tz().format_bq_timestamp_string(ts));
            }
            other => out.push_str(&other.to_string()),
        }
    }
    Ok(BqValue::String(out))
}

fn format_float_for_concat(f: f64) -> String {
    if !f.is_finite() {
        return BqValue::Float64(f).to_string();
    }
    if f.abs() >= 1e15 || (f != 0.0 && f.abs() < 1e-4) {
        let s = format!("{f:e}");
        if let Some((mant, exp)) = s.split_once('e') {
            let exp_n = exp.parse::<i32>().unwrap_or(0);
            return if exp_n >= 0 {
                format!("{mant}e+{exp_n:02}")
            } else {
                format!("{mant}e-{:02}", exp_n.unsigned_abs())
            };
        }
    }
    f.to_string()
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "LOWER/UPPER accept STRING, BYTES, or NULL"
)]
fn eval_case_change(args: Vec<BqValue>, name: &str, lower: bool) -> BqResult<BqValue> {
    let [arg]: [BqValue; 1] = args
        .try_into()
        .map_err(|_| BqError::query(format!("{name} expects 1 argument")))?;
    match arg {
        BqValue::Null => Ok(BqValue::Null),
        BqValue::String(s) => Ok(BqValue::String(if lower {
            s.to_lowercase()
        } else {
            s.to_uppercase()
        })),
        BqValue::Bytes(mut b) => {
            if lower {
                b.make_ascii_lowercase();
            } else {
                b.make_ascii_uppercase();
            }
            Ok(BqValue::Bytes(b))
        }
        other => Err(BqError::query(format!(
            "{name} expects STRING or BYTES, got {}",
            other.infer_type()?
        ))),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "LENGTH expects STRING, BYTES, or NULL"
)]
fn eval_length(args: Vec<BqValue>, byte_len: bool) -> BqResult<BqValue> {
    let [arg]: [BqValue; 1] = args
        .try_into()
        .map_err(|_| BqError::query("LENGTH expects 1 argument"))?;
    match arg {
        BqValue::Null => Ok(BqValue::Null),
        BqValue::String(s) => {
            let len = if byte_len { s.len() } else { s.chars().count() };
            Ok(BqValue::Int64(i64::try_from(len).unwrap_or(i64::MAX)))
        }
        BqValue::Bytes(b) => Ok(BqValue::Int64(i64::try_from(b.len()).unwrap_or(i64::MAX))),
        other => Err(BqError::query(format!(
            "LENGTH expects STRING or BYTES, got {}",
            other.infer_type()?
        ))),
    }
}

fn eval_substr(args: Vec<BqValue>) -> BqResult<BqValue> {
    if args.len() < 2 || args.len() > 3 {
        return Err(BqError::query("SUBSTR expects 2 or 3 arguments"));
    }
    let mut it = args.into_iter();
    let val = it.next().unwrap_or(BqValue::Null);
    let pos_v = it.next().unwrap_or(BqValue::Null);
    let len_v = it.next();
    if val.is_null() || pos_v.is_null() || len_v.as_ref().is_some_and(BqValue::is_null) {
        return Ok(BqValue::Null);
    }
    let BqValue::Int64(pos) = pos_v else {
        return Err(BqError::query("SUBSTR position must be INT64"));
    };
    if let BqValue::Bytes(b) = val {
        return eval_bytes_substr(&b, pos, len_v.as_ref());
    }
    let BqValue::String(s) = val else {
        return Err(BqError::query("SUBSTR expects STRING or BYTES"));
    };
    let chars: Vec<char> = s.chars().collect();
    let total = chars.len();
    let start = match pos.cmp(&0) {
        Ordering::Greater => usize::try_from(pos - 1).unwrap_or(usize::MAX).min(total),
        Ordering::Less => {
            let back = usize::try_from(pos.unsigned_abs()).unwrap_or(usize::MAX);
            total.saturating_sub(back)
        }
        Ordering::Equal => 0,
    };
    let take = match len_v {
        Some(BqValue::Int64(n)) if n < 0 => {
            return Err(BqError::semantic("SUBSTR length cannot be negative"))
        }
        Some(BqValue::Int64(n)) => usize::try_from(n).unwrap_or(usize::MAX),
        Some(_) => return Err(BqError::query("SUBSTR length must be INT64")),
        None => total,
    };
    let end = start.saturating_add(take).min(total);
    let slice: String = chars.get(start..end).unwrap_or(&[]).iter().collect();
    Ok(BqValue::String(slice))
}

fn eval_strpos(args: Vec<BqValue>) -> BqResult<BqValue> {
    let [hay, needle]: [BqValue; 2] = args
        .try_into()
        .map_err(|_| BqError::query("STRPOS expects 2 arguments"))?;
    if hay.is_null() || needle.is_null() {
        return Ok(BqValue::Null);
    }
    if let (BqValue::Bytes(h), BqValue::Bytes(n)) = (&hay, &needle) {
        return Ok(eval_bytes_strpos(h, n));
    }
    let (BqValue::String(h), BqValue::String(n)) = (hay, needle) else {
        return Err(BqError::query("STRPOS expects STRING or BYTES arguments"));
    };
    let pos = h.find(&n).map_or(0, |byte_idx| {
        i64::try_from(h.get(..byte_idx).unwrap_or("").chars().count() + 1).unwrap_or(i64::MAX)
    });
    Ok(BqValue::Int64(pos))
}

fn eval_split(args: Vec<BqValue>) -> BqResult<BqValue> {
    if args.is_empty() || args.len() > 2 {
        return Err(BqError::query("SPLIT expects 1 or 2 arguments"));
    }
    let mut it = args.into_iter();
    let s = it.next().unwrap_or(BqValue::Null);
    let sep = it.next();
    if s.is_null() || sep.as_ref().is_some_and(BqValue::is_null) {
        return Ok(BqValue::Null);
    }
    if let BqValue::Bytes(b) = s {
        return eval_bytes_split(&b, sep);
    }
    let BqValue::String(text) = s else {
        return Err(BqError::query("SPLIT expects STRING or BYTES"));
    };
    let delim = match sep {
        Some(BqValue::String(d)) => d,
        Some(_) => return Err(BqError::query("SPLIT delimiter must be STRING")),
        None => ",".to_owned(),
    };
    let parts = if delim.is_empty() {
        text.chars()
            .map(|c| BqValue::String(c.to_string()))
            .collect()
    } else {
        text.split(&delim)
            .map(|p| BqValue::String(p.to_owned()))
            .collect()
    };
    Ok(BqValue::Array(parts))
}

fn eval_trim(args: Vec<BqValue>, left: bool, right: bool) -> BqResult<BqValue> {
    if args.is_empty() || args.len() > 2 {
        return Err(BqError::query("TRIM expects 1 or 2 arguments"));
    }
    let mut it = args.into_iter();
    let val = it.next().unwrap_or(BqValue::Null);
    let chars_v = it.next();
    if val.is_null() || chars_v.as_ref().is_some_and(BqValue::is_null) {
        return Ok(BqValue::Null);
    }
    if let BqValue::Bytes(b) = val {
        return eval_bytes_trim(&b, chars_v, left, right);
    }
    let BqValue::String(s) = val else {
        return Err(BqError::query("TRIM expects STRING or BYTES"));
    };
    let out = match chars_v {
        Some(BqValue::String(cset)) => {
            let pat: Vec<char> = cset.chars().collect();
            let s1 = if left {
                s.trim_start_matches(pat.as_slice())
            } else {
                &s
            };
            let s2 = if right {
                s1.trim_end_matches(pat.as_slice())
            } else {
                s1
            };
            s2.to_owned()
        }
        Some(_) => return Err(BqError::query("TRIM chars must be STRING")),
        None => match (left, right) {
            (true, true) => s.trim().to_owned(),
            (true, false) => s.trim_start().to_owned(),
            (false, true) => s.trim_end().to_owned(),
            (false, false) => s,
        },
    };
    Ok(BqValue::String(out))
}

fn eval_pad(args: Vec<BqValue>, left: bool) -> BqResult<BqValue> {
    if args.len() < 2 || args.len() > 3 {
        return Err(BqError::query("LPAD/RPAD expects 2 or 3 arguments"));
    }
    let mut it = args.into_iter();
    let v = it.next().unwrap_or(BqValue::Null);
    let len_v = it.next().unwrap_or(BqValue::Null);
    let pad_v = it.next();
    if v.is_null() || len_v.is_null() || pad_v.as_ref().is_some_and(BqValue::is_null) {
        return Ok(BqValue::Null);
    }
    let BqValue::Int64(target) = len_v else {
        return Err(BqError::query("LPAD/RPAD length must be INT64"));
    };
    if let BqValue::Bytes(b) = v {
        return eval_bytes_pad(&b, target, pad_v, left);
    }
    let BqValue::String(s) = v else {
        return Err(BqError::query("LPAD/RPAD expects STRING or BYTES"));
    };
    if target < 0 {
        return Err(BqError::semantic("LPAD/RPAD length cannot be negative"));
    }
    let pad_str = match pad_v {
        Some(BqValue::String(p)) => p,
        Some(_) => return Err(BqError::query("LPAD/RPAD pattern must be STRING")),
        None => " ".to_owned(),
    };
    if pad_str.is_empty() {
        return Err(BqError::semantic("LPAD/RPAD pattern cannot be empty"));
    }
    let target_len = usize::try_from(target).unwrap_or(usize::MAX);
    if target_len > 1_048_576 {
        return Err(BqError::semantic("LPAD/RPAD output size exceeds limit"));
    }
    let cur_chars: Vec<char> = s.chars().collect();
    if cur_chars.len() >= target_len {
        return Ok(BqValue::String(
            cur_chars.into_iter().take(target_len).collect(),
        ));
    }
    let needed = target_len - cur_chars.len();
    let pad_chars: String = pad_str.chars().cycle().take(needed).collect();
    Ok(BqValue::String(if left {
        format!("{pad_chars}{s}")
    } else {
        format!("{s}{pad_chars}")
    }))
}

fn eval_replace(args: Vec<BqValue>) -> BqResult<BqValue> {
    let [s, from, to]: [BqValue; 3] = args
        .try_into()
        .map_err(|_| BqError::query("REPLACE expects 3 arguments"))?;
    if s.is_null() || from.is_null() || to.is_null() {
        return Ok(BqValue::Null);
    }
    if let (BqValue::Bytes(sb), BqValue::Bytes(fb), BqValue::Bytes(tb)) = (&s, &from, &to) {
        return Ok(eval_bytes_replace(sb, fb, tb));
    }
    let (BqValue::String(s), BqValue::String(f), BqValue::String(t)) = (s, from, to) else {
        return Err(BqError::query("REPLACE expects STRING or BYTES arguments"));
    };
    Ok(BqValue::String(s.replace(&f, &t)))
}

fn eval_repeat(args: Vec<BqValue>) -> BqResult<BqValue> {
    const MAX_OUT: usize = 1_048_576;
    let [s, n]: [BqValue; 2] = args
        .try_into()
        .map_err(|_| BqError::query("REPEAT expects 2 arguments"))?;
    if s.is_null() || n.is_null() {
        return Ok(BqValue::Null);
    }
    if let (BqValue::Bytes(b), BqValue::Int64(cnt)) = (&s, &n) {
        return eval_bytes_repeat(b, *cnt);
    }
    let (BqValue::String(text), BqValue::Int64(cnt)) = (s, n) else {
        return Err(BqError::query("REPEAT expects (STRING|BYTES, INT64)"));
    };
    if cnt < 0 {
        return Err(BqError::semantic("REPEAT count cannot be negative"));
    }
    let times = usize::try_from(cnt).unwrap_or(usize::MAX);
    if text.len().saturating_mul(times) > MAX_OUT {
        return Err(BqError::semantic("REPEAT output size exceeds limit"));
    }
    Ok(BqValue::String(text.repeat(times)))
}

fn eval_left_right(args: Vec<BqValue>, is_left: bool) -> BqResult<BqValue> {
    let [s, n]: [BqValue; 2] = args
        .try_into()
        .map_err(|_| BqError::query("LEFT/RIGHT expects 2 arguments"))?;
    if s.is_null() || n.is_null() {
        return Ok(BqValue::Null);
    }
    if let (BqValue::Bytes(b), BqValue::Int64(cnt)) = (&s, &n) {
        return eval_bytes_left_right(b, *cnt, is_left);
    }
    let (BqValue::String(text), BqValue::Int64(cnt)) = (s, n) else {
        return Err(BqError::query("LEFT/RIGHT expects (STRING|BYTES, INT64)"));
    };
    if cnt < 0 {
        return Err(BqError::semantic("LEFT/RIGHT length cannot be negative"));
    }
    let k = usize::try_from(cnt).unwrap_or(usize::MAX);
    let chars: Vec<char> = text.chars().collect();
    let out: String = if is_left {
        chars.into_iter().take(k).collect()
    } else {
        let start = chars.len().saturating_sub(k);
        chars.get(start..).unwrap_or(&[]).iter().collect()
    };
    Ok(BqValue::String(out))
}

fn eval_starts_ends(args: Vec<BqValue>, starts: bool) -> BqResult<BqValue> {
    let [s, pat]: [BqValue; 2] = args
        .try_into()
        .map_err(|_| BqError::query("STARTS_WITH/ENDS_WITH expects 2 arguments"))?;
    if s.is_null() || pat.is_null() {
        return Ok(BqValue::Null);
    }
    if let (BqValue::Bytes(tb), BqValue::Bytes(pb)) = (&s, &pat) {
        return Ok(BqValue::Bool(if starts {
            tb.starts_with(pb)
        } else {
            tb.ends_with(pb)
        }));
    }
    let (BqValue::String(text), BqValue::String(p)) = (s, pat) else {
        return Err(BqError::query(
            "STARTS_WITH/ENDS_WITH expects STRING or BYTES",
        ));
    };
    Ok(BqValue::Bool(if starts {
        text.starts_with(&p)
    } else {
        text.ends_with(&p)
    }))
}
