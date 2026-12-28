use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime};

use crate::error::{BqError, BqResult};
use crate::types::{
    current_default_tz, validate_bq_date, validate_bq_datetime, BqInterval, BqTimezone, BqValue,
};

use super::datetime_calc::{add_interval_to_date, coerce_date_arg};
use super::strftime::{format_elements, FormatParts};
use super::strptime::{parse_elements, Parsed};

pub(super) fn eval_format_dt(name: &str, args: Vec<BqValue>) -> BqResult<BqValue> {
    if args.len() < 2 || args.len() > 3 {
        return Err(BqError::query(format!("{name} expects 2 or 3 arguments")));
    }
    let mut it = args.into_iter();
    let fmt_v = it.next().unwrap_or(BqValue::Null);
    let val = it.next().unwrap_or(BqValue::Null);
    let tz_v = it.next();
    if fmt_v.is_null() || val.is_null() || tz_v.as_ref().is_some_and(BqValue::is_null) {
        return Ok(BqValue::Null);
    }
    let BqValue::String(fmt) = fmt_v else {
        return Err(BqError::query(format!("{name} format must be STRING")));
    };
    let tz = match tz_v {
        Some(BqValue::String(tz_s)) => Some(BqTimezone::parse(&tz_s)?),
        Some(_) => return Err(BqError::query(format!("{name} timezone must be STRING"))),
        None => None,
    };
    let parts = |date, time, offset| FormatParts {
        date,
        time,
        offset,
        zoned: None,
    };
    let (local, parts) = match (name, val) {
        ("FORMAT_DATE", BqValue::Date(d)) => (
            d.and_hms_opt(0, 0, 0).unwrap_or_default(),
            parts(true, false, None),
        ),
        ("FORMAT_DATE" | "FORMAT_DATETIME", BqValue::Datetime(dt)) => (dt, parts(true, true, None)),
        ("FORMAT_TIME", BqValue::Time(t)) => (
            NaiveDateTime::new(NaiveDate::default(), t),
            parts(false, true, None),
        ),
        ("FORMAT_DATETIME" | "FORMAT_TIMESTAMP", BqValue::Timestamp(ts)) => {
            let zone = tz.unwrap_or_else(current_default_tz);
            let local = zone.utc_to_local(ts);
            let offset = (local - ts.naive_utc()).num_seconds();
            let parts = FormatParts {
                zoned: Some((zone, ts)),
                ..parts(true, true, i32::try_from(offset).ok())
            };
            (local, parts)
        }
        _ => return Err(BqError::query(format!("Invalid argument type for {name}"))),
    };
    Ok(BqValue::String(format_elements(&fmt, local, parts)))
}

pub(super) fn eval_parse_dt(name: &str, args: Vec<BqValue>) -> BqResult<BqValue> {
    if args.len() < 2 || args.len() > 3 {
        return Err(BqError::query(format!("{name} expects 2 or 3 arguments")));
    }
    let mut it = args.into_iter();
    let fmt_v = it.next().unwrap_or(BqValue::Null);
    let str_v = it.next().unwrap_or(BqValue::Null);
    let tz_v = it.next();
    if fmt_v.is_null() || str_v.is_null() || tz_v.as_ref().is_some_and(BqValue::is_null) {
        return Ok(BqValue::Null);
    }
    let (BqValue::String(fmt), BqValue::String(s)) = (fmt_v, str_v) else {
        return Err(BqError::query(format!("{name} expects STRING arguments")));
    };
    let tz = match tz_v {
        Some(BqValue::String(tz_s)) => Some(BqTimezone::parse(&tz_s)?),
        Some(_) => return Err(BqError::query(format!("{name} timezone must be STRING"))),
        None => None,
    };
    let type_name = name.trim_start_matches("PARSE_");
    let (local, zone) = match parse_elements(&fmt, &s, type_name)? {
        Parsed::Epoch(ts) => return Ok(BqValue::Timestamp(ts)),
        Parsed::Local(local, zone) => (local, zone),
    };
    match type_name {
        "DATE" => validate_bq_date(local.date()).map(BqValue::Date),
        "DATETIME" => validate_bq_datetime(local).map(BqValue::Datetime),
        "TIME" => Ok(BqValue::Time(local.time())),
        _ => zone
            .or(tz)
            .unwrap_or_else(current_default_tz)
            .local_to_utc(local)
            .map(BqValue::Timestamp),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "TIMESTAMP_* expects INT64 or NULL"
)]
pub(super) fn eval_ts_epoch(args: Vec<BqValue>, mult_micros: i64) -> BqResult<BqValue> {
    let [arg]: [BqValue; 1] = args
        .try_into()
        .map_err(|_| BqError::query("TIMESTAMP_* expects 1 argument"))?;
    match arg {
        BqValue::Null => Ok(BqValue::Null),
        BqValue::Int64(n) => {
            let micros = n
                .checked_mul(mult_micros)
                .ok_or_else(|| BqError::semantic("TIMESTAMP overflow"))?;
            DateTime::from_timestamp_micros(micros)
                .map(BqValue::Timestamp)
                .ok_or_else(|| BqError::semantic("TIMESTAMP out of range"))
        }
        _ => Err(BqError::query("TIMESTAMP_* expects INT64")),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "UNIX_* expects TIMESTAMP or NULL"
)]
pub(super) fn eval_unix_epoch(args: Vec<BqValue>, div_micros: i64) -> BqResult<BqValue> {
    let [arg]: [BqValue; 1] = args
        .try_into()
        .map_err(|_| BqError::query("UNIX_* expects 1 argument"))?;
    if arg.is_null() {
        return Ok(BqValue::Null);
    }
    match super::datetime_calc::coerce_timestamp_arg(arg)? {
        BqValue::Timestamp(ts) => Ok(BqValue::Int64(ts.timestamp_micros().div_euclid(div_micros))),
        _ => Err(BqError::query("UNIX_* expects TIMESTAMP")),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "UNIX_DATE expects DATE or NULL"
)]
pub(super) fn eval_unix_date(args: Vec<BqValue>) -> BqResult<BqValue> {
    let [arg]: [BqValue; 1] = args
        .try_into()
        .map_err(|_| BqError::query("UNIX_DATE expects 1 argument"))?;
    if arg.is_null() {
        return Ok(BqValue::Null);
    }
    let coerced = coerce_date_arg(arg)?;
    match coerced {
        BqValue::Date(d) => {
            let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap_or(d);
            Ok(BqValue::Int64((d - epoch).num_days()))
        }
        _ => Err(BqError::query("UNIX_DATE expects DATE")),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "DATE_FROM_UNIX_DATE expects INT64 or NULL"
)]
pub(super) fn eval_date_from_unix(args: Vec<BqValue>) -> BqResult<BqValue> {
    let [arg]: [BqValue; 1] = args
        .try_into()
        .map_err(|_| BqError::query("DATE_FROM_UNIX_DATE expects 1 argument"))?;
    match arg {
        BqValue::Null => Ok(BqValue::Null),
        BqValue::Int64(days) => {
            let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap_or_default();
            epoch
                .checked_add_signed(Duration::days(days))
                .and_then(|d| validate_bq_date(d).ok())
                .map(BqValue::Date)
                .ok_or_else(|| BqError::semantic("DATE_FROM_UNIX_DATE out of range"))
        }
        _ => Err(BqError::query("DATE_FROM_UNIX_DATE expects INT64")),
    }
}

pub(super) fn eval_generate_date_array(args: Vec<BqValue>) -> BqResult<BqValue> {
    if args.len() < 2 || args.len() > 3 {
        return Err(BqError::query(
            "GENERATE_DATE_ARRAY expects 2 or 3 arguments",
        ));
    }
    let mut it = args.into_iter();
    let start_v = it.next().unwrap_or(BqValue::Null);
    let end_v = it.next().unwrap_or(BqValue::Null);
    let step_v = it.next();
    if start_v.is_null() || end_v.is_null() || step_v.as_ref().is_some_and(BqValue::is_null) {
        return Ok(BqValue::Null);
    }
    let (start_v, end_v) = (coerce_date_arg(start_v)?, coerce_date_arg(end_v)?);
    let (BqValue::Date(start), BqValue::Date(end)) = (start_v, end_v) else {
        return Err(BqError::query("GENERATE_DATE_ARRAY expects DATE bounds"));
    };
    let step = match step_v {
        Some(BqValue::Interval(iv)) => iv,
        None => BqInterval::new(0, 1, 0),
        _ => return Err(BqError::query("GENERATE_DATE_ARRAY step must be INTERVAL")),
    };
    if step.months == 0 && step.days == 0 {
        return Err(BqError::semantic("GENERATE_DATE_ARRAY step cannot be zero"));
    }
    let forward = step.months > 0 || (step.months == 0 && step.days > 0);
    let mut out = Vec::new();
    let mut cur = start;
    while if forward { cur <= end } else { cur >= end } {
        if out.len() >= super::array_util::MAX_GENERATED_ARRAY_LEN {
            return Err(BqError::semantic(format!(
                "GENERATE_DATE_ARRAY result exceeds maximum length of {} elements",
                super::array_util::MAX_GENERATED_ARRAY_LEN
            )));
        }
        out.push(BqValue::Date(cur));
        cur = add_interval_to_date(cur, step, true)?;
    }
    Ok(BqValue::Array(out))
}
