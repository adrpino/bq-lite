mod decode;
mod serialize;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use bq_lite_core::catalog::ColumnSchema;
use bq_lite_core::{BqError, BqType, BqValue, QueryColumn, RangeElementType};
use serde_json::{json, Map, Value as JsonValue};

pub use decode::{
    decode_insert_all_value, decode_range_str, decode_schema_fields, decode_wire_fv_value,
};
pub use serialize::WireRows;

/// Serializes `BqError` using Google Cloud's standard `BigQuery` JSON error envelope.
pub fn bq_error_response(err: &BqError) -> Response {
    let status =
        StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = json!({
        "error": {
            "code": err.http_status(),
            "message": err.message,
            "errors": [{
                "message": err.message,
                "domain": "global",
                "reason": err.api_reason(),
            }],
            "status": err.api_status(),
        }
    });
    (status, Json(body)).into_response()
}

/// Encodes `QueryColumn`s into `BigQuery` REST v2 `TableSchema` JSON (`{"fields": [...]}`).
#[must_use]
pub fn encode_schema(cols: &[QueryColumn]) -> JsonValue {
    let fields: Vec<JsonValue> = cols
        .iter()
        .map(|c| encode_field_schema(&c.name, &c.ty, true))
        .collect();
    json!({ "fields": fields })
}

/// Encodes `ColumnSchema`s into `BigQuery` REST v2 `TableSchema` JSON.
#[must_use]
pub fn encode_table_schema(cols: &[ColumnSchema]) -> JsonValue {
    let fields: Vec<JsonValue> = cols
        .iter()
        .map(|c| encode_field_schema(&c.name, &c.ty, c.nullable))
        .collect();
    json!({ "fields": fields })
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Remaining scalar BqTypes have no nested subfields"
)]
fn encode_field_schema(name: &str, ty: &BqType, nullable: bool) -> JsonValue {
    let (mode, inner_ty) = match ty {
        BqType::Array(inner) => ("REPEATED", inner.as_ref()),
        _ => (if nullable { "NULLABLE" } else { "REQUIRED" }, ty),
    };
    let mut obj = Map::new();
    obj.insert("name".to_owned(), json!(name));
    obj.insert("type".to_owned(), json!(inner_ty.rest_type_name()));
    obj.insert("mode".to_owned(), json!(mode));
    if let BqType::Struct(subfields) = inner_ty {
        let children: Vec<JsonValue> = subfields
            .iter()
            .enumerate()
            .map(|(i, sf)| {
                let fname = sf.name.clone().unwrap_or_else(|| format!("f{i}_"));
                encode_field_schema(&fname, &sf.ty, true)
            })
            .collect();
        obj.insert("fields".to_owned(), JsonValue::Array(children));
    } else if let BqType::Range(elem) = inner_ty {
        obj.insert(
            "rangeElementType".to_owned(),
            json!({ "type": range_elem_rest_name(*elem) }),
        );
    }
    JsonValue::Object(obj)
}

const fn range_elem_rest_name(elem: RangeElementType) -> &'static str {
    match elem {
        RangeElementType::Date => "DATE",
        RangeElementType::Datetime => "DATETIME",
        RangeElementType::Timestamp => "TIMESTAMP",
    }
}

/// Wire formatting options matching `BigQuery` REST v2 `DataFormatOptions`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WireFormatOptions {
    pub use_int64_timestamp: bool,
}

/// Encodes rows into `BigQuery` REST v2 `[{"f": [{"v": ...}, ...]}]` format.
#[must_use]
pub fn encode_rows(cols: &[QueryColumn], rows: &[Vec<BqValue>]) -> Vec<JsonValue> {
    encode_rows_with_options(cols, rows, WireFormatOptions::default())
}

/// Encodes rows into `BigQuery` REST v2 `[{"f": [{"v": ...}, ...]}]` format honoring `opts`.
#[must_use]
pub fn encode_rows_with_options(
    cols: &[QueryColumn],
    rows: &[Vec<BqValue>],
    opts: WireFormatOptions,
) -> Vec<JsonValue> {
    rows.iter()
        .map(|row| {
            let cells: Vec<JsonValue> = row
                .iter()
                .enumerate()
                .map(|(i, val)| {
                    let ty = cols.get(i).map(|c| &c.ty);
                    json!({ "v": encode_wire_value_with_options(val, ty, opts) })
                })
                .collect();
            json!({ "f": cells })
        })
        .collect()
}

/// Encodes a single `BqValue` into its `BigQuery` REST v2 `f`/`v` wire JSON representation.
#[must_use]
pub fn encode_wire_value(val: &BqValue, ty: Option<&BqType>) -> JsonValue {
    encode_wire_value_with_options(val, ty, WireFormatOptions::default())
}

/// Encodes a single `BqValue` into `BigQuery` REST v2 `f`/`v` wire JSON honoring `opts`.
#[must_use]
pub fn encode_wire_value_with_options(
    val: &BqValue,
    ty: Option<&BqType>,
    opts: WireFormatOptions,
) -> JsonValue {
    match val {
        BqValue::Null => {
            if matches!(ty, Some(BqType::Array(_))) {
                JsonValue::Array(Vec::new())
            } else {
                JsonValue::Null
            }
        }
        BqValue::Bool(b) => json!(if *b { "true" } else { "false" }),
        BqValue::Int64(n) => json!(n.to_string()),
        BqValue::Float64(f) => encode_float64(*f),
        BqValue::Numeric(n) => json!(n.to_string()),
        BqValue::BigNumeric(bn) => json!(bn.to_string()),
        BqValue::String(s) | BqValue::Geography(s) => json!(s),
        BqValue::Bytes(b) => json!(BASE64.encode(b)),
        BqValue::Date(d) => json!(d.format("%Y-%m-%d").to_string()),
        BqValue::Datetime(dt) => json!(dt.format("%Y-%m-%dT%H:%M:%S%.6f").to_string()),
        BqValue::Time(t) => json!(t.format("%H:%M:%S%.6f").to_string()),
        BqValue::Timestamp(ts) => encode_timestamp_wire(ts.timestamp_micros(), opts),
        BqValue::Interval(iv) => json!(iv.to_string()),
        BqValue::Json(j) => json!(j.to_string()),
        BqValue::Range(r) => {
            let start = format_range_bound(r.start.as_ref(), opts);
            let end = format_range_bound(r.end.as_ref(), opts);
            json!(format!("[{start}, {end})"))
        }
        BqValue::Array(items) => {
            let elem_ty = match ty {
                Some(BqType::Array(inner)) => Some(inner.as_ref()),
                _ => None,
            };
            let arr: Vec<JsonValue> = items
                .iter()
                .map(|el| json!({ "v": encode_wire_value_with_options(el, elem_ty, opts) }))
                .collect();
            JsonValue::Array(arr)
        }
        BqValue::Struct(fields) => {
            let sub_ty = match ty {
                Some(BqType::Struct(sf)) => Some(sf.as_slice()),
                _ => None,
            };
            let cells: Vec<JsonValue> = fields
                .iter()
                .enumerate()
                .map(|(i, f)| {
                    let fty = sub_ty.and_then(|s| s.get(i)).map(|sf| &sf.ty);
                    json!({ "v": encode_wire_value_with_options(&f.value, fty, opts) })
                })
                .collect();
            json!({ "f": cells })
        }
    }
}

fn encode_float64(f: f64) -> JsonValue {
    if f.is_nan() {
        json!("NaN")
    } else if f.is_infinite() {
        json!(if f.is_sign_positive() {
            "Infinity"
        } else {
            "-Infinity"
        })
    } else {
        json!(f.to_string())
    }
}

fn encode_timestamp_wire(micros: i64, opts: WireFormatOptions) -> JsonValue {
    if opts.use_int64_timestamp {
        return json!(micros.to_string());
    }
    let sign = if micros < 0 { "-" } else { "" };
    let abs = micros.unsigned_abs();
    let secs = abs / 1_000_000;
    let rem = abs % 1_000_000;
    if rem == 0 {
        json!(format!("{sign}{secs}"))
    } else {
        let s = format!("{sign}{secs}.{rem:06}");
        json!(s.trim_end_matches('0'))
    }
}

fn format_range_bound(bound: Option<&BqValue>, opts: WireFormatOptions) -> String {
    let Some(val) = bound else {
        return "UNBOUNDED".to_owned();
    };
    let encoded = encode_wire_value_with_options(val, None, opts);
    if let JsonValue::String(s) = encoded {
        s
    } else {
        encoded.to_string()
    }
}
