use crate::error::{BqError, BqResult};

use super::BqInterval;

const MAX_INTERVAL_MONTHS: i128 = 120_000;
const MAX_INTERVAL_DAYS: i128 = 3_660_000;
const MAX_INTERVAL_MICROS: i128 = 316_224_000_000_000_000;
const MAX_INTERVAL_NANOS: i128 = MAX_INTERVAL_MICROS * 1_000;
const HOUR_NANOS: i128 = 3_600_000_000_000;
const MINUTE_NANOS: i128 = 60_000_000_000;
const SECOND_NANOS: i128 = 1_000_000_000;

/// Validates `GoogleSQL` 10,000-year bounds for an `INTERVAL` value.
#[expect(
    clippy::redundant_pub_crate,
    reason = "Re-exported pub(crate) via types::mod while satisfying unreachable_pub"
)]
pub(crate) fn validate_interval(months: i128, days: i128, nanos: i128) -> BqResult<BqInterval> {
    check_field("months", months, MAX_INTERVAL_MONTHS)?;
    check_field("days", days, MAX_INTERVAL_DAYS)?;
    check_field("nanoseconds", nanos, MAX_INTERVAL_NANOS)?;
    let months = i32::try_from(months).map_err(|_| too_large())?;
    let days = i32::try_from(days).map_err(|_| too_large())?;
    BqInterval::from_time_nanos(months, days, nanos).ok_or_else(too_large)
}

fn check_field(name: &str, value: i128, max: i128) -> BqResult<()> {
    if (-max..=max).contains(&value) {
        return Ok(());
    }
    Err(BqError::semantic(format!(
        "Interval field {name} '{value}' is out of range -{max} to {max}"
    )))
}

#[expect(
    clippy::unnecessary_box_returns,
    reason = "BqResult uses Box<BqError> directly"
)]
fn too_large() -> Box<BqError> {
    BqError::semantic("INTERVAL overflow")
}

/// Constructs a single-unit `INTERVAL` from an `INT64` quantity and upper-case unit name.
#[expect(
    clippy::redundant_pub_crate,
    reason = "Re-exported pub(crate) via types::mod while satisfying unreachable_pub"
)]
pub(crate) fn single_unit_interval(n: i64, upper_unit: &str) -> BqResult<BqInterval> {
    let n128 = i128::from(n);
    match upper_unit {
        "YEAR" => validate_interval(n128 * 12, 0, 0),
        "QUARTER" => validate_interval(n128 * 3, 0, 0),
        "MONTH" => validate_interval(n128, 0, 0),
        "WEEK" => validate_interval(0, n128 * 7, 0),
        "DAY" => validate_interval(0, n128, 0),
        "HOUR" => validate_interval(0, 0, n128 * HOUR_NANOS),
        "MINUTE" => validate_interval(0, 0, n128 * MINUTE_NANOS),
        "SECOND" => validate_interval(0, 0, n128 * SECOND_NANOS),
        "MILLISECOND" => validate_interval(0, 0, n128 * 1_000_000),
        "MICROSECOND" => {
            check_field("microseconds", n128, MAX_INTERVAL_MICROS)?;
            validate_interval(0, 0, n128 * 1_000)
        }
        _ => Err(BqError::query(format!(
            "Unsupported INTERVAL unit '{upper_unit}'"
        ))),
    }
}

/// Parses a `GoogleSQL` single-unit or compound `INTERVAL` string literal.
#[expect(
    clippy::redundant_pub_crate,
    reason = "Re-exported pub(crate) via types::mod while satisfying unreachable_pub"
)]
pub(crate) fn parse_compound_interval(
    raw: &str,
    start_unit: &str,
    end_unit: Option<&str>,
) -> BqResult<BqInterval> {
    let trimmed = raw.trim();
    let su = start_unit.to_ascii_uppercase();
    let eu = end_unit.map(str::to_ascii_uppercase);
    let Some(end) = eu.as_deref() else {
        if su == "SECOND" {
            let nanos = parse_signed_sec_nanos(trimmed, raw)?;
            return validate_interval(0, 0, nanos);
        }
        let n = trimmed.parse::<i64>().map_err(|_| invalid_lit(raw))?;
        return single_unit_interval(n, &su);
    };
    let toks: Vec<&str> = trimmed.split_whitespace().collect();
    let mut months: i128 = 0;
    let mut days: i128 = 0;
    let mut nanos: i128 = 0;
    match (su.as_str(), end, toks.as_slice()) {
        ("YEAR", "MONTH", [ym]) => months = parse_signed_ym(ym, raw)?,
        ("YEAR", "DAY", [ym, d_str]) => {
            months = parse_signed_ym(ym, raw)?;
            days = parse_i128(d_str, raw)?;
        }
        ("YEAR", "HOUR" | "MINUTE" | "SECOND", [ym, d_str, hms]) => {
            months = parse_signed_ym(ym, raw)?;
            days = parse_i128(d_str, raw)?;
            nanos = parse_signed_hms_nanos(hms, "HOUR", end, raw)?;
        }
        ("MONTH", "DAY", [m_str, d_str]) => {
            months = parse_i128(m_str, raw)?;
            days = parse_i128(d_str, raw)?;
        }
        ("MONTH", "HOUR" | "MINUTE" | "SECOND", [m_str, d_str, hms]) => {
            months = parse_i128(m_str, raw)?;
            days = parse_i128(d_str, raw)?;
            nanos = parse_signed_hms_nanos(hms, "HOUR", end, raw)?;
        }
        ("DAY", "HOUR" | "MINUTE" | "SECOND", [d_str, hms]) => {
            days = parse_i128(d_str, raw)?;
            nanos = parse_signed_hms_nanos(hms, "HOUR", end, raw)?;
        }
        ("HOUR", "MINUTE" | "SECOND", [hms]) | ("MINUTE", "SECOND", [hms]) => {
            nanos = parse_signed_hms_nanos(hms, &su, end, raw)?;
        }
        (
            "YEAR" | "MONTH" | "DAY" | "HOUR" | "MINUTE",
            "MONTH" | "DAY" | "HOUR" | "MINUTE" | "SECOND",
            _,
        ) => return Err(invalid_lit(raw)),
        _ => {
            return Err(BqError::query(format!(
                "Unsupported INTERVAL range '{start_unit} TO {end}'"
            )))
        }
    }
    validate_interval(months, days, nanos)
}

/// Parses a `GoogleSQL` `INTERVAL` string supporting canonical SQL and ISO 8601 duration formats.
pub fn parse_interval(raw: &str) -> BqResult<BqInterval> {
    parse_interval_cast(raw)
}

/// Parses `CAST(STRING AS INTERVAL)` supporting canonical SQL and ISO 8601 duration formats.
pub(super) fn parse_interval_cast(raw: &str) -> BqResult<BqInterval> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid_lit(raw));
    }
    let after_sign = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    if after_sign.starts_with(['P', 'p']) {
        return parse_iso8601_interval(trimmed, raw);
    }
    parse_canonical_interval_cast(trimmed, raw)
}

fn parse_canonical_interval_cast(trimmed: &str, raw: &str) -> BqResult<BqInterval> {
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    match parts.as_slice() {
        [ym, d, hms] => {
            let months = parse_signed_ym(ym, raw)?;
            let days = parse_i128(d, raw)?;
            let nanos = parse_signed_hms_nanos(hms, "HOUR", "SECOND", raw)?;
            validate_interval(months, days, nanos)
        }
        [a, b] => {
            if has_inner_hyphen(a) {
                let months = parse_signed_ym(a, raw)?;
                let days = parse_i128(b, raw)?;
                validate_interval(months, days, 0)
            } else if b.contains(':') {
                let days = parse_i128(a, raw)?;
                let nanos = parse_signed_hms_nanos(b, "HOUR", "SECOND", raw)?;
                validate_interval(0, days, nanos)
            } else {
                Err(invalid_lit(raw))
            }
        }
        [single] => {
            if single.contains(':') {
                let colons = single.bytes().filter(|&b| b == b':').count();
                let end = if colons == 1 { "MINUTE" } else { "SECOND" };
                let nanos = parse_signed_hms_nanos(single, "HOUR", end, raw)?;
                validate_interval(0, 0, nanos)
            } else if has_inner_hyphen(single) {
                let months = parse_signed_ym(single, raw)?;
                validate_interval(months, 0, 0)
            } else {
                Err(invalid_lit(raw))
            }
        }
        _ => Err(invalid_lit(raw)),
    }
}

fn parse_iso8601_interval(trimmed: &str, raw: &str) -> BqResult<BqInterval> {
    let (outer_sign, rest) = strip_sign(trimmed);
    let body = rest
        .strip_prefix(['P', 'p'])
        .ok_or_else(|| invalid_lit(raw))?;
    if body.is_empty() {
        let what = "At least one datetime part must be defined in the interval";
        return Err(invalid_part(raw, what));
    }
    let bytes = body.as_bytes();
    let mut i = 0_usize;
    let mut in_time = false;
    let mut months: i128 = 0;
    let mut days: i128 = 0;
    let mut nanos: i128 = 0;

    while i < bytes.len() {
        let b = bytes.get(i).copied().unwrap_or(0);
        if b == b'T' || b == b't' {
            if in_time {
                return Err(invalid_part(raw, "Unexpected duplicate time separator 'T'"));
            }
            in_time = true;
            i += 1;
            continue;
        }
        let part_start = i;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let digit_start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == digit_start {
            let found = body.get(i..).and_then(|rest| rest.chars().next());
            let what = match (found, digit_start > part_start) {
                (None, _) => return Err(invalid_lit(raw)),
                (Some(c), true) => format!("Expected number at '{c}'"),
                (Some(c), false) => format!("Unexpected '{c}'"),
            };
            return Err(invalid_part(raw, &what));
        }
        let mut has_dot = false;
        if bytes.get(i) == Some(&b'.') {
            has_dot = true;
            i += 1;
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
        }
        let num_str = body.get(part_start..i).unwrap_or("");
        let portion = if in_time { "time" } else { "date" };
        let Some(&designator) = bytes.get(i) else {
            let what = format!("Unexpected end of input in the {portion} portion of interval");
            return Err(invalid_part(raw, &what));
        };
        i += 1;
        let des = designator.to_ascii_uppercase();
        check_iso_designator(portion, des, has_dot, raw)?;
        let mut acc = (months, days, nanos);
        apply_iso_part(in_time, des, num_str, raw, &mut acc)?;
        (months, days, nanos) = acc;
    }
    validate_interval(
        months.saturating_mul(outer_sign),
        days.saturating_mul(outer_sign),
        nanos.saturating_mul(outer_sign),
    )
}

fn check_iso_designator(portion: &str, des: u8, has_dot: bool, raw: &str) -> BqResult<()> {
    let is_time = portion == "time";
    let allowed: &[u8] = if is_time { b"HMS" } else { b"YMWD" };
    let letter = char::from(des);
    if !allowed.contains(&des) {
        let what = format!("Unexpected '{letter}' in the {portion} portion of interval");
        return Err(invalid_part(raw, &what));
    }
    if has_dot && des != b'S' {
        let what = format!(
            "Fractional values are only allowed for seconds part 'S', but were used for '{letter}'"
        );
        return Err(invalid_part(raw, &what));
    }
    Ok(())
}

fn apply_iso_part(
    in_time: bool,
    des: u8,
    num_str: &str,
    raw: &str,
    acc: &mut (i128, i128, i128),
) -> BqResult<()> {
    if in_time && des == b'S' {
        acc.2 = acc.2.saturating_add(parse_signed_sec_nanos(num_str, raw)?);
        return Ok(());
    }
    let n = parse_i128(num_str, raw)?;
    match (in_time, des) {
        (false, b'Y') => acc.0 = acc.0.saturating_add(n.saturating_mul(12)),
        (false, b'M') => acc.0 = acc.0.saturating_add(n),
        (false, b'W') => acc.1 = acc.1.saturating_add(n.saturating_mul(7)),
        (false, b'D') => acc.1 = acc.1.saturating_add(n),
        (true, b'H') => acc.2 = acc.2.saturating_add(n.saturating_mul(HOUR_NANOS)),
        (true, b'M') => acc.2 = acc.2.saturating_add(n.saturating_mul(MINUTE_NANOS)),
        _ => return Err(invalid_lit(raw)),
    }
    Ok(())
}

#[expect(
    clippy::unnecessary_box_returns,
    reason = "BqResult uses Box<BqError> directly"
)]
fn invalid_part(raw: &str, what: &str) -> Box<BqError> {
    BqError::semantic(format!("Invalid INTERVAL value '{raw}': {what}"))
}

fn has_inner_hyphen(s: &str) -> bool {
    let rest = s.strip_prefix(['+', '-']).unwrap_or(s);
    rest.contains('-')
}

fn strip_sign(s: &str) -> (i128, &str) {
    s.strip_prefix('-').map_or_else(
        || s.strip_prefix('+').map_or((1, s), |r| (1, r)),
        |r| (-1, r),
    )
}

fn parse_signed_ym(s: &str, raw: &str) -> BqResult<i128> {
    let (sign, body) = strip_sign(s);
    let (y_s, m_s) = body.split_once('-').ok_or_else(|| invalid_lit(raw))?;
    let y = parse_u128_digits(y_s, raw)?;
    let m = parse_u128_digits(m_s, raw)?;
    Ok(sign.saturating_mul(y.saturating_mul(12).saturating_add(m)))
}

fn parse_signed_hms_nanos(s: &str, start: &str, end: &str, raw: &str) -> BqResult<i128> {
    let (sign, body) = strip_sign(s);
    let parts: Vec<&str> = body.split(':').collect();
    let abs_nanos = match (start, end, parts.as_slice()) {
        ("HOUR", "HOUR", [h]) => parse_u128_digits(h, raw)?.saturating_mul(HOUR_NANOS),
        ("HOUR", "MINUTE", [h, m]) => parse_u128_digits(h, raw)?
            .saturating_mul(HOUR_NANOS)
            .saturating_add(parse_u128_digits(m, raw)?.saturating_mul(MINUTE_NANOS)),
        (_, _, [_, .., sec]) if sec.starts_with('.') => return Err(invalid_lit(raw)),
        ("HOUR", "SECOND", [h, m, sec]) => parse_u128_digits(h, raw)?
            .saturating_mul(HOUR_NANOS)
            .saturating_add(parse_u128_digits(m, raw)?.saturating_mul(MINUTE_NANOS))
            .saturating_add(parse_unsigned_sec_nanos(sec, raw)?),
        ("MINUTE", "SECOND", [m, sec]) => parse_u128_digits(m, raw)?
            .saturating_mul(MINUTE_NANOS)
            .saturating_add(parse_unsigned_sec_nanos(sec, raw)?),
        _ => return Err(invalid_lit(raw)),
    };
    Ok(sign.saturating_mul(abs_nanos))
}

fn parse_signed_sec_nanos(s: &str, raw: &str) -> BqResult<i128> {
    let (sign, body) = strip_sign(s);
    let abs_nanos = parse_unsigned_sec_nanos(body, raw)?;
    Ok(sign.saturating_mul(abs_nanos))
}

fn parse_unsigned_sec_nanos(s: &str, raw: &str) -> BqResult<i128> {
    let Some((whole, fraction)) = s.split_once('.') else {
        return Ok(parse_u128_digits(s, raw)?.saturating_mul(SECOND_NANOS));
    };
    let secs = if whole.is_empty() {
        0
    } else {
        parse_u128_digits(whole, raw)?
    };
    if fraction.len() > 9 {
        return Err(invalid_lit(raw));
    }
    parse_u128_digits(fraction, raw)?;
    let nanos = parse_u128_digits(&format!("{fraction:0<9}"), raw)?;
    Ok(secs.saturating_mul(SECOND_NANOS).saturating_add(nanos))
}

fn parse_i128(s: &str, raw: &str) -> BqResult<i128> {
    s.parse::<i128>().map_err(|_| invalid_lit(raw))
}

fn parse_u128_digits(s: &str, raw: &str) -> BqResult<i128> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid_lit(raw));
    }
    s.parse::<i128>().map_err(|_| invalid_lit(raw))
}

#[expect(
    clippy::unnecessary_box_returns,
    reason = "BqResult uses Box<BqError> directly"
)]
fn invalid_lit(raw: &str) -> Box<BqError> {
    BqError::semantic(format!("Invalid INTERVAL value '{raw}'"))
}
