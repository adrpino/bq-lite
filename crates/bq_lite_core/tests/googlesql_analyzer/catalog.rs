use std::collections::BTreeMap;

use bq_lite_core::catalog::{ColumnSchema, DatasetMeta, TableKind, TableMeta, TableRef};
use bq_lite_core::types::{
    BqBigNumeric, BqInterval, BqNumeric, BqRange, BqStructFieldValue, RangeElementType, StructField,
};
use bq_lite_core::{BqType, BqValue, Engine};
use chrono::{NaiveDate, NaiveTime, Utc};

pub(super) fn new_analyzer_engine(seed_rows: bool) -> Engine {
    let mut eng = Engine::new();
    let _ = eng.set_default_time_zone("America/Los_Angeles");
    let _ = eng
        .catalog_mut()
        .create_dataset("local", DatasetMeta::new("analyzer", "US"), true);
    let _ =
        eng.catalog_mut()
            .create_dataset("local", DatasetMeta::new("nested_catalog", "US"), true);
    eng.catalog_mut()
        .set_default_dataset(Some("analyzer".to_owned()));

    seed_key_value_tables(&mut eng, seed_rows);
    seed_pair_tables(&mut eng, seed_rows);
    seed_simple_and_array_tables(&mut eng, seed_rows);
    seed_misc_typed_tables(&mut eng, seed_rows);
    seed_vector_and_keyword_tables(&mut eng, seed_rows);
    seed_nested_catalog(&mut eng, seed_rows);
    eng
}

fn seed_key_value_tables(eng: &mut Engine, seed_rows: bool) {
    let kv_cols = vec![
        ColumnSchema::new("Key", BqType::Int64),
        ColumnSchema::new("Value", BqType::String),
    ];
    let kv_rows = if seed_rows {
        vec![
            vec![BqValue::Int64(1), BqValue::String("a".to_owned())],
            vec![BqValue::Int64(2), BqValue::String("b".to_owned())],
        ]
    } else {
        Vec::new()
    };
    add_table_with_rows(eng, "analyzer", "KeyValue", &kv_cols, kv_rows);
    add_table(
        eng,
        "analyzer",
        "KeyValueWithPrimaryKey",
        &kv_cols,
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "KeyValueReadTimeIgnored",
        &kv_cols,
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "AnotherKeyValue",
        &[
            ColumnSchema::new("Key", BqType::Int64),
            ColumnSchema::new("value", BqType::String),
        ],
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "KeyValue2",
        &[
            ColumnSchema::new("Key", BqType::Int64),
            ColumnSchema::new("Value2", BqType::String),
        ],
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "Value",
        &[
            ColumnSchema::new("Value", BqType::Int64),
            ColumnSchema::new("Value_1", BqType::Int64),
        ],
        seed_rows,
    );
}

fn seed_pair_tables(eng: &mut Engine, seed_rows: bool) {
    add_table(
        eng,
        "analyzer",
        "MultipleColumns",
        &[
            ColumnSchema::new("int_a", BqType::Int64),
            ColumnSchema::new("string_a", BqType::String),
            ColumnSchema::new("int_b", BqType::Int64),
            ColumnSchema::new("string_b", BqType::String),
            ColumnSchema::new("int_c", BqType::Int64),
            ColumnSchema::new("int_d", BqType::Int64),
        ],
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "abTable",
        &[
            ColumnSchema::new("a", BqType::Int64),
            ColumnSchema::new("b", BqType::String),
        ],
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "bcTable",
        &[
            ColumnSchema::new("b", BqType::Int64),
            ColumnSchema::new("c", BqType::String),
        ],
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "TwoIntegers",
        &[
            ColumnSchema::new("key", BqType::Int64),
            ColumnSchema::new("value", BqType::Int64),
        ],
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "FourIntegers",
        &[
            ColumnSchema::new("key1", BqType::Int64),
            ColumnSchema::new("value1", BqType::Int64),
            ColumnSchema::new("key2", BqType::Int64),
            ColumnSchema::new("value2", BqType::Int64),
        ],
        seed_rows,
    );
    add_table(eng, "analyzer", "NoColumns", &[], false);
}

fn seed_simple_and_array_tables(eng: &mut Engine, seed_rows: bool) {
    add_table(
        eng,
        "analyzer",
        "SimpleTypes",
        &[
            ColumnSchema::new("int64", BqType::Int64),
            ColumnSchema::new("string", BqType::String),
            ColumnSchema::new("bytes", BqType::Bytes),
            ColumnSchema::new("bool", BqType::Bool),
            ColumnSchema::new("double", BqType::Float64),
            ColumnSchema::new("date", BqType::Date),
            ColumnSchema::new("timestamp_seconds", BqType::Timestamp),
            ColumnSchema::new("timestamp_millis", BqType::Timestamp),
            ColumnSchema::new("timestamp_micros", BqType::Timestamp),
            ColumnSchema::new("timestamp_nanos", BqType::Timestamp),
            ColumnSchema::new("timestamp", BqType::Timestamp),
            ColumnSchema::new("numeric", BqType::Numeric),
            ColumnSchema::new("bignumeric", BqType::BigNumeric),
            ColumnSchema::new("json", BqType::Json),
        ],
        seed_rows,
    );

    let struct_ty = BqType::Struct(vec![
        StructField::named("a", BqType::Int64),
        StructField::named("b", BqType::String),
    ]);
    add_table(
        eng,
        "analyzer",
        "ArrayTypes",
        &[
            ColumnSchema::new("Int64Array", BqType::Array(Box::new(BqType::Int64))),
            ColumnSchema::new("StringArray", BqType::Array(Box::new(BqType::String))),
            ColumnSchema::new("BytesArray", BqType::Array(Box::new(BqType::Bytes))),
            ColumnSchema::new("BoolArray", BqType::Array(Box::new(BqType::Bool))),
            ColumnSchema::new("DoubleArray", BqType::Array(Box::new(BqType::Float64))),
            ColumnSchema::new("DateArray", BqType::Array(Box::new(BqType::Date))),
            ColumnSchema::new(
                "TimestampSecondsArray",
                BqType::Array(Box::new(BqType::Timestamp)),
            ),
            ColumnSchema::new(
                "TimestampMillisArray",
                BqType::Array(Box::new(BqType::Timestamp)),
            ),
            ColumnSchema::new(
                "TimestampMicrosArray",
                BqType::Array(Box::new(BqType::Timestamp)),
            ),
            ColumnSchema::new("TimestampArray", BqType::Array(Box::new(BqType::Timestamp))),
            ColumnSchema::new("StructArray", BqType::Array(Box::new(struct_ty))),
            ColumnSchema::new("JsonArray", BqType::Array(Box::new(BqType::Json))),
            ColumnSchema::new("NumericArray", BqType::Array(Box::new(BqType::Numeric))),
            ColumnSchema::new(
                "BigNumericArray",
                BqType::Array(Box::new(BqType::BigNumeric)),
            ),
            ColumnSchema::new("IntervalArray", BqType::Array(Box::new(BqType::Interval))),
        ],
        seed_rows,
    );
}

fn seed_misc_typed_tables(eng: &mut Engine, seed_rows: bool) {
    add_table(
        eng,
        "analyzer",
        "TableWithSingleInt64ArrayCol",
        &[ColumnSchema::new(
            "array_col",
            BqType::Array(Box::new(BqType::Int64)),
        )],
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "TableWithTimestampColumn",
        &[ColumnSchema::new("ts_col", BqType::Timestamp)],
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "TableWithMixedCaseColumn",
        &[
            ColumnSchema::new("ts_col", BqType::Timestamp),
            ColumnSchema::new("MiXeD_cAsE", BqType::String),
        ],
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "NumericTypeTable",
        &[ColumnSchema::new("numeric_col", BqType::Numeric)],
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "BigNumericTypeTable",
        &[ColumnSchema::new("bignumeric_col", BqType::BigNumeric)],
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "JSONTable",
        &[ColumnSchema::new("json_col", BqType::Json)],
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "JsonTable",
        &[ColumnSchema::new("json_col", BqType::Json)],
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "GeographyTable",
        &[
            ColumnSchema::new("key", BqType::Int64),
            ColumnSchema::new("text", BqType::String),
            ColumnSchema::new("geo1", BqType::Geography),
            ColumnSchema::new("geo2", BqType::Geography),
        ],
        seed_rows,
    );
}

fn seed_vector_and_keyword_tables(eng: &mut Engine, seed_rows: bool) {
    add_table(
        eng,
        "analyzer",
        "KeywordTable",
        &[
            ColumnSchema::new("current_date", BqType::Date),
            ColumnSchema::new("current_timestamp", BqType::Timestamp),
            ColumnSchema::new("current_timestamp_seconds", BqType::Timestamp),
            ColumnSchema::new("current_timestamp_millis", BqType::Timestamp),
            ColumnSchema::new("current_timestamp_micros", BqType::Timestamp),
        ],
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "base_table",
        &[
            ColumnSchema::new("id", BqType::Int64),
            ColumnSchema::new("embedding", BqType::Array(Box::new(BqType::Float64))),
            ColumnSchema::new("string_col", BqType::String),
        ],
        seed_rows,
    );
    add_table(
        eng,
        "analyzer",
        "query_table",
        &[
            ColumnSchema::new("id", BqType::Int64),
            ColumnSchema::new("query_embedding", BqType::Array(Box::new(BqType::Float64))),
            ColumnSchema::new("embedding", BqType::Array(Box::new(BqType::Float64))),
        ],
        seed_rows,
    );
}

fn seed_nested_catalog(eng: &mut Engine, seed_rows: bool) {
    let kv_cols = vec![
        ColumnSchema::new("Key", BqType::Int64),
        ColumnSchema::new("Value", BqType::String),
    ];
    add_table(eng, "nested_catalog", "KeyValue", &kv_cols, seed_rows);
    add_table(eng, "nested_catalog", "NestedKeyValue", &kv_cols, seed_rows);
    add_table(eng, "nested_catalog", "KeyValueNested", &kv_cols, seed_rows);
}

fn add_table(eng: &mut Engine, dataset: &str, name: &str, cols: &[ColumnSchema], seed_rows: bool) {
    let rows = if seed_rows && !cols.is_empty() {
        vec![cols.iter().map(|c| dummy_value(&c.ty)).collect()]
    } else {
        Vec::new()
    };
    add_table_with_rows(eng, dataset, name, cols, rows);
}

fn add_table_with_rows(
    eng: &mut Engine,
    dataset: &str,
    name: &str,
    cols: &[ColumnSchema],
    rows: Vec<Vec<BqValue>>,
) {
    let now = Utc::now();
    let meta = TableMeta {
        name: name.to_owned(),
        kind: TableKind::Table,
        columns: cols.to_vec(),
        partition_by: None,
        cluster_by: Vec::new(),
        view_query: None,
        created_at: now,
        updated_at: now,
        options: BTreeMap::new(),
        description: None,
        friendly_name: None,
        labels: BTreeMap::new(),
        view_sql: None,
        expiration_ms: None,
        external_uris: Vec::new(),
        external_format: None,
        primary_key: Vec::new(),
    };
    let tref = TableRef::new("local", dataset, name);
    let _ = eng
        .catalog_mut()
        .put_table(&tref, meta.clone(), true, false);
    if !rows.is_empty() {
        let _ = eng.insert_rows(&tref, rows.clone());
    }
    let lower = name.to_ascii_lowercase();
    if lower != name {
        let mut lower_meta = meta;
        lower_meta.name.clone_from(&lower);
        let lower_ref = TableRef::new("local", dataset, &lower);
        let _ = eng
            .catalog_mut()
            .put_table(&lower_ref, lower_meta, true, false);
        if !rows.is_empty() {
            let _ = eng.insert_rows(&lower_ref, rows);
        }
    }
}

fn dummy_value(ty: &BqType) -> BqValue {
    match ty {
        BqType::UntypedNull => BqValue::Null,
        BqType::Bool => BqValue::Bool(true),
        BqType::Int64 => BqValue::Int64(1),
        BqType::Float64 => BqValue::Float64(1.0),
        BqType::Numeric => BqValue::Numeric(BqNumeric::from_i64(1)),
        BqType::BigNumeric => BqValue::BigNumeric(Box::new(BqBigNumeric::from_i64(1))),
        BqType::String | BqType::StringCi => BqValue::String("a".to_owned()),
        BqType::Bytes => BqValue::Bytes(b"a".to_vec()),
        BqType::Date => {
            BqValue::Date(NaiveDate::from_ymd_opt(2020, 1, 1).unwrap_or(NaiveDate::MIN))
        }
        BqType::Time => BqValue::Time(NaiveTime::MIN),
        BqType::Datetime => {
            let d = NaiveDate::from_ymd_opt(2020, 1, 1).unwrap_or(NaiveDate::MIN);
            BqValue::Datetime(d.and_time(NaiveTime::MIN))
        }
        BqType::Timestamp => BqValue::Timestamp(Utc::now()),
        BqType::Interval => BqValue::Interval(BqInterval::new(0, 1, 0)),
        BqType::Json => BqValue::Json(std::sync::Arc::new(serde_json::json!({}))),
        BqType::Geography => BqValue::Geography("POINT(0 0)".to_owned()),
        BqType::Range(elem) => {
            let v = match elem {
                RangeElementType::Date => dummy_value(&BqType::Date),
                RangeElementType::Datetime => dummy_value(&BqType::Datetime),
                RangeElementType::Timestamp => dummy_value(&BqType::Timestamp),
            };
            BqValue::Range(Box::new(BqRange {
                elem_type: *elem,
                start: Some(v.clone()),
                end: Some(v),
            }))
        }
        BqType::Array(inner) => BqValue::Array(vec![dummy_value(inner)]),
        BqType::Struct(fields) => BqValue::Struct(
            fields
                .iter()
                .map(|f| BqStructFieldValue {
                    name: f.name.clone(),
                    value: dummy_value(&f.ty),
                })
                .collect(),
        ),
    }
}
