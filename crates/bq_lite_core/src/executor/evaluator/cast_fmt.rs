use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use chrono::{NaiveDate, NaiveDateTime};

use crate::ast::DataTypeAst;
use crate::error::{BqError, BqResult};
use crate::executor::scalar::{decode_base32, encode_base32};
use crate::types::coercion::cast_value;
use crate::types::{current_default_tz, BqTimezone, BqType, BqValue};

use super::cast_temporal::{
    format_bq_temporal, parse_bq_date_fmt, parse_bq_datetime_fmt, parse_bq_time_fmt,
    parse_bq_timestamp_fmt, TemporalFmtKind,
};

/// Evaluates `CAST(val AS ty [FORMAT fmt [AT TIME ZONE tz]])` with type parameter validation.
pub(super) fn eval_cast_with_format(
    val: BqValue,
    ast_ty: &DataTypeAst,
    fmt_opt: Option<BqValue>,
    tz_opt: Option<BqValue>,
) -> BqResult<BqValue> {
    if let Some(ref f) = fmt_opt {
        if f.is_null() {
            return Ok(BqValue::Null);
        }
    }
    if let Some(ref tz) = tz_opt {
        if tz.is_null() {
            return Ok(BqValue::Null);
        }
    }
    let fmt_str = match fmt_opt {
        Some(BqValue::String(s)) => Some(s),
        Some(_) => return Err(BqError::query("CAST FORMAT expression must be STRING")),
        None => None,
    };
    let tz = match tz_opt {
        Some(BqValue::String(s)) => Some(BqTimezone::parse(&s)?),
        Some(_) => {
            return Err(BqError::query(
                "CAST AT TIME ZONE expression must be STRING",
            ))
        }
        None => None,
    };
    if val.is_null() {
        return Ok(BqValue::Null);
    }
    let target = ast_ty.to_bq_type()?;
    let result = if let Some(fmt) = fmt_str {
        cast_with_format_impl(&val, &target, &fmt, tz)?
    } else {
        cast_value(val, &target)?
    };
    super::literals::apply_type_params(result, ast_ty)
}

fn cast_with_format_impl(
    val: &BqValue,
    target: &BqType,
    fmt: &str,
    tz: Option<BqTimezone>,
) -> BqResult<BqValue> {
    match (val, target) {
        (BqValue::Bytes(bytes), BqType::String) => format_bytes_to_string(bytes, fmt),
        (BqValue::String(s), BqType::Bytes) => parse_string_to_bytes(s, fmt),
        (BqValue::Date(d), BqType::String) => Ok(BqValue::String(format_bq_temporal(
            fmt,
            d.and_hms_opt(0, 0, 0).unwrap_or_default(),
            TemporalFmtKind::Date,
            0,
        )?)),
        (BqValue::Datetime(dt), BqType::String) => Ok(BqValue::String(format_bq_temporal(
            fmt,
            *dt,
            TemporalFmtKind::Datetime,
            0,
        )?)),
        (BqValue::Time(t), BqType::String) => {
            let d = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap_or_default();
            Ok(BqValue::String(format_bq_temporal(
                fmt,
                NaiveDateTime::new(d, *t),
                TemporalFmtKind::Time,
                0,
            )?))
        }
        (BqValue::Timestamp(ts), BqType::String) => {
            let zone = tz.unwrap_or_else(current_default_tz);
            let local = zone.utc_to_local(*ts);
            Ok(BqValue::String(format_bq_temporal(
                fmt,
                local,
                TemporalFmtKind::Timestamp,
                (local - ts.naive_utc()).num_seconds(),
            )?))
        }
        (BqValue::String(s), BqType::Date) => parse_bq_date_fmt(s, fmt).map(BqValue::Date),
        (BqValue::String(s), BqType::Datetime) => {
            parse_bq_datetime_fmt(s, fmt).map(BqValue::Datetime)
        }
        (BqValue::String(s), BqType::Time) => parse_bq_time_fmt(s, fmt).map(BqValue::Time),
        (BqValue::String(s), BqType::Timestamp) => {
            parse_bq_timestamp_fmt(s, fmt, tz).map(BqValue::Timestamp)
        }
        (_, BqType::String) => super::number_format::format_number(val, fmt),
        _ => Err(BqError::query(format!(
            "FORMAT is not allowed for cast from {} to {target}",
            val.infer_type()?
        ))),
    }
}

fn format_bytes_to_string(bytes: &[u8], fmt: &str) -> BqResult<BqValue> {
    use std::fmt::Write as _;
    match fmt.to_ascii_lowercase().as_str() {
        "base2" => {
            let mut out = String::with_capacity(bytes.len() * 8);
            for &b in bytes {
                let _ = write!(out, "{b:08b}");
            }
            Ok(BqValue::String(out))
        }
        "base8" => Ok(BqValue::String(encode_octal_bytes(bytes))),
        "base16" | "hex" => {
            let mut out = String::with_capacity(bytes.len() * 2);
            for &b in bytes {
                let _ = write!(out, "{b:02x}");
            }
            Ok(BqValue::String(out))
        }
        "base32" => Ok(BqValue::String(encode_base32(bytes))),
        "base64" => Ok(BqValue::String(BASE64.encode(bytes))),
        "base64m" => {
            let raw = BASE64.encode(bytes);
            let mut out = String::with_capacity(raw.len() + raw.len() / 76);
            for (idx, chunk) in raw.as_bytes().chunks(76).enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                if let Ok(s) = std::str::from_utf8(chunk) {
                    out.push_str(s);
                }
            }
            Ok(BqValue::String(out))
        }
        "ascii" => {
            if !bytes.iter().all(u8::is_ascii) {
                return Err(BqError::semantic("Failed to decode invalid ASCII string"));
            }
            String::from_utf8(bytes.to_vec())
                .map(BqValue::String)
                .map_err(|_| BqError::semantic("Failed to decode invalid ASCII string"))
        }
        "utf8" | "utf-8" => String::from_utf8(bytes.to_vec())
            .map(BqValue::String)
            .map_err(|_| BqError::semantic("Invalid UTF-8 bytes")),
        _ => Err(BqError::semantic(format!(
            "Unsupported BYTES format '{fmt}'"
        ))),
    }
}

fn parse_string_to_bytes(s: &str, fmt: &str) -> BqResult<BqValue> {
    match fmt.to_ascii_lowercase().as_str() {
        "base2" => decode_base2(s).map(BqValue::Bytes),
        "base8" => decode_octal_bytes(s).map(BqValue::Bytes),
        "base16" | "hex" => decode_hex(s).map(BqValue::Bytes),
        "base32" => decode_base32(s).map(BqValue::Bytes),
        "base64" => BASE64
            .decode(s)
            .map(BqValue::Bytes)
            .map_err(|_| BqError::semantic("Invalid BASE64 input")),
        "base64m" => {
            let stripped: String = s.chars().filter(|c| !c.is_ascii_whitespace()).collect();
            BASE64
                .decode(&stripped)
                .map(BqValue::Bytes)
                .map_err(|_| BqError::semantic("Invalid BASE64M input"))
        }
        "ascii" => {
            if !s.is_ascii() {
                return Err(BqError::semantic("Failed to decode invalid ASCII string"));
            }
            Ok(BqValue::Bytes(s.as_bytes().to_vec()))
        }
        "utf8" | "utf-8" => Ok(BqValue::Bytes(s.as_bytes().to_vec())),
        _ => Err(BqError::semantic(format!(
            "Unsupported BYTES format '{fmt}'"
        ))),
    }
}

fn encode_octal_bytes(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let total_bits = bytes.len() * 8;
    let rem = total_bits % 3;
    let pad = if rem == 0 { 0 } else { 3 - rem };
    let mut out = String::new();
    let mut acc = 0_u32;
    let mut bits = pad;
    for &b in bytes {
        acc = (acc << 8) | u32::from(b);
        bits += 8;
        while bits >= 3 {
            bits -= 3;
            let digit = (acc >> bits) & 0x7;
            out.push(char::from(b'0' + u8::try_from(digit).unwrap_or(0)));
        }
    }
    out
}

fn decode_octal_bytes(s: &str) -> BqResult<Vec<u8>> {
    if s.is_empty() {
        return Ok(Vec::new());
    }
    if !s.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return Err(BqError::semantic("Invalid BASE8 input"));
    }
    let total_bits = s.len() * 3;
    let byte_count = total_bits / 8;
    let extra_bits = total_bits % 8;
    let mut bits_vec = Vec::with_capacity(total_bits);
    for b in s.bytes() {
        let d = b - b'0';
        bits_vec.push((d >> 2) & 1);
        bits_vec.push((d >> 1) & 1);
        bits_vec.push(d & 1);
    }
    if bits_vec.iter().take(extra_bits).any(|&bit| bit != 0) {
        return Err(BqError::semantic("Invalid BASE8 padding bits"));
    }
    let mut out = Vec::with_capacity(byte_count);
    for chunk in bits_vec.get(extra_bits..).unwrap_or(&[]).chunks_exact(8) {
        let mut byte = 0_u8;
        for &bit in chunk {
            byte = (byte << 1) | bit;
        }
        out.push(byte);
    }
    Ok(out)
}

fn decode_base2(s: &str) -> BqResult<Vec<u8>> {
    if s.len() % 8 != 0 || !s.bytes().all(|b| b == b'0' || b == b'1') {
        return Err(BqError::semantic("Invalid BASE2 input"));
    }
    let mut out = Vec::with_capacity(s.len() / 8);
    for chunk in s.as_bytes().chunks_exact(8) {
        let mut byte = 0_u8;
        for &b in chunk {
            byte = (byte << 1) | u8::from(b == b'1');
        }
        out.push(byte);
    }
    Ok(out)
}

fn decode_hex(s: &str) -> BqResult<Vec<u8>> {
    if s.len() % 2 != 0 {
        return Err(BqError::semantic("Invalid HEX input"));
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for chunk in s.as_bytes().chunks_exact(2) {
        let hi = hex_nibble(chunk.first().copied().unwrap_or(0))?;
        let lo = hex_nibble(chunk.get(1).copied().unwrap_or(0))?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> BqResult<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(BqError::semantic("Invalid HEX digit")),
    }
}
