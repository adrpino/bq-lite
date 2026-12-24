//! `CAST(... FORMAT ...)` between `STRING` and date or time types.

use chrono::{DateTime, Datelike as _, NaiveDate, NaiveDateTime, NaiveTime, Timelike as _, Utc};

use crate::error::{BqError, BqResult};
use crate::types::{current_default_tz, validate_bq_date, validate_bq_datetime, BqTimezone};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TemporalFmtKind {
    Date,
    Datetime,
    Time,
    Timestamp,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FmtPartKind {
    Date,
    Time,
    Tz,
    /// Known elements that no type supports.
    Never,
}

impl TemporalFmtKind {
    const fn supports(self, part: FmtPartKind) -> bool {
        match (self, part) {
            (Self::Date, FmtPartKind::Date)
            | (Self::Time, FmtPartKind::Time)
            | (Self::Datetime, FmtPartKind::Date | FmtPartKind::Time)
            | (Self::Timestamp, FmtPartKind::Date | FmtPartKind::Time | FmtPartKind::Tz) => true,
            (_, FmtPartKind::Never)
            | (Self::Date, FmtPartKind::Time | FmtPartKind::Tz)
            | (Self::Time, FmtPartKind::Date | FmtPartKind::Tz)
            | (Self::Datetime, FmtPartKind::Tz) => false,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Date => "DATE",
            Self::Datetime => "DATETIME",
            Self::Time => "TIME",
            Self::Timestamp => "TIMESTAMP",
        }
    }
}

/// Output elements, longest first within each first letter.
const ELEMENTS: &[(&str, FmtPartKind)] = &[
    ("YYYY", FmtPartKind::Date),
    ("YYY", FmtPartKind::Date),
    ("YY", FmtPartKind::Date),
    ("Y", FmtPartKind::Date),
    ("RRRR", FmtPartKind::Date),
    ("RR", FmtPartKind::Date),
    ("MONTH", FmtPartKind::Date),
    ("MON", FmtPartKind::Date),
    ("MM", FmtPartKind::Date),
    ("MI", FmtPartKind::Time),
    ("DAY", FmtPartKind::Date),
    ("DDD", FmtPartKind::Date),
    ("DD", FmtPartKind::Date),
    ("DY", FmtPartKind::Date),
    ("D", FmtPartKind::Date),
    ("HH24", FmtPartKind::Time),
    ("HH12", FmtPartKind::Time),
    ("HH", FmtPartKind::Time),
    ("SSSSS", FmtPartKind::Time),
    ("SS", FmtPartKind::Time),
    ("FF1", FmtPartKind::Time),
    ("FF2", FmtPartKind::Time),
    ("FF3", FmtPartKind::Time),
    ("FF4", FmtPartKind::Time),
    ("FF5", FmtPartKind::Time),
    ("FF6", FmtPartKind::Time),
    ("FF7", FmtPartKind::Time),
    ("FF8", FmtPartKind::Time),
    ("FF9", FmtPartKind::Time),
    ("TZH", FmtPartKind::Tz),
    ("TZM", FmtPartKind::Tz),
    ("AM", FmtPartKind::Time),
    ("PM", FmtPartKind::Time),
    ("A.M.", FmtPartKind::Time),
    ("P.M.", FmtPartKind::Time),
    ("Q", FmtPartKind::Never),
    ("WW", FmtPartKind::Never),
];

/// `CAST(<date or time> AS STRING FORMAT fmt)`. `offset` is the zone's distance from UTC in
/// seconds.
pub(super) fn format_bq_temporal(
    fmt: &str,
    local: NaiveDateTime,
    kind: TemporalFmtKind,
    offset: i64,
) -> BqResult<String> {
    let mut out = String::with_capacity(fmt.len() * 2);
    let mut rest = fmt;
    while let Some(ch) = rest.chars().next() {
        let element = ELEMENTS.iter().find(|(name, _)| {
            rest.get(..name.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(name))
        });
        if let Some((name, part)) = element {
            if !kind.supports(*part) {
                return Err(BqError::semantic(format!(
                    "{} does not support '{name}'",
                    kind.label()
                )));
            }
            let (written, tail) = rest.split_at(name.len());
            out.push_str(&match_case(&element_text(name, local, offset), written));
            rest = tail;
        } else if ch == '"' {
            let quoted = rest.get(1..).unwrap_or("");
            let (text, tail) = quoted.split_once('"').unwrap_or((quoted, ""));
            out.push_str(text);
            rest = tail;
        } else if matches!(ch, '-' | '.' | '/' | ',' | '\'' | ';' | ':') || ch.is_whitespace() {
            out.push(ch);
            rest = rest.get(ch.len_utf8()..).unwrap_or("");
        } else {
            return Err(BqError::semantic(format!(
                "Cannot find matched format element at {}",
                fmt.len() - rest.len()
            )));
        }
    }
    Ok(out)
}

/// The case of the element's first two letters is the case of the output.
fn match_case(text: &str, written: &str) -> String {
    let mut letters = written.chars().filter(char::is_ascii_alphabetic);
    let first_upper = letters.next().is_some_and(|c| c.is_ascii_uppercase());
    let second_upper = letters.next().is_some_and(|c| c.is_ascii_uppercase());
    if !first_upper {
        text.to_ascii_lowercase()
    } else if second_upper || text.len() <= 2 {
        text.to_ascii_uppercase()
    } else {
        text.to_owned()
    }
}

fn element_text(name: &str, local: NaiveDateTime, offset: i64) -> String {
    let year = local.year();
    let nanos = format!("{:09}", local.nanosecond());
    let chrono_element = match name {
        "YYYY" | "RRRR" => return format!("{year:04}"),
        "YYY" => return format!("{:03}", year % 1000),
        "YY" | "RR" => return format!("{:02}", year % 100),
        "Y" => return (year % 10).to_string(),
        "D" => return (local.weekday().num_days_from_sunday() + 1).to_string(),
        "SSSSS" => return format!("{:05}", local.num_seconds_from_midnight()),
        "TZH" => {
            let sign = if offset < 0 { '-' } else { '+' };
            return format!("{sign}{:02}", offset.abs() / 3600);
        }
        "TZM" => return format!("{:02}", offset.abs() / 60 % 60),
        "A.M." | "P.M." if local.hour() < 12 => return "A.M.".to_owned(),
        "A.M." | "P.M." => return "P.M.".to_owned(),
        "MONTH" => "%B",
        "MON" => "%b",
        "MM" => "%m",
        "DAY" => "%A",
        "DY" => "%a",
        "DDD" => "%j",
        "DD" => "%d",
        "HH24" => "%H",
        "HH" | "HH12" => "%I",
        "MI" => "%M",
        "SS" => "%S",
        "AM" | "PM" => "%p",
        _ => {
            let digits = name.trim_start_matches("FF").parse().unwrap_or(0);
            return nanos.get(..digits).unwrap_or("").to_owned();
        }
    };
    local.format(chrono_element).to_string()
}

/// Format element, its `chrono` specifier (empty when it cannot be parsed) and its part.
const PARSE_ELEMENTS: &[(&str, &str, FmtPartKind)] = &[
    ("YYYY", "%Y", FmtPartKind::Date),
    ("RRRR", "%Y", FmtPartKind::Date),
    ("YY", "%y", FmtPartKind::Date),
    ("RR", "%y", FmtPartKind::Date),
    ("MONTH", "%B", FmtPartKind::Date),
    ("MON", "%b", FmtPartKind::Date),
    ("MM", "%m", FmtPartKind::Date),
    ("DDD", "", FmtPartKind::Date),
    ("DD", "%d", FmtPartKind::Date),
    ("DAY", "%A", FmtPartKind::Date),
    ("DY", "%a", FmtPartKind::Date),
    ("HH24", "%H", FmtPartKind::Time),
    ("HH12", "%I", FmtPartKind::Time),
    ("HH", "%I", FmtPartKind::Time),
    ("MI", "%M", FmtPartKind::Time),
    ("SS", "%S", FmtPartKind::Time),
    ("FF6", "%6f", FmtPartKind::Time),
    ("FF3", "%3f", FmtPartKind::Time),
    ("FF", "%.f", FmtPartKind::Time),
    ("TZH:TZM", "%:z", FmtPartKind::Tz),
    ("TZH", "%z", FmtPartKind::Tz),
    ("TZM", "%z", FmtPartKind::Tz),
    ("TZN", "%Z", FmtPartKind::Tz),
    ("AM", "%p", FmtPartKind::Time),
    ("PM", "%p", FmtPartKind::Time),
    ("A.M.", "%p", FmtPartKind::Time),
    ("P.M.", "%p", FmtPartKind::Time),
];

fn translate_bq_format_to_chrono(fmt: &str, kind: TemporalFmtKind) -> BqResult<String> {
    let mut out = String::with_capacity(fmt.len() * 2);
    let upper = fmt.to_ascii_uppercase();
    let bytes = fmt.as_bytes();
    let mut i = 0_usize;
    while i < bytes.len() {
        let rest_upper = upper.get(i..).unwrap_or("");
        if bytes.get(i) == Some(&b'"') {
            i += 1;
            while let Some(&b) = bytes.get(i) {
                if b == b'"' {
                    i += 1;
                    break;
                }
                let ch = fmt.get(i..).and_then(|s| s.chars().next()).unwrap_or(' ');
                if ch == '%' {
                    out.push_str("%%");
                } else {
                    out.push(ch);
                }
                i += ch.len_utf8();
            }
            continue;
        }
        if let Some(&(bq_tok, ch_tok, part_kind)) = PARSE_ELEMENTS
            .iter()
            .find(|&&(t, _, _)| rest_upper.starts_with(t))
        {
            if !kind.supports(part_kind) {
                return Err(BqError::semantic(format!(
                    "{} does not support '{bq_tok}'",
                    kind.label()
                )));
            }
            if ch_tok.is_empty() {
                return Err(BqError::semantic(format!(
                    "Format element '{bq_tok}' is not supported for parsing"
                )));
            }
            out.push_str(ch_tok);
            i += bq_tok.len();
        } else {
            let ch = fmt.get(i..).and_then(|s| s.chars().next()).unwrap_or(' ');
            if ch.is_ascii_alphabetic() {
                return Err(BqError::semantic(format!(
                    "Cannot find matched format element at {i}"
                )));
            }
            if ch == '%' {
                out.push_str("%%");
            } else {
                out.push(ch);
            }
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

fn default_current_month_first_day() -> NaiveDate {
    let today = Utc::now().date_naive();
    today.with_day(1).unwrap_or(today)
}

pub(super) fn parse_bq_date_fmt(s: &str, fmt: &str) -> BqResult<NaiveDate> {
    if fmt.is_empty() && s.is_empty() {
        return Ok(default_current_month_first_day());
    }
    let chrono_fmt = translate_bq_format_to_chrono(fmt, TemporalFmtKind::Date)?;
    NaiveDate::parse_from_str(s.trim(), &chrono_fmt)
        .map_err(|e| BqError::semantic(format!("Failed to cast '{s}' to DATE: {e}")))
        .and_then(validate_bq_date)
}

pub(super) fn parse_bq_datetime_fmt(s: &str, fmt: &str) -> BqResult<NaiveDateTime> {
    if fmt.is_empty() && s.is_empty() {
        return Ok(default_current_month_first_day()
            .and_hms_opt(0, 0, 0)
            .unwrap_or_default());
    }
    let chrono_fmt = translate_bq_format_to_chrono(fmt, TemporalFmtKind::Datetime)?;
    NaiveDateTime::parse_from_str(s.trim(), &chrono_fmt)
        .or_else(|_| {
            NaiveDate::parse_from_str(s.trim(), &chrono_fmt)
                .map(|d| d.and_hms_opt(0, 0, 0).unwrap_or_default())
        })
        .map_err(|e| BqError::semantic(format!("Failed to cast '{s}' to DATETIME: {e}")))
        .and_then(validate_bq_datetime)
}

pub(super) fn parse_bq_time_fmt(s: &str, fmt: &str) -> BqResult<NaiveTime> {
    if fmt.is_empty() && s.is_empty() {
        return Ok(NaiveTime::from_hms_opt(0, 0, 0).unwrap_or_default());
    }
    let chrono_fmt = translate_bq_format_to_chrono(fmt, TemporalFmtKind::Time)?;
    NaiveTime::parse_from_str(s.trim(), &chrono_fmt)
        .map_err(|e| BqError::semantic(format!("Failed to cast '{s}' to TIME: {e}")))
}

pub(super) fn parse_bq_timestamp_fmt(
    s: &str,
    fmt: &str,
    tz: Option<BqTimezone>,
) -> BqResult<DateTime<Utc>> {
    if fmt.is_empty() && s.is_empty() {
        let base = default_current_month_first_day()
            .and_hms_opt(0, 0, 0)
            .unwrap_or_default();
        return tz.unwrap_or_else(current_default_tz).local_to_utc(base);
    }
    let chrono_fmt = translate_bq_format_to_chrono(fmt, TemporalFmtKind::Timestamp)?;
    if let Ok(dt) = DateTime::parse_from_str(s.trim(), &chrono_fmt) {
        return Ok(dt.with_timezone(&Utc));
    }
    let ndt = parse_bq_datetime_fmt(s, fmt)?;
    tz.unwrap_or_else(current_default_tz).local_to_utc(ndt)
}
