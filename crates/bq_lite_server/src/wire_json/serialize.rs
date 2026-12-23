use std::fmt;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use bq_lite_core::{BqType, BqValue, QueryColumn};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};

use super::WireFormatOptions;

/// Zero-DOM `serde::Serialize` wrapper emitting `BigQuery` REST v2 `[{"f": [{"v": ...}]}]`.
#[derive(Debug)]
pub struct WireRows<'a> {
    cols: &'a [QueryColumn],
    rows: &'a [Vec<BqValue>],
    opts: WireFormatOptions,
}

impl<'a> WireRows<'a> {
    #[must_use]
    pub const fn new(
        cols: &'a [QueryColumn],
        rows: &'a [Vec<BqValue>],
        opts: WireFormatOptions,
    ) -> Self {
        Self { cols, rows, opts }
    }
}

impl Serialize for WireRows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.rows.len()))?;
        for row in self.rows {
            seq.serialize_element(&WireRow {
                cols: self.cols,
                row,
                opts: self.opts,
            })?;
        }
        seq.end()
    }
}

struct WireRow<'a> {
    cols: &'a [QueryColumn],
    row: &'a [BqValue],
    opts: WireFormatOptions,
}

impl Serialize for WireRow<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(
            "f",
            &WireRowCells {
                cols: self.cols,
                row: self.row,
                opts: self.opts,
            },
        )?;
        map.end()
    }
}

struct WireRowCells<'a> {
    cols: &'a [QueryColumn],
    row: &'a [BqValue],
    opts: WireFormatOptions,
}

impl Serialize for WireRowCells<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.row.len()))?;
        for (i, val) in self.row.iter().enumerate() {
            let ty = self.cols.get(i).map(|c| &c.ty);
            seq.serialize_element(&WireCell {
                val,
                ty,
                opts: self.opts,
            })?;
        }
        seq.end()
    }
}

struct WireCell<'a> {
    val: &'a BqValue,
    ty: Option<&'a BqType>,
    opts: WireFormatOptions,
}

impl Serialize for WireCell<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(
            "v",
            &WireVal {
                val: self.val,
                ty: self.ty,
                opts: self.opts,
            },
        )?;
        map.end()
    }
}

struct WireVal<'a> {
    val: &'a BqValue,
    ty: Option<&'a BqType>,
    opts: WireFormatOptions,
}

impl Serialize for WireVal<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.val {
            BqValue::Null => {
                if matches!(self.ty, Some(BqType::Array(_))) {
                    serializer.serialize_seq(Some(0))?.end()
                } else {
                    serializer.serialize_none()
                }
            }
            BqValue::Bool(b) => serializer.serialize_str(if *b { "true" } else { "false" }),
            BqValue::Int64(n) => serializer.collect_str(n),
            BqValue::Float64(f) => serialize_float64(*f, serializer),
            BqValue::Numeric(n) => serializer.collect_str(n),
            BqValue::BigNumeric(bn) => serializer.collect_str(bn),
            BqValue::String(s) | BqValue::Geography(s) => serializer.serialize_str(s),
            BqValue::Bytes(b) => serializer.serialize_str(&BASE64.encode(b)),
            BqValue::Date(d) => serializer.collect_str(&d.format("%Y-%m-%d")),
            BqValue::Datetime(dt) => serializer.collect_str(&dt.format("%Y-%m-%dT%H:%M:%S%.6f")),
            BqValue::Time(t) => serializer.collect_str(&t.format("%H:%M:%S%.6f")),
            BqValue::Timestamp(ts) => {
                serialize_timestamp(ts.timestamp_micros(), self.opts, serializer)
            }
            BqValue::Interval(iv) => serializer.collect_str(iv),
            BqValue::Json(j) => serializer.collect_str(j),
            BqValue::Range(r) => serializer.collect_str(&RangeDisplay {
                start: r.start.as_ref(),
                end: r.end.as_ref(),
                opts: self.opts,
            }),
            BqValue::Array(items) => {
                let elem_ty = match self.ty {
                    Some(BqType::Array(inner)) => Some(inner.as_ref()),
                    _ => None,
                };
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for el in items {
                    seq.serialize_element(&WireCell {
                        val: el,
                        ty: elem_ty,
                        opts: self.opts,
                    })?;
                }
                seq.end()
            }
            BqValue::Struct(fields) => {
                let sub_ty = match self.ty {
                    Some(BqType::Struct(sf)) => Some(sf.as_slice()),
                    _ => None,
                };
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry(
                    "f",
                    &WireStructCells {
                        fields,
                        sub_ty,
                        opts: self.opts,
                    },
                )?;
                map.end()
            }
        }
    }
}

struct WireStructCells<'a> {
    fields: &'a [bq_lite_core::BqStructFieldValue],
    sub_ty: Option<&'a [bq_lite_core::StructField]>,
    opts: WireFormatOptions,
}

impl Serialize for WireStructCells<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.fields.len()))?;
        for (i, f) in self.fields.iter().enumerate() {
            let fty = self.sub_ty.and_then(|s| s.get(i)).map(|sf| &sf.ty);
            seq.serialize_element(&WireCell {
                val: &f.value,
                ty: fty,
                opts: self.opts,
            })?;
        }
        seq.end()
    }
}

fn serialize_float64<S: Serializer>(f: f64, serializer: S) -> Result<S::Ok, S::Error> {
    if f.is_nan() {
        serializer.serialize_str("NaN")
    } else if f.is_infinite() {
        serializer.serialize_str(if f.is_sign_positive() {
            "Infinity"
        } else {
            "-Infinity"
        })
    } else {
        serializer.collect_str(&f)
    }
}

fn serialize_timestamp<S: Serializer>(
    micros: i64,
    opts: WireFormatOptions,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if opts.use_int64_timestamp {
        return serializer.collect_str(&micros);
    }
    let sign = if micros < 0 { "-" } else { "" };
    let abs = micros.unsigned_abs();
    let secs = abs / 1_000_000;
    let rem = abs % 1_000_000;
    if rem == 0 {
        serializer.serialize_str(&format!("{sign}{secs}"))
    } else {
        let s = format!("{sign}{secs}.{rem:06}");
        serializer.serialize_str(s.trim_end_matches('0'))
    }
}

struct RangeDisplay<'a> {
    start: Option<&'a BqValue>,
    end: Option<&'a BqValue>,
    opts: WireFormatOptions,
}

impl fmt::Display for RangeDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let start = super::format_range_bound(self.start, self.opts);
        let end = super::format_range_bound(self.end, self.opts);
        write!(f, "[{start}, {end})")
    }
}

#[cfg(test)]
mod tests {
    use bq_lite_core::{
        BqNumeric, BqRange, BqStructFieldValue, BqType, BqValue, QueryColumn, RangeElementType,
        StructField,
    };
    use chrono::{DateTime, NaiveDate, NaiveTime};

    use super::*;
    use crate::wire_json::encode_rows_with_options;

    #[test]
    fn wire_rows_matches_dom_encoder_byte_for_byte() {
        let cols = vec![
            QueryColumn::new("n", BqType::Int64),
            QueryColumn::new("f", BqType::Float64),
            QueryColumn::new("b", BqType::Bool),
            QueryColumn::new("s", BqType::String),
            QueryColumn::new("by", BqType::Bytes),
            QueryColumn::new("d", BqType::Date),
            QueryColumn::new("t", BqType::Time),
            QueryColumn::new("ts", BqType::Timestamp),
            QueryColumn::new("num", BqType::Numeric),
            QueryColumn::new("arr", BqType::Array(Box::new(BqType::Int64))),
            QueryColumn::new(
                "st",
                BqType::Struct(vec![StructField::named("a", BqType::String)]),
            ),
            QueryColumn::new("rng", BqType::Range(RangeElementType::Date)),
        ];
        let d = NaiveDate::from_ymd_opt(2025, 3, 15).unwrap();
        let t = NaiveTime::from_hms_micro_opt(12, 34, 56, 789_000).unwrap();
        let ts = DateTime::from_timestamp_micros(1_700_000_000_123_400).unwrap();
        let rows = vec![
            vec![
                BqValue::Int64(42),
                BqValue::Float64(3.5),
                BqValue::Bool(true),
                BqValue::String("hello \"world\"".to_owned()),
                BqValue::Bytes(vec![1, 2, 3]),
                BqValue::Date(d),
                BqValue::Time(t),
                BqValue::Timestamp(ts),
                BqValue::Numeric(BqNumeric::from_i64(123)),
                BqValue::Array(vec![BqValue::Int64(1), BqValue::Null]),
                BqValue::Struct(vec![BqStructFieldValue {
                    name: Some("a".to_owned()),
                    value: BqValue::String("x".to_owned()),
                }]),
                BqValue::Range(Box::new(BqRange {
                    elem_type: RangeElementType::Date,
                    start: Some(BqValue::Date(d)),
                    end: None,
                })),
            ],
            vec![
                BqValue::Null,
                BqValue::Float64(f64::NAN),
                BqValue::Bool(false),
                BqValue::Null,
                BqValue::Null,
                BqValue::Null,
                BqValue::Null,
                BqValue::Timestamp(DateTime::from_timestamp_micros(1_700_000_000_000_000).unwrap()),
                BqValue::Null,
                BqValue::Null,
                BqValue::Null,
                BqValue::Null,
            ],
        ];
        for use_int64_timestamp in [false, true] {
            let opts = WireFormatOptions {
                use_int64_timestamp,
            };
            let dom = serde_json::to_string(&encode_rows_with_options(&cols, &rows, opts)).unwrap();
            let direct = serde_json::to_string(&WireRows::new(&cols, &rows, opts)).unwrap();
            assert_eq!(direct, dom);
        }
    }
}
