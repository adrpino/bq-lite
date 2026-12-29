use bq_lite_core::error::BqResult;
use bq_lite_core::{BqType, BqValue, QueryColumn, QueryResult};
use chrono::{NaiveDate, Timelike};
use serde_json::{json, Value as JsonValue};

/// Generates an Apache Avro JSON record schema matching a [`QueryResult`].
#[must_use]
pub fn query_result_to_avro_schema_json(qr: &QueryResult) -> String {
    query_columns_to_avro_schema_json(&qr.columns)
}

/// Generates an Apache Avro JSON record schema for `columns`.
#[must_use]
pub fn query_columns_to_avro_schema_json(columns: &[QueryColumn]) -> String {
    let mut rec_counter = 0_usize;
    let fields: Vec<JsonValue> = columns
        .iter()
        .map(|c| {
            json!({
                "name": c.name,
                "type": ["null", bq_type_to_avro_schema(&c.ty, &mut rec_counter)],
                "default": null,
            })
        })
        .collect();
    json!({
        "type": "record",
        "name": "BqLiteRow",
        "fields": fields,
    })
    .to_string()
}

fn bq_type_to_avro_schema(ty: &BqType, rec_counter: &mut usize) -> JsonValue {
    match ty {
        BqType::Bool => json!("boolean"),
        BqType::Int64 => json!("long"),
        BqType::Float64 => json!("double"),
        BqType::Bytes => json!("bytes"),
        BqType::Date => json!({ "type": "int", "logicalType": "date" }),
        BqType::Time => json!({ "type": "long", "logicalType": "time-micros" }),
        BqType::Datetime => json!({ "type": "string", "logicalType": "datetime" }),
        BqType::Timestamp => json!({ "type": "long", "logicalType": "timestamp-micros" }),
        BqType::Numeric => json!({
            "type": "bytes",
            "logicalType": "decimal",
            "precision": 38,
            "scale": 9,
        }),
        BqType::BigNumeric => json!({
            "type": "bytes",
            "logicalType": "decimal",
            "precision": 77,
            "scale": 38,
        }),
        BqType::Json => json!({ "type": "string", "sqlType": "JSON" }),
        BqType::Geography => json!({ "type": "string", "sqlType": "GEOGRAPHY" }),
        BqType::Range(elem) => {
            let rec_id = *rec_counter;
            *rec_counter += 1;
            let elem_ty = elem.to_bq_type();
            let start_ty = bq_type_to_avro_schema(&elem_ty, rec_counter);
            let end_ty = bq_type_to_avro_schema(&elem_ty, rec_counter);
            json!({
                "type": "record",
                "name": format!("Range_{rec_id}"),
                "fields": [
                    { "name": "start", "type": ["null", start_ty], "default": null },
                    { "name": "end", "type": ["null", end_ty], "default": null },
                ],
            })
        }
        BqType::Array(inner) => json!({
            "type": "array",
            "items": ["null", bq_type_to_avro_schema(inner, rec_counter)],
        }),
        BqType::Struct(fields) => {
            let rec_id = *rec_counter;
            *rec_counter += 1;
            let sfields: Vec<JsonValue> = fields
                .iter()
                .enumerate()
                .map(|(i, f)| {
                    let fname = f.name.clone().unwrap_or_else(|| format!("f{i}_"));
                    json!({
                        "name": fname,
                        "type": ["null", bq_type_to_avro_schema(&f.ty, rec_counter)],
                        "default": null,
                    })
                })
                .collect();
            json!({
                "type": "record",
                "name": format!("Rec_{rec_id}"),
                "fields": sfields,
            })
        }
        BqType::UntypedNull | BqType::String | BqType::StringCi | BqType::Interval => {
            json!("string")
        }
    }
}

/// Encodes all rows in `qr` into concatenated Avro binary rows matching [`query_result_to_avro_schema_json`].
pub fn query_result_to_avro_rows(qr: &QueryResult) -> BqResult<Vec<u8>> {
    query_slice_to_avro_rows(&qr.columns, &qr.rows)
}

/// Encodes a borrowed row slice into concatenated Avro binary rows.
pub fn query_slice_to_avro_rows(
    columns: &[QueryColumn],
    rows: &[Vec<BqValue>],
) -> BqResult<Vec<u8>> {
    let mut out = Vec::new();
    for row in rows {
        encode_avro_record(columns, row, &mut out);
    }
    Ok(out)
}

fn encode_avro_record(cols: &[QueryColumn], row: &[BqValue], buf: &mut Vec<u8>) {
    for (idx, col) in cols.iter().enumerate() {
        let val = row.get(idx).unwrap_or(&BqValue::Null);
        encode_nullable_datum(val, &col.ty, buf);
    }
}

fn encode_nullable_datum(val: &BqValue, ty: &BqType, buf: &mut Vec<u8>) {
    if val.is_null() {
        write_zigzag_i64(0, buf);
        return;
    }
    write_zigzag_i64(1, buf);
    encode_datum(val, ty, buf);
}

fn encode_datum(val: &BqValue, ty: &BqType, buf: &mut Vec<u8>) {
    let epoch = NaiveDate::from_ymd_opt(1970, 1, 1).unwrap_or_default();
    match (ty, val) {
        (BqType::Bool, BqValue::Bool(b)) => buf.push(u8::from(*b)),
        (BqType::Int64, BqValue::Int64(n)) => write_zigzag_i64(*n, buf),
        (BqType::Float64, BqValue::Float64(f)) => buf.extend_from_slice(&f.to_le_bytes()),
        (BqType::Bytes, BqValue::Bytes(b)) => write_bytes(b, buf),
        (BqType::Numeric, BqValue::Numeric(n)) => {
            let bytes = i128_to_signed_be_bytes(n.raw_scaled());
            write_bytes(&bytes, buf);
        }
        (BqType::BigNumeric, BqValue::BigNumeric(bn)) => {
            let bytes = bn.raw_scaled().to_signed_bytes_be();
            write_bytes(&bytes, buf);
        }
        (BqType::Date, BqValue::Date(d)) => {
            let days = (*d - epoch).num_days();
            write_zigzag_i64(days, buf);
        }
        (BqType::Time, BqValue::Time(t)) => {
            let micros = i64::from(t.num_seconds_from_midnight()) * 1_000_000
                + i64::from(t.nanosecond() / 1_000);
            write_zigzag_i64(micros, buf);
        }
        (BqType::Datetime, BqValue::Datetime(dt)) => {
            let s = dt.format("%Y-%m-%dT%H:%M:%S%.6f").to_string();
            write_bytes(s.as_bytes(), buf);
        }
        (BqType::Timestamp, BqValue::Timestamp(ts)) => {
            write_zigzag_i64(ts.timestamp_micros(), buf);
        }
        (BqType::Range(elem), BqValue::Range(r)) => {
            let elem_ty = elem.to_bq_type();
            let start = r.start.as_ref().unwrap_or(&BqValue::Null);
            let end = r.end.as_ref().unwrap_or(&BqValue::Null);
            encode_nullable_datum(start, &elem_ty, buf);
            encode_nullable_datum(end, &elem_ty, buf);
        }
        (BqType::Array(inner), BqValue::Array(items)) => {
            if !items.is_empty() {
                write_zigzag_i64(i64::try_from(items.len()).unwrap_or(0), buf);
                for el in items {
                    encode_nullable_datum(el, inner, buf);
                }
            }
            write_zigzag_i64(0, buf);
        }
        (BqType::Struct(fields), BqValue::Struct(svals)) => {
            for (i, sf) in fields.iter().enumerate() {
                let v = svals.get(i).map_or(&BqValue::Null, |fv| &fv.value);
                encode_nullable_datum(v, &sf.ty, buf);
            }
        }
        _ => {
            let s = val.to_string();
            write_bytes(s.as_bytes(), buf);
        }
    }
}

fn write_bytes(bytes: &[u8], buf: &mut Vec<u8>) {
    write_zigzag_i64(i64::try_from(bytes.len()).unwrap_or(0), buf);
    buf.extend_from_slice(bytes);
}

fn i128_to_signed_be_bytes(val: i128) -> Vec<u8> {
    let full = val.to_be_bytes();
    let mut start = 0_usize;
    while start + 1 < full.len() {
        let cur = full.get(start).copied().unwrap_or(0);
        let next = full.get(start + 1).copied().unwrap_or(0);
        if (cur == 0x00 && (next & 0x80) == 0) || (cur == 0xFF && (next & 0x80) != 0) {
            start += 1;
        } else {
            break;
        }
    }
    full.get(start..).unwrap_or(&full).to_vec()
}

fn write_zigzag_i64(n: i64, buf: &mut Vec<u8>) {
    let zz = u64::from_le_bytes(((n << 1) ^ (n >> 63)).to_le_bytes());
    write_varint_u64(zz, buf);
}

fn write_varint_u64(mut v: u64, buf: &mut Vec<u8>) {
    loop {
        let byte = u8::try_from(v & 0x7F).unwrap_or(0);
        v >>= 7;
        if v == 0 {
            buf.push(byte);
            break;
        }
        buf.push(byte | 0x80);
    }
}
