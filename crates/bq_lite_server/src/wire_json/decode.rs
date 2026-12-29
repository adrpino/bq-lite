use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use bq_lite_core::catalog::ColumnSchema;
use bq_lite_core::{
    parse_interval, BqBigNumeric, BqError, BqNumeric, BqRange, BqResult, BqStructFieldValue,
    BqType, BqValue, RangeElementType, StructField,
};
use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use serde_json::Value as JsonValue;

/// Decodes a `BigQuery` REST v2 `f`/`v` wire JSON value back into a `BqValue`.
pub fn decode_wire_fv_value(val: &JsonValue, ty: &BqType) -> BqResult<BqValue> {
    if val.is_null() {
        return Ok(if matches!(ty, BqType::Array(_)) {
            BqValue::Array(Vec::new())
        } else {
            BqValue::Null
        });
    }
    match ty {
        BqType::UntypedNull => Ok(BqValue::Null),
        BqType::Bool => decode_bool(val),
        BqType::Int64 => decode_int64(val),
        BqType::Float64 => decode_float64(val),
        BqType::Numeric => decode_numeric(val),
        BqType::BigNumeric => decode_bignumeric(val),
        BqType::String => Ok(BqValue::String(decode_str(val, "STRING")?)),
        BqType::StringCi => Ok(BqValue::StringCi(decode_str(val, "STRING")?)),
        BqType::Geography => Ok(BqValue::Geography(decode_str(val, "GEOGRAPHY")?)),
        BqType::Bytes => {
            let s = decode_str(val, "BYTES")?;
            BASE64
                .decode(s.as_bytes())
                .map(BqValue::Bytes)
                .map_err(|e| BqError::invalid_argument(format!("Invalid base64: {e}")))
        }
        BqType::Date => {
            let s = decode_str(val, "DATE")?;
            NaiveDate::parse_from_str(&s, "%Y-%m-%d")
                .map(BqValue::Date)
                .map_err(|_| BqError::invalid_argument(format!("Invalid DATE '{s}'")))
        }
        BqType::Datetime => {
            let s = decode_str(val, "DATETIME")?;
            NaiveDateTime::parse_from_str(&s, "%Y-%m-%dT%H:%M:%S%.f")
                .or_else(|_| NaiveDateTime::parse_from_str(&s, "%Y-%m-%d %H:%M:%S%.f"))
                .or_else(|_| NaiveDateTime::parse_from_str(&s, "%Y-%m-%dT%H:%M:%S"))
                .or_else(|_| NaiveDateTime::parse_from_str(&s, "%Y-%m-%d %H:%M:%S"))
                .map(BqValue::Datetime)
                .map_err(|_| BqError::invalid_argument(format!("Invalid DATETIME '{s}'")))
        }
        BqType::Time => {
            let s = decode_str(val, "TIME")?;
            NaiveTime::parse_from_str(&s, "%H:%M:%S%.f")
                .or_else(|_| NaiveTime::parse_from_str(&s, "%H:%M:%S"))
                .map(BqValue::Time)
                .map_err(|_| BqError::invalid_argument(format!("Invalid TIME '{s}'")))
        }
        BqType::Timestamp => decode_timestamp(val),
        BqType::Json => {
            let j = if let Some(s) = val.as_str() {
                serde_json::from_str::<JsonValue>(s)
                    .map_err(|e| BqError::invalid_argument(format!("Invalid JSON: {e}")))?
            } else {
                val.clone()
            };
            Ok(BqValue::Json(std::sync::Arc::new(j)))
        }
        BqType::Array(inner) => decode_fv_array(val, inner),
        BqType::Struct(fields) => decode_fv_struct(val, fields),
        BqType::Range(elem) => decode_range_value(val, *elem),
        BqType::Interval => {
            let s = decode_str(val, "INTERVAL")?;
            parse_interval(&s)
                .map(BqValue::Interval)
                .map_err(|e| BqError::invalid_argument(e.message))
        }
    }
}

/// Decodes a standard JSON cell from `tabledata.insertAll` (supports raw JSON values as well as strings).
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Remaining scalar BqTypes decode via wire_fv_value"
)]
pub fn decode_insert_all_value(val: &JsonValue, ty: &BqType) -> BqResult<BqValue> {
    if val.is_null() {
        return Ok(if matches!(ty, BqType::Array(_)) {
            BqValue::Array(Vec::new())
        } else {
            BqValue::Null
        });
    }
    match ty {
        BqType::Array(inner) => {
            let arr = val.as_array().ok_or_else(|| {
                BqError::invalid_argument("Expected JSON array for REPEATED column")
            })?;
            let items = arr
                .iter()
                .map(|el| decode_insert_all_value(el, inner))
                .collect::<BqResult<Vec<_>>>()?;
            Ok(BqValue::Array(items))
        }
        BqType::Struct(fields) => {
            let obj = val.as_object().ok_or_else(|| {
                BqError::invalid_argument("Expected JSON object for RECORD column")
            })?;
            let mut out = Vec::with_capacity(fields.len());
            for sf in fields {
                let fname = sf.name.as_deref().unwrap_or("");
                let raw = obj
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(fname))
                    .map_or(&JsonValue::Null, |(_, v)| v);
                out.push(BqStructFieldValue {
                    name: sf.name.clone(),
                    value: decode_insert_all_value(raw, &sf.ty)?,
                });
            }
            Ok(BqValue::Struct(out))
        }
        _ => decode_wire_fv_value(val, ty),
    }
}

/// Parses `BigQuery` REST `TableSchema.fields` JSON array into `Vec<ColumnSchema>`.
pub fn decode_schema_fields(fields_json: &[JsonValue]) -> BqResult<Vec<ColumnSchema>> {
    fields_json.iter().map(decode_single_field_schema).collect()
}

/// Parses a `BigQuery` `RANGE` literal string `"[lower, upper)"` into a `BqValue::Range`.
pub fn decode_range_str(s: &str, elem: RangeElementType) -> BqResult<BqValue> {
    let trimmed = s.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(')'))
        .ok_or_else(|| {
            BqError::invalid_argument(format!(
                "Invalid RANGE literal '{s}': expected '[start, end)'"
            ))
        })?;
    let (raw_start, raw_end) = inner.split_once(',').ok_or_else(|| {
        BqError::invalid_argument(format!(
            "Invalid RANGE literal '{s}': missing comma separator"
        ))
    })?;
    let elem_ty = elem.to_bq_type();
    let start = decode_range_bound_str(raw_start.trim(), &elem_ty)?;
    let end = decode_range_bound_str(raw_end.trim(), &elem_ty)?;
    BqRange::new(elem, start, end).map(|r| BqValue::Range(Box::new(r)))
}

fn decode_range_bound_str(s: &str, elem_ty: &BqType) -> BqResult<Option<BqValue>> {
    if s.is_empty() || s.eq_ignore_ascii_case("UNBOUNDED") || s.eq_ignore_ascii_case("NULL") {
        return Ok(None);
    }
    decode_wire_fv_value(&JsonValue::String(s.to_owned()), elem_ty).map(Some)
}

fn decode_range_value(val: &JsonValue, elem: RangeElementType) -> BqResult<BqValue> {
    if let Some(s) = val.as_str() {
        return decode_range_str(s, elem);
    }
    let obj = val.as_object().ok_or_else(|| {
        BqError::invalid_argument("Expected RANGE string '[start, end)' or object {start, end}")
    })?;
    let elem_ty = elem.to_bq_type();
    let parse_bound = |key: &str| -> BqResult<Option<BqValue>> {
        let Some(v) = obj.get(key) else {
            return Ok(None);
        };
        if v.is_null() {
            return Ok(None);
        }
        if let Some(s) = v.as_str() {
            if s.eq_ignore_ascii_case("UNBOUNDED") || s.eq_ignore_ascii_case("NULL") {
                return Ok(None);
            }
        }
        decode_wire_fv_value(v, &elem_ty).map(Some)
    };
    let start = parse_bound("start")?;
    let end = parse_bound("end")?;
    BqRange::new(elem, start, end).map(|r| BqValue::Range(Box::new(r)))
}

fn decode_single_field_schema(val: &JsonValue) -> BqResult<ColumnSchema> {
    let obj = val
        .as_object()
        .ok_or_else(|| BqError::invalid_argument("Schema field must be a JSON object"))?;
    let name = obj
        .get("name")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| BqError::invalid_argument("Schema field missing 'name'"))?;
    let type_str = obj
        .get("type")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| BqError::invalid_argument("Schema field missing 'type'"))?;
    let mode = obj
        .get("mode")
        .and_then(JsonValue::as_str)
        .unwrap_or("NULLABLE");

    let base_ty = match type_str.to_ascii_uppercase().as_str() {
        "STRING" if obj.get("collation").and_then(JsonValue::as_str) == Some("und:ci") => {
            BqType::StringCi
        }
        "STRING" => BqType::String,
        "BYTES" => BqType::Bytes,
        "INTEGER" | "INT64" => BqType::Int64,
        "FLOAT" | "FLOAT64" => BqType::Float64,
        "BOOLEAN" | "BOOL" => BqType::Bool,
        "NUMERIC" => BqType::Numeric,
        "BIGNUMERIC" => BqType::BigNumeric,
        "DATE" => BqType::Date,
        "DATETIME" => BqType::Datetime,
        "TIME" => BqType::Time,
        "TIMESTAMP" => BqType::Timestamp,
        "INTERVAL" => BqType::Interval,
        "JSON" => BqType::Json,
        "GEOGRAPHY" => BqType::Geography,
        "RANGE" => BqType::Range(parse_range_element_type(obj)?),
        "RECORD" | "STRUCT" => {
            let sub_json = obj
                .get("fields")
                .and_then(JsonValue::as_array)
                .ok_or_else(|| BqError::invalid_argument("RECORD field missing 'fields'"))?;
            let sub_cols = decode_schema_fields(sub_json)?;
            BqType::Struct(
                sub_cols
                    .into_iter()
                    .map(|c| StructField::named(c.name, c.ty))
                    .collect(),
            )
        }
        other => {
            return Err(BqError::invalid_argument(format!(
                "Unsupported BigQuery field type '{other}'"
            )))
        }
    };

    let final_ty = if mode.eq_ignore_ascii_case("REPEATED") {
        BqType::array(base_ty)?
    } else {
        base_ty
    };
    let mut col = ColumnSchema::new(name, final_ty);
    col.nullable = !mode.eq_ignore_ascii_case("REQUIRED");
    Ok(col)
}

fn parse_range_element_type(
    obj: &serde_json::Map<String, JsonValue>,
) -> BqResult<RangeElementType> {
    let elem = obj
        .get("rangeElementType")
        .and_then(|v| v.get("type"))
        .and_then(JsonValue::as_str)
        .ok_or_else(|| BqError::invalid_argument("RANGE field missing 'rangeElementType.type'"))?;
    match elem.to_ascii_uppercase().as_str() {
        "DATE" => Ok(RangeElementType::Date),
        "DATETIME" => Ok(RangeElementType::Datetime),
        "TIMESTAMP" => Ok(RangeElementType::Timestamp),
        other => Err(BqError::invalid_argument(format!(
            "Unsupported RANGE element type '{other}'"
        ))),
    }
}

fn decode_bool(val: &JsonValue) -> BqResult<BqValue> {
    if let Some(b) = val.as_bool() {
        return Ok(BqValue::Bool(b));
    }
    if let Some(s) = val.as_str() {
        return match s.to_ascii_lowercase().as_str() {
            "true" => Ok(BqValue::Bool(true)),
            "false" => Ok(BqValue::Bool(false)),
            _ => Err(BqError::invalid_argument(format!("Invalid BOOL '{s}'"))),
        };
    }
    Err(BqError::invalid_argument("Expected BOOL"))
}

fn decode_int64(val: &JsonValue) -> BqResult<BqValue> {
    if let Some(n) = val.as_i64() {
        return Ok(BqValue::Int64(n));
    }
    if let Some(s) = val.as_str() {
        return s
            .parse::<i64>()
            .map(BqValue::Int64)
            .map_err(|_| BqError::invalid_argument(format!("Invalid INT64 '{s}'")));
    }
    Err(BqError::invalid_argument("Expected INT64"))
}

fn decode_float64(val: &JsonValue) -> BqResult<BqValue> {
    if let Some(f) = val.as_f64() {
        return Ok(BqValue::Float64(f));
    }
    if let Some(s) = val.as_str() {
        return s
            .parse::<f64>()
            .map(BqValue::Float64)
            .map_err(|_| BqError::invalid_argument(format!("Invalid FLOAT64 '{s}'")));
    }
    Err(BqError::invalid_argument("Expected FLOAT64"))
}

fn decode_numeric(val: &JsonValue) -> BqResult<BqValue> {
    if let Some(s) = val.as_str() {
        return s.parse::<BqNumeric>().map(BqValue::Numeric);
    }
    if val.is_number() {
        return val.to_string().parse::<BqNumeric>().map(BqValue::Numeric);
    }
    Err(BqError::invalid_argument(
        "Expected string or number for NUMERIC",
    ))
}

fn decode_bignumeric(val: &JsonValue) -> BqResult<BqValue> {
    if let Some(s) = val.as_str() {
        return s
            .parse::<BqBigNumeric>()
            .map(|v| BqValue::BigNumeric(Box::new(v)));
    }
    if val.is_number() {
        return val
            .to_string()
            .parse::<BqBigNumeric>()
            .map(|v| BqValue::BigNumeric(Box::new(v)));
    }
    Err(BqError::invalid_argument(
        "Expected string or number for BIGNUMERIC",
    ))
}

fn decode_str(val: &JsonValue, label: &str) -> BqResult<String> {
    val.as_str()
        .map(str::to_owned)
        .ok_or_else(|| BqError::invalid_argument(format!("Expected string for {label}")))
}

fn decode_timestamp(val: &JsonValue) -> BqResult<BqValue> {
    if let Some(secs) = val.as_i64() {
        return DateTime::from_timestamp(secs, 0)
            .map(BqValue::Timestamp)
            .ok_or_else(|| BqError::invalid_argument("TIMESTAMP out of range"));
    }
    if let Some(f) = val.as_f64() {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Converting BigQuery epoch seconds float to integer microseconds"
        )]
        let micros = (f * 1_000_000.0).round() as i64;
        return DateTime::from_timestamp_micros(micros)
            .map(BqValue::Timestamp)
            .ok_or_else(|| BqError::invalid_argument("TIMESTAMP out of range"));
    }
    let s = decode_str(val, "TIMESTAMP")?;
    let trimmed = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(BqValue::Timestamp(dt.with_timezone(&Utc)));
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%:z",
        "%Y-%m-%d %H:%M:%S%.f%#z",
        "%Y-%m-%d %H:%M:%S%#z",
        "%Y-%m-%dT%H:%M:%S%.f%#z",
        "%Y-%m-%dT%H:%M:%S%#z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(trimmed, fmt) {
            return Ok(BqValue::Timestamp(dt.with_timezone(&Utc)));
        }
    }
    let no_utc = trimmed
        .strip_suffix(" UTC")
        .or_else(|| trimmed.strip_suffix(" utc"))
        .or_else(|| trimmed.strip_suffix('Z'))
        .or_else(|| trimmed.strip_suffix('z'))
        .unwrap_or(trimmed);
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(no_utc, fmt) {
            return Ok(BqValue::Timestamp(
                DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc),
            ));
        }
    }
    let f = trimmed
        .parse::<f64>()
        .map_err(|_| BqError::invalid_argument(format!("Invalid TIMESTAMP '{s}'")))?;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Converting BigQuery epoch seconds float to integer microseconds"
    )]
    let micros = (f * 1_000_000.0).round() as i64;
    DateTime::from_timestamp_micros(micros)
        .map(BqValue::Timestamp)
        .ok_or_else(|| BqError::invalid_argument("TIMESTAMP out of range"))
}

fn decode_fv_array(val: &JsonValue, inner: &BqType) -> BqResult<BqValue> {
    let arr = val
        .as_array()
        .ok_or_else(|| BqError::invalid_argument("Expected JSON array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for el in arr {
        let cell = el.get("v").unwrap_or(el);
        out.push(decode_wire_fv_value(cell, inner)?);
    }
    Ok(BqValue::Array(out))
}

fn decode_fv_struct(val: &JsonValue, fields: &[StructField]) -> BqResult<BqValue> {
    let cells = val
        .get("f")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| BqError::invalid_argument("Expected STRUCT {'f': [...]} envelope"))?;
    let mut out = Vec::with_capacity(fields.len());
    for (sf, cell) in fields.iter().zip(cells.iter()) {
        let inner_v = cell.get("v").unwrap_or(&JsonValue::Null);
        out.push(BqStructFieldValue {
            name: sf.name.clone(),
            value: decode_wire_fv_value(inner_v, &sf.ty)?,
        });
    }
    Ok(BqValue::Struct(out))
}
