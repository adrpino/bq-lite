use serde_json::Value as JsonValue;

use crate::error::{BqError, BqResult};
use crate::types::BqValue;

use super::chunk_bin::{decode_row_chunk_bin, encode_row_chunk_bin, BIN_MAGIC};
use super::RowChunk;

/// Default maximum number of rows stored in a single immutable [`RowChunk`].
pub(crate) const MAX_CHUNK_ROWS: usize = 4_096;

/// Default soft byte budget per [`RowChunk`] before splitting into a new chunk (4 MiB).
pub(crate) const MAX_CHUNK_BYTES: usize = 4 * 1024 * 1024;

/// Compresses a [`RowChunk`] into a Snappy-compressed binary byte buffer.
pub(crate) fn encode_chunk(chunk: &RowChunk) -> BqResult<Vec<u8>> {
    let raw = encode_row_chunk_bin(chunk)?;
    snap::raw::Encoder::new()
        .compress_vec(&raw)
        .map_err(|e| BqError::internal(format!("Failed to compress RowChunk: {e}")))
}

/// Decompresses and decodes a [`RowChunk`] previously produced by [`encode_chunk`],
/// falling back to legacy JSON decoding for pre-existing persisted chunks.
pub(crate) fn decode_chunk(compressed: &[u8]) -> BqResult<RowChunk> {
    let raw = snap::raw::Decoder::new()
        .decompress_vec(compressed)
        .map_err(|e| BqError::internal(format!("Failed to decompress RowChunk: {e}")))?;
    if raw.starts_with(BIN_MAGIC) {
        return decode_row_chunk_bin(&raw);
    }
    serde_json::from_slice(&raw)
        .map_err(|e| BqError::internal(format!("Failed to deserialize RowChunk: {e}")))
}

/// Estimates heap memory used by a single row for chunk splitting and LRU budgeting.
#[must_use]
pub(crate) fn estimate_row_bytes(row: &[BqValue]) -> usize {
    let base = size_of::<Vec<BqValue>>();
    row.iter()
        .fold(base, |acc, v| acc.saturating_add(estimate_value_bytes(v)))
}

/// Estimates heap memory used by an entire [`RowChunk`].
#[must_use]
pub(crate) fn estimate_chunk_bytes(chunk: &RowChunk) -> usize {
    chunk.rows.iter().fold(size_of::<RowChunk>(), |acc, r| {
        acc.saturating_add(estimate_row_bytes(r))
    })
}

fn estimate_value_bytes(val: &BqValue) -> usize {
    let base = size_of::<BqValue>();
    match val {
        BqValue::Null
        | BqValue::Bool(_)
        | BqValue::Int64(_)
        | BqValue::Float64(_)
        | BqValue::Numeric(_)
        | BqValue::Date(_)
        | BqValue::Datetime(_)
        | BqValue::Time(_)
        | BqValue::Timestamp(_)
        | BqValue::Interval(_) => base,
        BqValue::BigNumeric(_) => base.saturating_add(64),
        BqValue::String(s) | BqValue::StringCi(s) | BqValue::Geography(s) => {
            base.saturating_add(s.capacity())
        }
        BqValue::Bytes(b) => base.saturating_add(b.capacity()),
        BqValue::Json(j) => base.saturating_add(estimate_json_bytes(j, 0)),
        BqValue::Range(r) => {
            let s = r.start.as_ref().map_or(0, estimate_value_bytes);
            let e = r.end.as_ref().map_or(0, estimate_value_bytes);
            base.saturating_add(32).saturating_add(s).saturating_add(e)
        }
        BqValue::Array(items) => items.iter().fold(base, |acc, item| {
            acc.saturating_add(estimate_value_bytes(item))
        }),
        BqValue::Struct(fields) => fields.iter().fold(base, |acc, f| {
            let name_bytes = f.name.as_ref().map_or(0, String::capacity);
            acc.saturating_add(name_bytes)
                .saturating_add(estimate_value_bytes(&f.value))
        }),
    }
}

fn estimate_json_bytes(val: &JsonValue, depth: usize) -> usize {
    let base = size_of::<JsonValue>();
    if depth > 64 {
        return base;
    }
    match val {
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) => base,
        JsonValue::String(s) => base.saturating_add(s.capacity()),
        JsonValue::Array(items) => items.iter().fold(base, |acc, el| {
            acc.saturating_add(estimate_json_bytes(el, depth + 1))
        }),
        JsonValue::Object(map) => map.iter().fold(base, |acc, (k, v)| {
            acc.saturating_add(k.capacity())
                .saturating_add(48)
                .saturating_add(estimate_json_bytes(v, depth + 1))
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::Utc;

    use super::*;

    #[test]
    fn encode_decode_chunk_roundtrips_and_compresses_json_rows() {
        let big_json = serde_json::json!({
            "doc_id": "1",
            "note": "lorem ipsum ".repeat(200),
            "items": (0..10).map(|i| serde_json::json!({"id": i, "val": "repeated"})).collect::<Vec<_>>()
        });
        let rows: Vec<Vec<BqValue>> = (0..32)
            .map(|i| {
                vec![
                    BqValue::Int64(i),
                    BqValue::String("production".to_owned()),
                    BqValue::Json(Arc::new(big_json.clone())),
                ]
            })
            .collect();
        let chunk = RowChunk {
            rows,
            ingested_at: Utc::now(),
        };
        let raw_est = estimate_chunk_bytes(&chunk);
        let compressed = encode_chunk(&chunk).unwrap();
        assert!(
            compressed.len() * 4 < raw_est,
            "expected >4x compression on repetitive JSON chunk, got compressed={} vs raw_est={}",
            compressed.len(),
            raw_est
        );
        let decoded = decode_chunk(&compressed).unwrap();
        assert_eq!(decoded, chunk);
    }

    #[test]
    fn encode_decode_preserves_nonfinite_float64_bits() {
        let ts = Utc::now();
        let chunk = RowChunk {
            rows: vec![vec![
                BqValue::Float64(f64::NAN),
                BqValue::Float64(f64::INFINITY),
                BqValue::Float64(f64::NEG_INFINITY),
                BqValue::Float64(-0.0_f64),
                BqValue::Float64(0.0_f64),
            ]],
            ingested_at: ts,
        };
        let compressed = encode_chunk(&chunk).unwrap();
        let decoded = decode_chunk(&compressed).unwrap();
        assert_eq!(decoded.ingested_at, ts);
        let r0 = &decoded.rows[0];
        assert!(matches!(r0[0], BqValue::Float64(f) if f.is_nan()));
        assert!(matches!(r0[1], BqValue::Float64(f) if f.is_infinite() && f.is_sign_positive()));
        assert!(matches!(r0[2], BqValue::Float64(f) if f.is_infinite() && f.is_sign_negative()));
        assert!(matches!(r0[3], BqValue::Float64(f) if f == 0.0 && f.is_sign_negative()));
        assert!(matches!(r0[4], BqValue::Float64(f) if f == 0.0 && f.is_sign_positive()));
    }

    #[test]
    fn encode_decode_preserves_all_bq_value_variants() {
        use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
        use num_bigint::BigInt;

        use crate::types::{
            BqBigNumeric, BqInterval, BqNumeric, BqRange, BqStructFieldValue, RangeElementType,
        };

        let d = NaiveDate::from_ymd_opt(2025, 3, 15).unwrap();
        let t = NaiveTime::from_hms_micro_opt(12, 34, 56, 789_012).unwrap();
        let dt = NaiveDateTime::new(d, t);
        let ts = Utc::now();

        let chunk = RowChunk {
            rows: vec![vec![
                BqValue::Null,
                BqValue::Bool(true),
                BqValue::Bool(false),
                BqValue::Int64(-42),
                BqValue::Numeric(BqNumeric::from_scaled(123_456_789_000).unwrap()),
                BqValue::BigNumeric(Box::new(
                    BqBigNumeric::from_scaled(BigInt::from(-987_654_321_i64)).unwrap(),
                )),
                BqValue::String("hello 🌍".to_owned()),
                BqValue::Bytes(vec![0, 1, 255]),
                BqValue::Date(d),
                BqValue::Datetime(dt),
                BqValue::Time(t),
                BqValue::Timestamp(ts),
                BqValue::Interval(BqInterval::new(1, 2, -3_000_000)),
                BqValue::Interval(BqInterval {
                    nanos: -7,
                    ..BqInterval::new(1, 2, -3_000_000)
                }),
                BqValue::Json(Arc::new(serde_json::json!({"k": [1, true, null]}))),
                BqValue::Geography("POINT(1 2)".to_owned()),
                BqValue::Range(Box::new(BqRange {
                    elem_type: RangeElementType::Date,
                    start: Some(BqValue::Date(d)),
                    end: None,
                })),
                BqValue::Array(vec![BqValue::Int64(1), BqValue::Float64(f64::INFINITY)]),
                BqValue::Struct(vec![
                    BqStructFieldValue {
                        name: Some("inf".to_owned()),
                        value: BqValue::Float64(f64::NEG_INFINITY),
                    },
                    BqStructFieldValue {
                        name: None,
                        value: BqValue::Int64(7),
                    },
                ]),
            ]],
            ingested_at: ts,
        };

        let compressed = encode_chunk(&chunk).unwrap();
        let decoded = decode_chunk(&compressed).unwrap();
        assert_eq!(decoded, chunk);
    }

    #[test]
    fn decode_chunk_supports_legacy_snappy_json_format() {
        let chunk = RowChunk {
            rows: vec![vec![
                BqValue::Int64(99),
                BqValue::String("legacy".to_owned()),
                BqValue::Float64(3.25),
            ]],
            ingested_at: Utc::now(),
        };
        let legacy_json = serde_json::to_vec(&chunk).unwrap();
        let legacy_compressed = snap::raw::Encoder::new()
            .compress_vec(&legacy_json)
            .unwrap();
        let decoded = decode_chunk(&legacy_compressed).unwrap();
        assert_eq!(decoded, chunk);
    }
}
