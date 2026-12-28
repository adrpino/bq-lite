//! Reads text with the format elements of `CAST(<text> AS <date or time> FORMAT ...)`.

use std::cell::RefCell;
use std::rc::Rc;

use chrono::{Datelike as _, NaiveDate, NaiveTime};

use super::cast_temporal::{default_current_month_first_day, TemporalFmtKind};
use crate::error::{BqError, BqResult};
use crate::types::validate_bq_date;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Category {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
    Meridian,
    TimeZone,
}

impl Category {
    const fn label(self) -> &'static str {
        match self {
            Self::Year => "YEAR",
            Self::Month => "MONTH",
            Self::Day => "DAY",
            Self::Hour => "HOUR",
            Self::Minute => "MINUTE",
            Self::Second => "SECOND",
            Self::Meridian => "MERIDIAN_INDICATOR",
            Self::TimeZone => "TIME_ZONE",
        }
    }

    const fn is_date(self) -> bool {
        matches!(self, Self::Year | Self::Month | Self::Day)
    }

    fn is_allowed(self, kind: TemporalFmtKind) -> bool {
        match kind {
            TemporalFmtKind::Date => self.is_date(),
            TemporalFmtKind::Time => !self.is_date() && self != Self::TimeZone,
            TemporalFmtKind::Datetime => self != Self::TimeZone,
            TemporalFmtKind::Timestamp => true,
        }
    }
}

/// Longest first within each first letter.
const ELEMENTS: &[(&str, Category)] = &[
    ("YYYY", Category::Year),
    ("YYY", Category::Year),
    ("YY", Category::Year),
    ("Y", Category::Year),
    ("RRRR", Category::Year),
    ("RR", Category::Year),
    ("MONTH", Category::Month),
    ("MON", Category::Month),
    ("MM", Category::Month),
    ("MI", Category::Minute),
    ("DDD", Category::Day),
    ("DD", Category::Day),
    ("DAY", Category::Day),
    ("DY", Category::Day),
    ("HH24", Category::Hour),
    ("HH12", Category::Hour),
    ("HH", Category::Hour),
    ("SSSSS", Category::Second),
    ("SS", Category::Second),
    ("FF1", Category::Second),
    ("FF2", Category::Second),
    ("FF3", Category::Second),
    ("FF4", Category::Second),
    ("FF5", Category::Second),
    ("FF6", Category::Second),
    ("FF7", Category::Second),
    ("FF8", Category::Second),
    ("FF9", Category::Second),
    ("A.M.", Category::Meridian),
    ("P.M.", Category::Meridian),
    ("AM", Category::Meridian),
    ("PM", Category::Meridian),
    ("TZH", Category::TimeZone),
    ("TZM", Category::TimeZone),
];

const UNSUPPORTED: &[&str] = &["YYY", "Y", "DDD", "AM", "PM"];
const MONTHS: [&str; 12] = [
    "JANUARY",
    "FEBRUARY",
    "MARCH",
    "APRIL",
    "MAY",
    "JUNE",
    "JULY",
    "AUGUST",
    "SEPTEMBER",
    "OCTOBER",
    "NOVEMBER",
    "DECEMBER",
];
const WEEKDAYS: [&str; 7] = [
    "MONDAY",
    "TUESDAY",
    "WEDNESDAY",
    "THURSDAY",
    "FRIDAY",
    "SATURDAY",
    "SUNDAY",
];

enum Piece {
    Element(&'static str, Category),
    Text(char),
}

/// The parts that the text gives.
#[derive(Debug, Default)]
pub(super) struct Fields {
    year: Option<i32>,
    month: Option<u32>,
    day: Option<u32>,
    hour: u32,
    minute: u32,
    second: u32,
    nanos: u32,
    is_afternoon: Option<bool>,
    seconds_of_day: Option<u32>,
    zone_hours: Option<(i64, i64)>,
    zone_minutes: i64,
}

impl Fields {
    /// Missing years and months are the current ones, and a missing day is the first one.
    pub(super) fn date(&self) -> BqResult<NaiveDate> {
        let (year, month) = if let (Some(year), Some(month)) = (self.year, self.month) {
            (year, month)
        } else {
            let base = default_current_month_first_day();
            (
                self.year.unwrap_or_else(|| base.year()),
                self.month.unwrap_or_else(|| base.month()),
            )
        };
        NaiveDate::from_ymd_opt(year, month, self.day.unwrap_or(1))
            .ok_or_else(|| BqError::semantic("Invalid result from year, month, day"))
            .and_then(validate_bq_date)
    }

    pub(super) fn time(&self) -> BqResult<NaiveTime> {
        let seconds = self.seconds_of_day.unwrap_or_else(|| {
            let hour = self.is_afternoon.map_or(self.hour, |is_afternoon| {
                self.hour % 12 + if is_afternoon { 12 } else { 0 }
            });
            hour * 3600 + self.minute * 60 + self.second
        });
        NaiveTime::from_num_seconds_from_midnight_opt(seconds, self.nanos)
            .ok_or_else(|| BqError::semantic("Invalid time in timestamp string"))
    }

    pub(super) fn offset_seconds(&self) -> Option<i64> {
        self.zone_hours
            .map(|(sign, hours)| sign * (hours * 3600 + self.zone_minutes * 60))
    }

    /// Reads one element at the start of `rest` and returns its length.
    fn read(&mut self, name: &str, rest: &str) -> Option<usize> {
        let digits = |max: usize| {
            let len = rest
                .bytes()
                .take(max)
                .take_while(u8::is_ascii_digit)
                .count();
            Some((rest.get(..len)?.parse::<u32>().ok()?, len))
        };
        let in_range = |max: usize, low: u32, high: u32| {
            digits(max).filter(|(value, _)| (low..=high).contains(value))
        };
        match name {
            "YYYY" | "RRRR" => {
                let (year, len) = digits(4)?;
                self.year = i32::try_from(year).ok();
                Some(len)
            }
            "YY" | "RR" => {
                let (year, len) = digits(2)?;
                let century = if year < 70 { 2000 } else { 1900 };
                self.year = i32::try_from(century + year).ok();
                Some(len)
            }
            "MM" => Some(set(&mut self.month, in_range(2, 1, 12)?)),
            "DD" => Some(set(&mut self.day, in_range(2, 1, 31)?)),
            "MONTH" | "MON" => {
                let (index, len) = read_name(rest, &MONTHS)?;
                self.month = u32::try_from(index + 1).ok();
                Some(len)
            }
            "DAY" | "DY" => read_name(rest, &WEEKDAYS).map(|(_, len)| len),
            "HH24" => Some(put(&mut self.hour, in_range(2, 0, 23)?)),
            "HH12" | "HH" => Some(put(&mut self.hour, in_range(2, 1, 12)?)),
            "MI" => Some(put(&mut self.minute, in_range(2, 0, 59)?)),
            "SS" => Some(put(&mut self.second, in_range(2, 0, 59)?)),
            "SSSSS" => Some(set(&mut self.seconds_of_day, in_range(5, 0, 86_399)?)),
            "A.M." | "P.M." => {
                let written = rest.get(..4)?;
                self.is_afternoon = Some(written.eq_ignore_ascii_case("P.M."));
                (self.is_afternoon == Some(true) || written.eq_ignore_ascii_case("A.M."))
                    .then_some(4)
            }
            "TZH" => {
                let sign = if rest.starts_with('-') { -1 } else { 1 };
                let unsigned = rest.strip_prefix(['+', '-'])?;
                let len = unsigned
                    .bytes()
                    .take(2)
                    .take_while(u8::is_ascii_digit)
                    .count();
                let hours = unsigned.get(..len)?.parse().ok()?;
                self.zone_hours = Some((sign, hours));
                (hours <= 14).then_some(len + 1)
            }
            "TZM" => {
                let (minutes, len) = in_range(2, 0, 59)?;
                self.zone_minutes = i64::from(minutes);
                Some(len)
            }
            _ => {
                let max = name.strip_prefix("FF")?.parse().ok()?;
                let (_, len) = digits(max)?;
                self.nanos = format!("{:0<9}", rest.get(..len)?).parse().ok()?;
                Some(len)
            }
        }
    }
}

const fn set(field: &mut Option<u32>, (value, len): (u32, usize)) -> usize {
    *field = Some(value);
    len
}

const fn put(field: &mut u32, (value, len): (u32, usize)) -> usize {
    *field = value;
    len
}

/// Position in `names` and length of a full name, or of its first three letters.
fn read_name(rest: &str, names: &[&str]) -> Option<(usize, usize)> {
    let starts = |len: usize, name: &str| {
        rest.get(..len)
            .zip(name.get(..len))
            .is_some_and(|(found, wanted)| found.eq_ignore_ascii_case(wanted))
    };
    names.iter().enumerate().find_map(|(index, name)| {
        [name.len(), 3]
            .into_iter()
            .find(|&len| starts(len, name))
            .map(|len| (index, len))
    })
}

fn read_format(fmt: &str) -> BqResult<Vec<Piece>> {
    let mut pieces = Vec::new();
    let mut rest = fmt;
    while let Some(ch) = rest.chars().next() {
        let element = ELEMENTS.iter().find(|(name, _)| {
            rest.get(..name.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(name))
        });
        if let Some(&(name, category)) = element {
            if UNSUPPORTED.contains(&name) {
                return Err(BqError::semantic(format!(
                    "Format element '{name}' is not supported for parsing"
                )));
            }
            pieces.push(Piece::Element(name, category));
            rest = rest.get(name.len()..).unwrap_or("");
        } else if let Some(quoted) = rest.strip_prefix('"') {
            let (text, tail) = quoted.split_once('"').unwrap_or((quoted, ""));
            pieces.extend(text.chars().map(Piece::Text));
            rest = tail;
        } else if ch.is_ascii_alphabetic() {
            return Err(BqError::semantic(format!(
                "Cannot find matched format element at {}",
                fmt.len() - rest.len()
            )));
        } else {
            pieces.push(Piece::Text(ch));
            rest = rest.get(ch.len_utf8()..).unwrap_or("");
        }
    }
    Ok(pieces)
}

fn check_format(pieces: &[Piece], kind: TemporalFmtKind) -> BqResult<()> {
    let elements: Vec<(&str, Category)> = pieces
        .iter()
        .filter_map(|piece| match piece {
            Piece::Element(name, category) => Some((*name, *category)),
            Piece::Text(_) => None,
        })
        .collect();
    let reject = |message: String| Err(BqError::semantic(message));
    if let Some((name, category)) = elements.iter().find(|(_, c)| !c.is_allowed(kind)) {
        return reject(format!(
            "Format element in category {} ('{name}') is not allowed for output type {}",
            category.label(),
            kind.label()
        ));
    }
    let find = |wanted: Category| elements.iter().find(|(_, c)| *c == wanted);
    let has = |wanted: &str| elements.iter().any(|(name, _)| *name == wanted);
    for (index, (name, category)) in elements.iter().enumerate() {
        let before = elements.get(..index).unwrap_or_default();
        if before.iter().any(|(other, _)| other == name) {
            return reject(format!(
                "Format element '{name}' appears more than once in the format string"
            ));
        }
        let is_single = !matches!(category, Category::Second | Category::TimeZone);
        if let Some((other, _)) = before.iter().find(|(_, c)| is_single && c == category) {
            return reject(format!(
                "More than one format element in category {} exist: '{other}' and '{name}'",
                category.label()
            ));
        }
    }
    let meridian = find(Category::Meridian);
    if let Some((name, _)) = find(Category::Hour) {
        if *name != "HH24" && meridian.is_none() {
            return reject(format!(
                "Format element in category MERIDIAN_INDICATOR is required when format element '{name}' exists"
            ));
        }
    }
    if let Some((name, _)) = meridian.filter(|_| has("HH24")) {
        return reject(format!(
            "Format element in category MERIDIAN_INDICATOR ('{name}') and format element 'HH24' cannot exist simultaneously"
        ));
    }
    if !has("SSSSS") {
        return Ok(());
    }
    let clash = [Category::Hour, Category::Minute]
        .into_iter()
        .find_map(find);
    if let Some((name, category)) = clash {
        return reject(format!(
            "Format element in category {} ('{name}') and format element 'SSSSS' cannot exist simultaneously",
            category.label()
        ));
    }
    if has("SS") {
        return reject("Format elements 'SSSSS' and 'SS' cannot exist simultaneously".to_owned());
    }
    Ok(())
}

thread_local! {
    /// The last format: a query usually has the same one for all rows.
    static LAST_FORMAT: RefCell<Option<LastFormat>> = const { RefCell::new(None) };
}

struct LastFormat {
    text: String,
    kind: TemporalFmtKind,
    pieces: Rc<[Piece]>,
}

fn checked_format(fmt: &str, kind: TemporalFmtKind) -> BqResult<Rc<[Piece]>> {
    let last = LAST_FORMAT.with_borrow(|last| {
        let same = last.as_ref().filter(|l| l.kind == kind && l.text == fmt);
        same.map(|l| Rc::clone(&l.pieces))
    });
    if let Some(pieces) = last {
        return Ok(pieces);
    }
    let pieces: Rc<[Piece]> = read_format(fmt)?.into();
    check_format(&pieces, kind)?;
    LAST_FORMAT.set(Some(LastFormat {
        text: fmt.to_owned(),
        kind,
        pieces: Rc::clone(&pieces),
    }));
    Ok(pieces)
}

pub(super) fn parse_fields(text: &str, fmt: &str, kind: TemporalFmtKind) -> BqResult<Fields> {
    let pieces = checked_format(fmt, kind)?;
    let mut fields = Fields::default();
    let mut rest = text.trim_start();
    for piece in pieces.iter() {
        let len = match piece {
            Piece::Text(ch) if ch.is_whitespace() => {
                rest = rest.trim_start();
                continue;
            }
            Piece::Text(ch) => rest.starts_with(*ch).then(|| ch.len_utf8()),
            Piece::Element(name, _) => fields.read(name, rest),
        };
        let Some(len) = len else {
            let name = match piece {
                Piece::Text(ch) => ch.to_string(),
                Piece::Element(name, _) => (*name).to_owned(),
            };
            return Err(BqError::semantic(format!(
                "Failed to parse input timestamp string at {} with format element '{name}'",
                text.len() - rest.len()
            )));
        };
        rest = rest.get(len..).unwrap_or("");
    }
    if let Some(extra) = rest.trim_start().chars().next() {
        return Err(BqError::semantic(format!(
            "Illegal non-space trailing data '{extra}' in timestamp string"
        )));
    }
    Ok(fields)
}
