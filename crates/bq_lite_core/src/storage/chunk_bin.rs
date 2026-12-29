use std::sync::Arc;

use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use num_bigint::BigInt;

use crate::error::{BqError, BqResult};
use crate::types::{
    BqBigNumeric, BqInterval, BqNumeric, BqRange, BqStructFieldValue, BqValue, RangeElementType,
};

use super::RowChunk;

pub(super) const BIN_MAGIC: &[u8; 4] = b"BQL1";
const MAX_NESTING_DEPTH: usize = 64;

const TAG_NULL: u8 = 0;
const TAG_BOOL: u8 = 1;
const TAG_INT64: u8 = 2;
const TAG_FLOAT64: u8 = 3;
const TAG_NUMERIC: u8 = 4;
const TAG_BIGNUMERIC: u8 = 5;
const TAG_STRING: u8 = 6;
const TAG_BYTES: u8 = 7;
const TAG_DATE: u8 = 8;
const TAG_DATETIME: u8 = 9;
const TAG_TIME: u8 = 10;
const TAG_TIMESTAMP: u8 = 11;
const TAG_INTERVAL: u8 = 12;
const TAG_JSON: u8 = 13;
const TAG_GEOGRAPHY: u8 = 14;
const TAG_RANGE: u8 = 15;
const TAG_ARRAY: u8 = 16;
const TAG_STRUCT: u8 = 17;
/// `TAG_INTERVAL` followed by the nanoseconds after the last whole microsecond.
const TAG_INTERVAL_NANOS: u8 = 18;
/// `STRING` with the collation `und:ci`.
const TAG_STRING_CI: u8 = 19;

pub(super) fn encode_row_chunk_bin(chunk: &RowChunk) -> BqResult<Vec<u8>> {
    let est_cap = chunk.rows.len().saturating_mul(64).clamp(64, 512 * 1024);
    let mut buf = Vec::with_capacity(est_cap);
    buf.extend_from_slice(BIN_MAGIC);
    write_timestamp(&mut buf, chunk.ingested_at);
    write_len(&mut buf, chunk.rows.len())?;
    for row in &chunk.rows {
        write_len(&mut buf, row.len())?;
        for val in row {
            encode_value(&mut buf, val, 0)?;
        }
    }
    Ok(buf)
}

pub(super) fn decode_row_chunk_bin(raw: &[u8]) -> BqResult<RowChunk> {
    let mut r = Reader::new(raw);
    let magic = r.read_bytes(4)?;
    if magic != BIN_MAGIC {
        return Err(BqError::internal("Invalid RowChunk binary magic header"));
    }
    let ingested_at = r.read_timestamp()?;
    let row_count = r.read_len()?;
    let mut rows = Vec::with_capacity(row_count.min(4_096));
    for _ in 0..row_count {
        let col_count = r.read_len()?;
        let mut row = Vec::with_capacity(col_count.min(256));
        for _ in 0..col_count {
            row.push(decode_value(&mut r, 0)?);
        }
        rows.push(row);
    }
    Ok(RowChunk { rows, ingested_at })
}

fn write_len(buf: &mut Vec<u8>, len: usize) -> BqResult<()> {
    let n = u32::try_from(len)
        .map_err(|_| BqError::internal("RowChunk sequence length exceeds u32::MAX"))?;
    buf.extend_from_slice(&n.to_le_bytes());
    Ok(())
}

fn write_bytes(buf: &mut Vec<u8>, bytes: &[u8]) -> BqResult<()> {
    write_len(buf, bytes.len())?;
    buf.extend_from_slice(bytes);
    Ok(())
}

fn write_timestamp(buf: &mut Vec<u8>, ts: DateTime<Utc>) {
    buf.extend_from_slice(&ts.timestamp().to_le_bytes());
    buf.extend_from_slice(&ts.timestamp_subsec_nanos().to_le_bytes());
}

fn encode_value(buf: &mut Vec<u8>, val: &BqValue, depth: usize) -> BqResult<()> {
    if depth > MAX_NESTING_DEPTH {
        return Err(BqError::internal(
            "RowChunk value exceeds maximum nesting depth",
        ));
    }
    match val {
        BqValue::Null => buf.push(TAG_NULL),
        BqValue::Bool(b) => {
            buf.push(TAG_BOOL);
            buf.push(u8::from(*b));
        }
        BqValue::Int64(n) => {
            buf.push(TAG_INT64);
            buf.extend_from_slice(&n.to_le_bytes());
        }
        BqValue::Float64(f) => {
            buf.push(TAG_FLOAT64);
            buf.extend_from_slice(&f.to_bits().to_le_bytes());
        }
        BqValue::Numeric(n) => {
            buf.push(TAG_NUMERIC);
            buf.extend_from_slice(&n.raw_scaled().to_le_bytes());
        }
        BqValue::BigNumeric(bn) => {
            buf.push(TAG_BIGNUMERIC);
            let bytes = bn.raw_scaled().to_signed_bytes_le();
            write_bytes(buf, &bytes)?;
        }
        BqValue::String(s) => {
            buf.push(TAG_STRING);
            write_bytes(buf, s.as_bytes())?;
        }
        BqValue::StringCi(s) => {
            buf.push(TAG_STRING_CI);
            write_bytes(buf, s.as_bytes())?;
        }
        BqValue::Bytes(b) => {
            buf.push(TAG_BYTES);
            write_bytes(buf, b)?;
        }
        BqValue::Date(d) => {
            buf.push(TAG_DATE);
            buf.extend_from_slice(&d.num_days_from_ce().to_le_bytes());
        }
        BqValue::Datetime(dt) => encode_datetime(buf, *dt),
        BqValue::Time(t) => {
            buf.push(TAG_TIME);
            buf.extend_from_slice(&t.num_seconds_from_midnight().to_le_bytes());
            buf.extend_from_slice(&t.nanosecond().to_le_bytes());
        }
        BqValue::Timestamp(ts) => {
            buf.push(TAG_TIMESTAMP);
            write_timestamp(buf, *ts);
        }
        BqValue::Interval(iv) => {
            buf.push(if iv.nanos == 0 {
                TAG_INTERVAL
            } else {
                TAG_INTERVAL_NANOS
            });
            buf.extend_from_slice(&iv.months.to_le_bytes());
            buf.extend_from_slice(&iv.days.to_le_bytes());
            buf.extend_from_slice(&iv.micros.to_le_bytes());
            if iv.nanos != 0 {
                buf.extend_from_slice(&iv.nanos.to_le_bytes());
            }
        }
        BqValue::Json(j) => encode_json(buf, j)?,
        BqValue::Geography(g) => {
            buf.push(TAG_GEOGRAPHY);
            write_bytes(buf, g.as_bytes())?;
        }
        BqValue::Range(r) => encode_range(buf, r, depth)?,
        BqValue::Array(items) => encode_array(buf, items, depth)?,
        BqValue::Struct(fields) => encode_struct(buf, fields, depth)?,
    }
    Ok(())
}

fn encode_datetime(buf: &mut Vec<u8>, dt: NaiveDateTime) {
    buf.push(TAG_DATETIME);
    buf.extend_from_slice(&dt.date().num_days_from_ce().to_le_bytes());
    buf.extend_from_slice(&dt.time().num_seconds_from_midnight().to_le_bytes());
    buf.extend_from_slice(&dt.time().nanosecond().to_le_bytes());
}

fn encode_json(buf: &mut Vec<u8>, val: &serde_json::Value) -> BqResult<()> {
    buf.push(TAG_JSON);
    let raw = serde_json::to_vec(val)
        .map_err(|e| BqError::internal(format!("Failed to serialize JSON cell: {e}")))?;
    write_bytes(buf, &raw)
}

fn encode_array(buf: &mut Vec<u8>, items: &[BqValue], depth: usize) -> BqResult<()> {
    buf.push(TAG_ARRAY);
    write_len(buf, items.len())?;
    for item in items {
        encode_value(buf, item, depth + 1)?;
    }
    Ok(())
}

fn encode_range(buf: &mut Vec<u8>, range: &BqRange, depth: usize) -> BqResult<()> {
    buf.push(TAG_RANGE);
    let elem_tag = match range.elem_type {
        RangeElementType::Date => 0_u8,
        RangeElementType::Datetime => 1_u8,
        RangeElementType::Timestamp => 2_u8,
    };
    buf.push(elem_tag);
    match &range.start {
        None => buf.push(0),
        Some(v) => {
            buf.push(1);
            encode_value(buf, v, depth + 1)?;
        }
    }
    match &range.end {
        None => buf.push(0),
        Some(v) => {
            buf.push(1);
            encode_value(buf, v, depth + 1)?;
        }
    }
    Ok(())
}

fn encode_struct(buf: &mut Vec<u8>, fields: &[BqStructFieldValue], depth: usize) -> BqResult<()> {
    buf.push(TAG_STRUCT);
    write_len(buf, fields.len())?;
    for f in fields {
        match &f.name {
            None => buf.push(0),
            Some(name) => {
                buf.push(1);
                write_bytes(buf, name.as_bytes())?;
            }
        }
        encode_value(buf, &f.value, depth + 1)?;
    }
    Ok(())
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_bytes(&mut self, n: usize) -> BqResult<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| BqError::internal("RowChunk binary offset overflow"))?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or_else(|| BqError::internal("Unexpected EOF decoding RowChunk binary"))?;
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> BqResult<u8> {
        let b = self.read_bytes(1)?;
        b.first()
            .copied()
            .ok_or_else(|| BqError::internal("Unexpected EOF decoding u8"))
    }

    fn read_u32(&mut self) -> BqResult<u32> {
        let b = self.read_bytes(4)?;
        let arr: [u8; 4] = b
            .try_into()
            .map_err(|_| BqError::internal("Failed to decode u32"))?;
        Ok(u32::from_le_bytes(arr))
    }

    fn read_i16(&mut self) -> BqResult<i16> {
        let b = self.read_bytes(2)?;
        let arr: [u8; 2] = b
            .try_into()
            .map_err(|_| BqError::internal("Failed to decode i16"))?;
        Ok(i16::from_le_bytes(arr))
    }

    fn read_i32(&mut self) -> BqResult<i32> {
        let b = self.read_bytes(4)?;
        let arr: [u8; 4] = b
            .try_into()
            .map_err(|_| BqError::internal("Failed to decode i32"))?;
        Ok(i32::from_le_bytes(arr))
    }

    fn read_i64(&mut self) -> BqResult<i64> {
        let b = self.read_bytes(8)?;
        let arr: [u8; 8] = b
            .try_into()
            .map_err(|_| BqError::internal("Failed to decode i64"))?;
        Ok(i64::from_le_bytes(arr))
    }

    fn read_u64(&mut self) -> BqResult<u64> {
        let b = self.read_bytes(8)?;
        let arr: [u8; 8] = b
            .try_into()
            .map_err(|_| BqError::internal("Failed to decode u64"))?;
        Ok(u64::from_le_bytes(arr))
    }

    fn read_i128(&mut self) -> BqResult<i128> {
        let b = self.read_bytes(16)?;
        let arr: [u8; 16] = b
            .try_into()
            .map_err(|_| BqError::internal("Failed to decode i128"))?;
        Ok(i128::from_le_bytes(arr))
    }

    fn read_len(&mut self) -> BqResult<usize> {
        let n = self.read_u32()?;
        usize::try_from(n).map_err(|_| BqError::internal("RowChunk length exceeds usize"))
    }

    fn read_string(&mut self) -> BqResult<String> {
        let len = self.read_len()?;
        let bytes = self.read_bytes(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|e| BqError::internal(format!("Invalid UTF-8 in RowChunk: {e}")))
    }

    fn read_timestamp(&mut self) -> BqResult<DateTime<Utc>> {
        let secs = self.read_i64()?;
        let nanos = self.read_u32()?;
        DateTime::from_timestamp(secs, nanos)
            .ok_or_else(|| BqError::internal("Invalid timestamp in RowChunk"))
    }
}

fn decode_value(r: &mut Reader<'_>, depth: usize) -> BqResult<BqValue> {
    if depth > MAX_NESTING_DEPTH {
        return Err(BqError::internal(
            "RowChunk value exceeds maximum nesting depth",
        ));
    }
    let tag = r.read_u8()?;
    match tag {
        TAG_NULL => Ok(BqValue::Null),
        TAG_BOOL => Ok(BqValue::Bool(r.read_u8()? != 0)),
        TAG_INT64 => Ok(BqValue::Int64(r.read_i64()?)),
        TAG_FLOAT64 => Ok(BqValue::Float64(f64::from_bits(r.read_u64()?))),
        TAG_NUMERIC => Ok(BqValue::Numeric(BqNumeric::from_scaled(r.read_i128()?)?)),
        TAG_BIGNUMERIC => {
            let len = r.read_len()?;
            let bytes = r.read_bytes(len)?;
            let bn = BqBigNumeric::from_scaled(BigInt::from_signed_bytes_le(bytes))?;
            Ok(BqValue::BigNumeric(Box::new(bn)))
        }
        TAG_STRING => Ok(BqValue::String(r.read_string()?)),
        TAG_STRING_CI => Ok(BqValue::StringCi(r.read_string()?)),
        TAG_BYTES => {
            let len = r.read_len()?;
            Ok(BqValue::Bytes(r.read_bytes(len)?.to_vec()))
        }
        TAG_DATE => {
            let days = r.read_i32()?;
            let d = NaiveDate::from_num_days_from_ce_opt(days)
                .ok_or_else(|| BqError::internal("Invalid DATE in RowChunk"))?;
            Ok(BqValue::Date(d))
        }
        TAG_DATETIME => {
            let days = r.read_i32()?;
            let secs = r.read_u32()?;
            let nanos = r.read_u32()?;
            let d = NaiveDate::from_num_days_from_ce_opt(days)
                .ok_or_else(|| BqError::internal("Invalid DATETIME date in RowChunk"))?;
            let t = NaiveTime::from_num_seconds_from_midnight_opt(secs, nanos)
                .ok_or_else(|| BqError::internal("Invalid DATETIME time in RowChunk"))?;
            Ok(BqValue::Datetime(NaiveDateTime::new(d, t)))
        }
        TAG_TIME => {
            let secs = r.read_u32()?;
            let nanos = r.read_u32()?;
            let t = NaiveTime::from_num_seconds_from_midnight_opt(secs, nanos)
                .ok_or_else(|| BqError::internal("Invalid TIME in RowChunk"))?;
            Ok(BqValue::Time(t))
        }
        TAG_TIMESTAMP => Ok(BqValue::Timestamp(r.read_timestamp()?)),
        TAG_INTERVAL | TAG_INTERVAL_NANOS => {
            let months = r.read_i32()?;
            let days = r.read_i32()?;
            let micros = r.read_i64()?;
            let mut interval = BqInterval::new(months, days, micros);
            if tag == TAG_INTERVAL_NANOS {
                interval.nanos = r.read_i16()?;
            }
            Ok(BqValue::Interval(interval))
        }
        TAG_JSON => {
            let len = r.read_len()?;
            let bytes = r.read_bytes(len)?;
            let val: serde_json::Value = serde_json::from_slice(bytes)
                .map_err(|e| BqError::internal(format!("Invalid JSON cell in RowChunk: {e}")))?;
            Ok(BqValue::Json(Arc::new(val)))
        }
        TAG_GEOGRAPHY => Ok(BqValue::Geography(r.read_string()?)),
        TAG_RANGE => decode_range(r, depth),
        TAG_ARRAY => {
            let len = r.read_len()?;
            let mut items = Vec::with_capacity(len.min(256));
            for _ in 0..len {
                items.push(decode_value(r, depth + 1)?);
            }
            Ok(BqValue::Array(items))
        }
        TAG_STRUCT => decode_struct(r, depth),
        tag => Err(BqError::internal(format!(
            "Unknown RowChunk value tag: {tag}"
        ))),
    }
}

fn decode_range(r: &mut Reader<'_>, depth: usize) -> BqResult<BqValue> {
    let elem_type = match r.read_u8()? {
        0 => RangeElementType::Date,
        1 => RangeElementType::Datetime,
        2 => RangeElementType::Timestamp,
        other => {
            return Err(BqError::internal(format!(
                "Unknown RANGE element type tag: {other}"
            )));
        }
    };
    let start = if r.read_u8()? == 0 {
        None
    } else {
        Some(decode_value(r, depth + 1)?)
    };
    let end = if r.read_u8()? == 0 {
        None
    } else {
        Some(decode_value(r, depth + 1)?)
    };
    Ok(BqValue::Range(Box::new(BqRange {
        elem_type,
        start,
        end,
    })))
}

fn decode_struct(r: &mut Reader<'_>, depth: usize) -> BqResult<BqValue> {
    let len = r.read_len()?;
    let mut fields = Vec::with_capacity(len.min(64));
    for _ in 0..len {
        let name = if r.read_u8()? == 0 {
            None
        } else {
            Some(r.read_string()?)
        };
        let value = decode_value(r, depth + 1)?;
        fields.push(BqStructFieldValue { name, value });
    }
    Ok(BqValue::Struct(fields))
}
