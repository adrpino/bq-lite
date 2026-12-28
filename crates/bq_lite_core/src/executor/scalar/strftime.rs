//! Format elements of `FORMAT_DATE`, `FORMAT_DATETIME`, `FORMAT_TIME` and `FORMAT_TIMESTAMP`.

use std::fmt::Write as _;

use super::strftime_flags::FlaggedElement;
use crate::types::BqTimezone;
use chrono::{DateTime, Datelike as _, NaiveDate, NaiveDateTime, Timelike as _, Utc};

/// What the formatted value has. Elements for the other parts are printed as written.
#[derive(Clone, Copy)]
pub(super) struct FormatParts {
    pub(super) date: bool,
    pub(super) time: bool,
    /// Offset from UTC in seconds, for `TIMESTAMP`.
    pub(super) offset: Option<i32>,
    /// Zone and instant, for `TIMESTAMP`.
    pub(super) zoned: Option<(BqTimezone, DateTime<Utc>)>,
}

impl FormatParts {
    pub(super) fn is_dst(self) -> bool {
        self.zoned.is_some_and(|(zone, ts)| zone.is_dst(ts))
    }
}

pub(super) fn format_elements(fmt: &str, local: NaiveDateTime, parts: FormatParts) -> String {
    let mut out = String::with_capacity(fmt.len() * 2);
    let mut rest = fmt;
    while let Some(at) = rest.find('%') {
        let (before, element) = rest.split_at(at);
        out.push_str(before);
        let len = element_len(element);
        if len <= 2 && has_flags(element) {
            if let Some(flagged) = FlaggedElement::read(element) {
                flagged.write(&mut out, local, parts);
                rest = element.get(flagged.len()..).unwrap_or("");
                continue;
            }
        }
        let (element, tail) = element.split_at(len);
        if !write_element(&mut out, element, local, parts) {
            out.push_str(element);
        }
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// Bytes of the element that starts at the `%` of `text`, including `%E4Y`, `%E*S`, `%E3S`, `%Ez`
/// and `%:z`.
/// Whether something comes between the `%` and the letter.
fn has_flags(element: &str) -> bool {
    let next = element.as_bytes().get(1);
    next.is_some_and(|b| matches!(b, b'E' | b'O') || !b.is_ascii_alphabetic())
}

fn element_len(text: &str) -> usize {
    let bytes = text.as_bytes();
    match (bytes.get(1), bytes.get(2), bytes.get(3)) {
        (Some(b'E' | b':'), Some(b'z'), _) => 3,
        (Some(b'E'), Some(b'4'), Some(b'Y'))
        | (Some(b'E'), Some(b'*' | b'0'..=b'9'), Some(b'S')) => 4,
        _ => 1 + text.chars().nth(1).map_or(0, char::len_utf8),
    }
}

pub(super) fn write_element(
    out: &mut String,
    element: &str,
    local: NaiveDateTime,
    parts: FormatParts,
) -> bool {
    let body = element.get(1..).unwrap_or("");
    match body {
        "%" => out.push('%'),
        "n" => out.push('\n'),
        "t" => out.push('\t'),
        "c" if parts.date && parts.time => {
            out.push_str(&format_elements("%a %b %e %H:%M:%S %Y", local, parts));
        }
        "s" if parts.date && parts.time => {
            let offset = i64::from(parts.offset.unwrap_or(0));
            let _ = write!(out, "{}", local.and_utc().timestamp() - offset);
        }
        _ => {
            return (parts.date && write_date(out, body, local.date()))
                || (parts.time && write_time(out, body, local))
                || parts
                    .offset
                    .is_some_and(|offset| write_offset(out, body, offset));
        }
    }
    true
}

fn write_date(out: &mut String, body: &str, d: NaiveDate) -> bool {
    let week = d.iso_week();
    let written = match body {
        "Y" => write!(out, "{}", d.year()),
        "E4Y" => write!(out, "{:04}", d.year()),
        "C" => write!(out, "{}", d.year() / 100),
        "F" => write!(out, "{}-{}", d.year(), d.format("%m-%d")),
        "Q" => write!(out, "{}", d.month0() / 3 + 1),
        "G" => write!(out, "{}", week.year()),
        "J" => {
            let day = (week.week0() * 7) + d.weekday().num_days_from_monday() + 1;
            write!(out, "{day:03}")
        }
        "h" => write!(out, "{}", d.format("%b")),
        "a" | "A" | "b" | "B" | "d" | "D" | "e" | "g" | "j" | "m" | "u" | "U" | "V" | "w" | "W"
        | "x" | "y" => write!(out, "{}", d.format(&format!("%{body}"))),
        _ => return false,
    };
    written.is_ok()
}

fn write_time(out: &mut String, body: &str, local: NaiveDateTime) -> bool {
    let t = local.time();
    if let Some(digits) = body.strip_prefix('E').and_then(|b| b.strip_suffix('S')) {
        let nanos = format!("{:09}", t.nanosecond() % 1_000_000_000);
        let fraction = digits.parse::<usize>().map_or_else(
            |_| nanos.trim_end_matches('0'),
            |n| nanos.get(..n).unwrap_or(&nanos),
        );
        let dot = if fraction.is_empty() { "" } else { "." };
        return write!(out, "{:02}{dot}{fraction}", t.second()).is_ok();
    }
    let written = match body {
        "X" => write!(out, "{}", t.format("%H:%M:%S")),
        "H" | "I" | "k" | "l" | "M" | "p" | "P" | "r" | "R" | "S" | "T" => {
            write!(out, "{}", t.format(&format!("%{body}")))
        }
        _ => return false,
    };
    written.is_ok()
}

fn write_offset(out: &mut String, body: &str, offset: i32) -> bool {
    let sign = if offset < 0 { '-' } else { '+' };
    let minutes = offset.unsigned_abs() / 60;
    let (hours, minutes) = (minutes / 60, minutes % 60);
    let written = match body {
        "z" => write!(out, "{sign}{hours:02}{minutes:02}"),
        "Ez" | ":z" => write!(out, "{sign}{hours:02}:{minutes:02}"),
        "Z" if offset == 0 => write!(out, "UTC"),
        "Z" if minutes == 0 => write!(out, "UTC{sign}{hours}"),
        "Z" => write!(out, "UTC{sign}{hours:02}{minutes:02}"),
        _ => return false,
    };
    written.is_ok()
}
