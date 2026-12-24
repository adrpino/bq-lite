//! Format elements of `PARSE_DATE`, `PARSE_DATETIME`, `PARSE_TIME` and `PARSE_TIMESTAMP`.

use chrono::{DateTime, Datelike as _, Duration, NaiveDate, NaiveDateTime, Utc};

use crate::error::{BqError, BqResult};
use crate::types::BqTimezone;

const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];
const WEEKDAYS: [&str; 7] = [
    "sunday",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
];

const DATE_ELEMENTS: &str = "AaBbhCDdeFGgJjmQUuVWwxYy";
const TIME_ELEMENTS: &str = "HIklMPpRrSTX";

/// Fields read so far. Missing ones default to `1970-01-01 00:00:00`.
#[derive(Default)]
struct Fields {
    year: Option<i32>,
    century: Option<i32>,
    short_year: Option<i32>,
    quarter: Option<u32>,
    month: Option<u32>,
    day: Option<u32>,
    day_of_year: Option<u32>,
    weekday: Option<u32>,
    /// `%U` (weeks start on Sunday) or `%W` (Monday), with the first weekday.
    week: Option<(u32, u32)>,
    iso_year: Option<i32>,
    iso_week: Option<u32>,
    iso_day: Option<u32>,
    hour: Option<u32>,
    hour12: Option<u32>,
    pm: bool,
    minute: u32,
    second: u32,
    micros: u32,
    epoch: Option<i64>,
    zone: Option<BqTimezone>,
}

pub(super) enum Parsed {
    Local(NaiveDateTime, Option<BqTimezone>),
    Epoch(DateTime<Utc>),
}

/// Parses `text` with `fmt`. `type_name` decides which elements are allowed.
pub(super) fn parse_elements(fmt: &str, text: &str, type_name: &str) -> BqResult<Parsed> {
    check_elements(fmt, type_name)?;
    let mut parser = Parser {
        rest: text.trim_start(),
        fields: Fields::default(),
    };
    let done = parser.run(fmt).is_some() && parser.rest.trim().is_empty();
    if !done || fmt.is_empty() != text.is_empty() {
        return Err(BqError::semantic(format!(
            "Failed to parse input string \"{text}\""
        )));
    }
    let out_of_range = || BqError::semantic("Out-of-range datetime field in parsing function");
    let fields = parser.fields;
    if let Some(epoch) = fields.epoch {
        return DateTime::from_timestamp(epoch, 0)
            .map(Parsed::Epoch)
            .ok_or_else(out_of_range);
    }
    let midnight = fields
        .date()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .ok_or_else(out_of_range)?;
    Ok(Parsed::Local(midnight + fields.clock(), fields.zone))
}

fn check_elements(fmt: &str, type_name: &str) -> BqResult<()> {
    let (date, time, zone) = match type_name {
        "DATE" => (true, false, false),
        "TIME" => (false, true, false),
        "DATETIME" => (true, true, false),
        _ => (true, true, true),
    };
    let mut chars = fmt.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            continue;
        }
        let mut element = String::from("%");
        let mut kind = chars.next().unwrap_or('%');
        element.push(kind);
        while matches!(kind, 'E' | '*' | '0'..='9') {
            let Some(next) = chars.next() else { break };
            kind = next;
            element.push(kind);
        }
        let allowed = if DATE_ELEMENTS.contains(kind) {
            date
        } else if TIME_ELEMENTS.contains(kind) {
            time
        } else if matches!(kind, 'c' | 's') {
            date && time
        } else if matches!(kind, 'z' | 'Z') {
            zone
        } else {
            true
        };
        if !allowed {
            return Err(BqError::semantic(format!(
                "Invalid format: {element} is not allowed for the {type_name} type."
            )));
        }
    }
    Ok(())
}

impl Fields {
    fn date(&self) -> Option<NaiveDate> {
        if let Some(iso_year) = self.iso_year {
            let first = NaiveDate::from_isoywd_opt(iso_year, 1, chrono::Weekday::Mon)?;
            let days = self.iso_day.map_or_else(
                || {
                    (self.iso_week.unwrap_or(1) * 7 + (self.weekday.unwrap_or(1) + 6) % 7)
                        .checked_sub(7)
                },
                |day| day.checked_sub(1),
            )?;
            let date = first + Duration::days(i64::from(days));
            return (date.iso_week().year() == iso_year).then_some(date);
        }
        let short = self.short_year;
        let year = match (self.year, self.century) {
            (Some(year), _) => year,
            (None, Some(century)) => century * 100 + short.unwrap_or(0),
            (None, None) => short.map_or(1970, |y| if y < 69 { 2000 + y } else { 1900 + y }),
        };
        if let Some(day) = self.day_of_year {
            return NaiveDate::from_yo_opt(year, day);
        }
        if let Some((week, first_weekday)) = self.week {
            let jan1 = NaiveDate::from_ymd_opt(year, 1, 1)?;
            let to_first = (7 + first_weekday - jan1.weekday().num_days_from_sunday()) % 7;
            let in_week = (7 + self.weekday.unwrap_or(first_weekday) - first_weekday) % 7;
            let days = i64::from(to_first) + (i64::from(week) - 1) * 7 + i64::from(in_week);
            return jan1.checked_add_signed(Duration::days(days));
        }
        let month = self
            .month
            .or_else(|| self.quarter.map(|q| (q - 1) * 3 + 1))
            .unwrap_or(1);
        NaiveDate::from_ymd_opt(year, month, self.day.unwrap_or(1))
    }

    /// Time since midnight. Second 60 rolls over to the next minute.
    fn clock(&self) -> Duration {
        let hour = self.hour.unwrap_or_else(|| {
            self.hour12
                .map_or(0, |h| h % 12 + if self.pm { 12 } else { 0 })
        });
        let seconds = hour * 3600 + self.minute * 60 + self.second;
        Duration::seconds(i64::from(seconds)) + Duration::microseconds(i64::from(self.micros))
    }
}

struct Parser<'a> {
    rest: &'a str,
    fields: Fields,
}

impl Parser<'_> {
    fn run(&mut self, fmt: &str) -> Option<()> {
        let mut chars = fmt.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch.is_whitespace() {
                self.rest = self.rest.trim_start();
            } else if ch != '%' {
                self.literal(ch)?;
            } else {
                match chars.next()? {
                    'E' => match chars.next()? {
                        'z' => self.offset(true)?,
                        '4' if chars.next_if_eq(&'Y').is_some() => {
                            let before = self.rest.len();
                            self.fields.year = Some(self.number(4, 0, 9999)?);
                            (before - self.rest.len() == 4).then_some(())?;
                        }
                        '*' if chars.next_if_eq(&'S').is_some() => self.seconds(usize::MAX)?,
                        digit if chars.next_if_eq(&'S').is_some() => {
                            self.seconds(usize::try_from(digit.to_digit(10)?).ok()?)?;
                        }
                        _ => return None,
                    },
                    element => self.element(element)?,
                }
            }
        }
        Some(())
    }

    fn literal(&mut self, ch: char) -> Option<()> {
        self.rest = self.rest.strip_prefix(ch)?;
        Some(())
    }

    /// Reads up to `width` digits.
    fn number<T: std::str::FromStr + PartialOrd + Copy>(
        &mut self,
        width: usize,
        min: T,
        max: T,
    ) -> Option<T> {
        let len = self
            .rest
            .bytes()
            .take(width)
            .take_while(u8::is_ascii_digit)
            .count();
        let (digits, rest) = self.rest.split_at(len);
        let value: T = digits.parse().ok()?;
        self.rest = rest;
        (value >= min && value <= max).then_some(value)
    }

    /// Reads a full name or its first three letters, in any case, and returns its position.
    fn name(&mut self, names: &[&str]) -> Option<u32> {
        let (idx, len) = names.iter().enumerate().find_map(|(idx, name)| {
            [name.len(), 3].into_iter().find_map(|len| {
                let head = self.rest.get(..len)?;
                head.eq_ignore_ascii_case(name.get(..len)?)
                    .then_some((idx, len))
            })
        })?;
        self.rest = self.rest.get(len..)?;
        u32::try_from(idx).ok()
    }

    fn element(&mut self, element: char) -> Option<()> {
        match element {
            '%' => self.literal('%')?,
            'n' | 't' => self.rest = self.rest.trim_start(),
            'c' => self.run("%a %b %e %H:%M:%S %Y")?,
            'D' | 'x' => self.run("%m/%d/%y")?,
            'F' => self.run("%Y-%m-%d")?,
            'R' => self.run("%H:%M")?,
            'T' | 'X' => self.run("%H:%M:%S")?,
            'r' => self.run("%I:%M:%S %p")?,
            's' => {
                let sign = if self.literal('-').is_some() { -1 } else { 1 };
                self.fields.epoch = Some(sign * self.number(12, 0_i64, i64::MAX)?);
            }
            'z' => self.offset(false)?,
            'Z' => {
                let len = self
                    .rest
                    .find(char::is_whitespace)
                    .unwrap_or(self.rest.len());
                let (name, rest) = self.rest.split_at(len);
                let offset = name.strip_prefix("UTC").filter(|o| !o.is_empty());
                self.fields.zone = Some(BqTimezone::parse(offset.unwrap_or(name)).ok()?);
                self.rest = rest;
            }
            _ => {
                return self
                    .date_element(element)
                    .or_else(|| self.time_element(element))
            }
        }
        Some(())
    }

    fn date_element(&mut self, element: char) -> Option<()> {
        match element {
            'Y' => self.fields.year = Some(self.number(4, 0, 9999)?),
            'C' => self.fields.century = Some(self.number(2, 0, 99)?),
            'y' => self.fields.short_year = Some(self.number(2, 0, 99)?),
            'Q' => self.fields.quarter = Some(self.number(1, 1, 4)?),
            'm' => self.fields.month = Some(self.number(2, 1, 12)?),
            'b' | 'B' | 'h' => self.fields.month = Some(self.name(&MONTHS)? + 1),
            'd' | 'e' => {
                self.rest = self.rest.trim_start();
                self.fields.day = Some(self.number(2, 1, 31)?);
            }
            'j' => self.fields.day_of_year = Some(self.number(3, 1, 366)?),
            'a' | 'A' => self.fields.weekday = Some(self.name(&WEEKDAYS)?),
            'w' => self.fields.weekday = Some(self.number(1, 0, 6)?),
            'u' => self.fields.weekday = Some(self.number(1, 1, 7)? % 7),
            'U' => self.fields.week = Some((self.number(2, 0, 53)?, 0)),
            'W' => self.fields.week = Some((self.number(2, 0, 53)?, 1)),
            'G' => self.fields.iso_year = Some(self.number(4, 0, 9999)?),
            'V' => self.fields.iso_week = Some(self.number(2, 1, 53)?),
            'J' => self.fields.iso_day = Some(self.number(3, 1, 371)?),
            _ => return None,
        }
        Some(())
    }

    fn time_element(&mut self, element: char) -> Option<()> {
        match element {
            'H' | 'k' | 'I' | 'l' => {
                if matches!(element, 'k' | 'l') {
                    self.rest = self.rest.trim_start();
                }
                if matches!(element, 'H' | 'k') {
                    self.fields.hour = Some(self.number(2, 0, 23)?);
                } else {
                    self.fields.hour12 = Some(self.number(2, 1, 12)?);
                }
            }
            'M' => self.fields.minute = self.number(2, 0, 59)?,
            'S' => self.fields.second = self.number(2, 0, 60)?,
            'p' | 'P' => {
                let half = self.rest.get(..2)?.to_ascii_lowercase();
                self.fields.pm = match half.as_str() {
                    "am" => false,
                    "pm" => true,
                    _ => return None,
                };
                self.rest = self.rest.get(2..)?;
            }
            _ => return None,
        }
        Some(())
    }

    /// `%E*S` and `%E3S`: seconds with an optional fraction of at most `max_digits`.
    fn seconds(&mut self, max_digits: usize) -> Option<()> {
        self.element('S')?;
        if max_digits > 0 && self.literal('.').is_some() {
            let digits = self
                .rest
                .bytes()
                .take(max_digits)
                .take_while(u8::is_ascii_digit)
                .count();
            let (fraction, rest) = self.rest.split_at(digits);
            self.fields.micros = format!("{fraction:0<6}").get(..6)?.parse().ok()?;
            self.rest = rest;
        }
        Some(())
    }

    /// `+0200`; with `extended` also `+02:00`, `+02` and `Z`.
    fn offset(&mut self, extended: bool) -> Option<()> {
        if extended && (self.literal('Z').is_some() || self.literal('z').is_some()) {
            self.fields.zone = Some(BqTimezone::parse("+00:00").ok()?);
            return Some(());
        }
        let sign = self
            .rest
            .chars()
            .next()
            .filter(|c| matches!(c, '+' | '-'))?;
        self.literal(sign)?;
        let hours: u32 = self.number(2, 0, 14)?;
        let colon = extended && self.literal(':').is_some();
        let minutes = if extended && !colon && !self.rest.starts_with(|c: char| c.is_ascii_digit())
        {
            0
        } else {
            self.number(2, 0, 59)?
        };
        self.fields.zone = Some(BqTimezone::parse(&format!("{sign}{hours:02}:{minutes:02}")).ok()?);
        Some(())
    }
}
