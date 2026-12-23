//! Partition decorators (`table$YYYYMMDD`, `$__NULL__`, `$__UNPARTITIONED__`) for `tabledata`.

use bq_lite_core::catalog::{TableMeta, TableRef};
use bq_lite_core::{BqError, BqResult, BqValue, Engine};
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PartitionDecorator {
    Day(NaiveDate),
    /// `$__NULL__`: rows whose partitioning column is `NULL`.
    Null,
    /// `$__UNPARTITIONED__`: rows still in the streaming buffer.
    Unpartitioned,
}

impl PartitionDecorator {
    /// Ingestion time that a streaming insert into this partition must record.
    pub(super) const fn ingestion_time(self) -> Option<DateTime<Utc>> {
        match self {
            Self::Day(day) => Some(day.and_time(NaiveTime::MIN).and_utc()),
            Self::Null | Self::Unpartitioned => None,
        }
    }
}

pub(super) fn split_partition_decorator(
    table_id: &str,
) -> BqResult<(&str, Option<PartitionDecorator>)> {
    let Some((base, suffix)) = table_id.split_once('$') else {
        return Ok((table_id, None));
    };
    let decorator = match suffix {
        "__NULL__" => Some(PartitionDecorator::Null),
        "__UNPARTITIONED__" => Some(PartitionDecorator::Unpartitioned),
        day if day.len() == 8 && day.chars().all(|c| c.is_ascii_digit()) => {
            NaiveDate::parse_from_str(day, "%Y%m%d")
                .ok()
                .map(PartitionDecorator::Day)
        }
        _ => None,
    };
    decorator.map_or_else(
        || {
            Err(BqError::invalid_argument(format!(
                "Invalid partition decorator '${suffix}' in table ID '{table_id}'"
            )))
        },
        |found| Ok((base, Some(found))),
    )
}

/// Index of the partitioning column and whether partitions are daily.
/// `None` for ingestion-time partitioning and for unpartitioned tables.
fn partition_column(meta: &TableMeta) -> Option<(usize, bool)> {
    let spec = meta.partition_by.as_deref()?;
    let (column, daily) = match spec.split_once('(') {
        None => (spec, true),
        Some((func, rest)) => {
            let mut args = rest.trim_end_matches(')').split(',').map(str::trim);
            let column = args.next()?;
            let daily = args.next().map_or_else(
                || func.eq_ignore_ascii_case("DATE"),
                |unit| unit.eq_ignore_ascii_case("DAY"),
            );
            (column, daily)
        }
    };
    meta.column_index(column).map(|idx| (idx, daily))
}

fn value_day(value: &BqValue) -> Option<NaiveDate> {
    match value {
        BqValue::Date(d) => Some(*d),
        BqValue::Datetime(dt) => Some(dt.date()),
        BqValue::Timestamp(ts) => Some(ts.date_naive()),
        BqValue::Null
        | BqValue::Bool(_)
        | BqValue::Int64(_)
        | BqValue::Float64(_)
        | BqValue::Numeric(_)
        | BqValue::BigNumeric(_)
        | BqValue::String(_)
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

/// Reads one page of a partition, returning the partition's total row count and the page rows.
pub(super) fn read_partition_page(
    eng: &Engine,
    tref: &TableRef,
    meta: &TableMeta,
    decorator: PartitionDecorator,
    start: usize,
    limit: usize,
) -> BqResult<(usize, Vec<Vec<BqValue>>)> {
    if meta.partition_by.is_none() && !matches!(decorator, PartitionDecorator::Day(_)) {
        return Err(BqError::invalid_argument(format!(
            "Cannot read partition information from a table that is not partitioned: {}:{}.{}",
            tref.project, tref.dataset, tref.table
        )));
    }
    let integer_range = meta.partition_by.as_deref().is_some_and(|spec| {
        spec.split_once('(')
            .is_some_and(|(func, _)| func.eq_ignore_ascii_case("RANGE_BUCKET"))
    });
    if integer_range && decorator == PartitionDecorator::Unpartitioned {
        // BigQuery lists the rows outside the declared range here.
        return Err(BqError::unimplemented(
            "$__UNPARTITIONED__ is not supported on integer-range partitioned tables",
        ));
    }
    match (decorator, partition_column(meta)) {
        // Inserted rows are visible in their partition at once: there is no streaming buffer.
        (PartitionDecorator::Unpartitioned, _) | (PartitionDecorator::Null, None) => {
            Ok((0, Vec::new()))
        }
        (PartitionDecorator::Null, Some((idx, _))) => filter_page(eng, tref, start, limit, |row| {
            row.get(idx).is_none_or(BqValue::is_null)
        }),
        (PartitionDecorator::Day(day), None) => Ok(eng
            .storage()
            .read_row_range_for_date(tref, day, start, limit)),
        (PartitionDecorator::Day(day), Some((_, false))) => Err(BqError::invalid_argument(
            format!("Partition key is invalid: {}", day.format("%Y%m%d")),
        )),
        (PartitionDecorator::Day(day), Some((idx, true))) => {
            filter_page(eng, tref, start, limit, |row| {
                row.get(idx).and_then(value_day) == Some(day)
            })
        }
    }
}

fn filter_page(
    eng: &Engine,
    tref: &TableRef,
    start: usize,
    limit: usize,
    keep: impl Fn(&[BqValue]) -> bool,
) -> BqResult<(usize, Vec<Vec<BqValue>>)> {
    let mut total = 0_usize;
    let mut page = Vec::new();
    for chunk in eng.storage().scan_chunks(tref).1 {
        for row in chunk?.rows.iter().filter(|row| keep(row)) {
            if total >= start && page.len() < limit {
                page.push(row.clone());
            }
            total += 1;
        }
    }
    Ok((total, page))
}
