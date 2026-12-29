//! Partition decorators for `tabledata`: `table$20250601`, `$__NULL__` and `$__UNPARTITIONED__`.

use bq_lite_core::catalog::{TableMeta, TableRef};
use bq_lite_core::{BqError, BqResult, BqValue, Engine};
use chrono::{DateTime, NaiveDateTime, NaiveTime, Utc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PartitionDecorator<'a> {
    /// The hour, day, month or year (`2025060123`, `20250601`, `202506`, `2025`), or the start of
    /// an integer range.
    Key(&'a str),
    /// `$__NULL__`: rows whose partitioning column is `NULL`.
    Null,
    /// `$__UNPARTITIONED__`: rows still in the streaming buffer, or outside the integer ranges.
    Unpartitioned,
}

#[expect(
    clippy::unnecessary_box_returns,
    reason = "BqResult uses Box<BqError> directly"
)]
fn invalid_key(key: &str) -> Box<BqError> {
    BqError::invalid_argument(format!("Partition key is invalid: {key}"))
}

impl PartitionDecorator<'_> {
    /// Ingestion time that a streaming insert into this partition must record.
    pub(super) fn ingestion_time(self) -> BqResult<Option<DateTime<Utc>>> {
        match self {
            Self::Key(key) => TimeUnit::Day
                .parse(key)
                .map(|start| Some(start.and_utc()))
                .ok_or_else(|| invalid_key(key)),
            Self::Null | Self::Unpartitioned => Ok(None),
        }
    }
}

/// A name that ends in `$` has no decorator: it is a table that does not exist.
pub(super) fn split_partition_decorator(table_id: &str) -> (&str, Option<PartitionDecorator<'_>>) {
    match table_id.split_once('$') {
        None | Some((_, "")) => (table_id, None),
        Some((base, "__NULL__")) => (base, Some(PartitionDecorator::Null)),
        Some((base, "__UNPARTITIONED__")) => (base, Some(PartitionDecorator::Unpartitioned)),
        Some((base, key)) => (base, Some(PartitionDecorator::Key(key))),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimeUnit {
    Hour,
    Day,
    Month,
    Year,
}

impl TimeUnit {
    fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_uppercase().as_str() {
            "HOUR" => Some(Self::Hour),
            "DAY" => Some(Self::Day),
            "MONTH" => Some(Self::Month),
            "YEAR" => Some(Self::Year),
            _ => None,
        }
    }

    fn key_of(self, time: NaiveDateTime) -> String {
        let format = match self {
            Self::Hour => "%Y%m%d%H",
            Self::Day => "%Y%m%d",
            Self::Month => "%Y%m",
            Self::Year => "%Y",
        };
        time.format(format).to_string()
    }

    /// Start of the partition, or `None` when the key does not belong to this unit.
    fn parse(self, key: &str) -> Option<NaiveDateTime> {
        let padding = match self {
            Self::Hour => "",
            Self::Day => "00",
            Self::Month => "0100",
            Self::Year => "010100",
        };
        if !key.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        NaiveDateTime::parse_from_str(&format!("{key}{padding}00"), "%Y%m%d%H%M")
            .ok()
            .filter(|start| self.key_of(*start) == key)
    }
}

enum Partitioning {
    /// `column` is `None` for ingestion-time partitioning.
    Time {
        column: Option<usize>,
        unit: TimeUnit,
    },
    Range {
        column: usize,
        start: i64,
        end: i64,
        step: i64,
    },
}

/// Reads `d`, `DATE(d)`, `TIMESTAMP_TRUNC(d, HOUR)` or
/// `RANGE_BUCKET(n, GENERATE_ARRAY(0, 100, 10))`.
fn partitioning(meta: &TableMeta) -> Option<Partitioning> {
    let spec = meta.partition_by.as_deref()?;
    let (func, rest) = spec.split_once('(').unwrap_or(("", spec));
    let mut args = rest.trim_end_matches(')').split([',', '(']).map(str::trim);
    let column = args.next()?;
    let column = meta.column_index(column);
    if func.eq_ignore_ascii_case("RANGE_BUCKET") {
        let mut bounds = args.skip(1).map(str::parse::<i64>);
        let mut bound = || bounds.next()?.ok();
        return Some(Partitioning::Range {
            column: column?,
            start: bound()?,
            end: bound()?,
            step: bound()?,
        });
    }
    let unit = args
        .next()
        .map_or(Some(TimeUnit::Day), TimeUnit::from_name)?;
    Some(Partitioning::Time { column, unit })
}

const fn value_time(value: &BqValue) -> Option<NaiveDateTime> {
    match value {
        BqValue::Date(d) => Some(d.and_time(NaiveTime::MIN)),
        BqValue::Datetime(dt) => Some(*dt),
        BqValue::Timestamp(ts) => Some(ts.naive_utc()),
        BqValue::Null
        | BqValue::Bool(_)
        | BqValue::Int64(_)
        | BqValue::Float64(_)
        | BqValue::Numeric(_)
        | BqValue::BigNumeric(_)
        | BqValue::String(_)
        | BqValue::StringCi(_)
        | BqValue::Bytes(_)
        | BqValue::Time(_)
        | BqValue::Interval(_)
        | BqValue::Json(_)
        | BqValue::Geography(_)
        | BqValue::Range(_)
        | BqValue::Array(_)
        | BqValue::Struct(_) => None,
    }
}

const fn value_int(value: &BqValue) -> Option<i64> {
    if let BqValue::Int64(n) = value {
        Some(*n)
    } else {
        None
    }
}

/// One page of a table's partition.
pub(super) struct PartitionPage<'a> {
    pub eng: &'a Engine,
    pub tref: &'a TableRef,
    pub start: usize,
    pub limit: usize,
}

impl PartitionPage<'_> {
    /// Returns the partition's total row count and the rows of the page.
    pub(super) fn read(
        &self,
        meta: &TableMeta,
        decorator: PartitionDecorator<'_>,
    ) -> BqResult<(usize, Vec<Vec<BqValue>>)> {
        if meta.partition_by.is_none() {
            return Err(BqError::invalid_argument(format!(
                "Cannot read partition information from a table that is not partitioned: {}:{}.{}",
                self.tref.project, self.tref.dataset, self.tref.table
            )));
        }
        let layout = partitioning(meta).ok_or_else(|| {
            BqError::unimplemented("Partition decorators are not supported on this partitioning")
        })?;
        match layout {
            Partitioning::Time { column, unit } => self.read_time(column, unit, decorator),
            Partitioning::Range {
                column,
                start,
                end,
                step,
            } => self.read_range(column, (start, end, step), decorator),
        }
    }

    fn read_time(
        &self,
        column: Option<usize>,
        unit: TimeUnit,
        decorator: PartitionDecorator<'_>,
    ) -> BqResult<(usize, Vec<Vec<BqValue>>)> {
        match (decorator, column) {
            // Inserted rows are visible in their partition at once: there is no streaming buffer.
            (PartitionDecorator::Unpartitioned, _) | (PartitionDecorator::Null, None) => {
                Ok((0, Vec::new()))
            }
            (PartitionDecorator::Null, Some(idx)) => {
                self.filter(|row, _| row.get(idx).is_none_or(BqValue::is_null))
            }
            (PartitionDecorator::Key(key), _) => {
                if unit.parse(key).is_none() {
                    return Err(invalid_key(key));
                }
                self.filter(|row, ingested_at| {
                    let time = column.map_or_else(
                        || Some(ingested_at.naive_utc()),
                        |idx| row.get(idx).and_then(value_time),
                    );
                    time.is_some_and(|time| unit.key_of(time) == key)
                })
            }
        }
    }

    fn read_range(
        &self,
        column: usize,
        (start, end, step): (i64, i64, i64),
        decorator: PartitionDecorator<'_>,
    ) -> BqResult<(usize, Vec<Vec<BqValue>>)> {
        let value = |row: &[BqValue]| row.get(column).and_then(value_int);
        match decorator {
            PartitionDecorator::Null => self.filter(|row, _| value(row).is_none()),
            PartitionDecorator::Unpartitioned => {
                self.filter(|row, _| value(row).is_some_and(|n| n < start || n >= end))
            }
            PartitionDecorator::Key(key) => {
                let from = key
                    .parse::<i64>()
                    .ok()
                    .filter(|n| (start..end).contains(n))
                    .filter(|n| n.wrapping_sub(start).checked_rem(step) == Some(0))
                    .ok_or_else(|| invalid_key(key))?;
                let to = from.saturating_add(step).min(end);
                self.filter(|row, _| value(row).is_some_and(|n| (from..to).contains(&n)))
            }
        }
    }

    fn filter(
        &self,
        keep: impl Fn(&[BqValue], DateTime<Utc>) -> bool,
    ) -> BqResult<(usize, Vec<Vec<BqValue>>)> {
        let mut total = 0_usize;
        let mut page = Vec::new();
        for chunk in self.eng.storage().scan_chunks(self.tref).1 {
            let chunk = chunk?;
            for row in chunk.rows.iter().filter(|row| keep(row, chunk.ingested_at)) {
                if total >= self.start && page.len() < self.limit {
                    page.push(row.clone());
                }
                total += 1;
            }
        }
        Ok((total, page))
    }
}
