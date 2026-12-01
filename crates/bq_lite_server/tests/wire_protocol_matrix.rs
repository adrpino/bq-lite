use axum::http::StatusCode;
use bq_lite_core::catalog::ColumnSchema;
use bq_lite_core::io::arrow_codec::query_result_to_arrow_storage_parts;
use bq_lite_core::{
    BqBigNumeric, BqNumeric, BqRange, BqStructFieldValue, BqType, BqValue, QueryColumn,
    QueryResult, RangeElementType, StructField,
};
use bq_lite_server::grpc::avro::{query_result_to_avro_rows, query_result_to_avro_schema_json};
use bq_lite_server::grpc::proto::{DescriptorProto, FieldDescriptorProto};
use bq_lite_server::grpc::proto_rows::decode_proto_rows;
use bq_lite_server::wire_json::{
    decode_insert_all_value, decode_schema_fields, decode_wire_fv_value, encode_schema,
    encode_wire_value_with_options, WireFormatOptions,
};
use bq_lite_server::{build_router, ServerState};
use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use serde_json::{json, Value as JsonValue};
use tokio::net::TcpListener;

async fn spawn_server() -> Result<String, std::io::Error> {
    let state = ServerState::new("test-proj");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, build_router(state)).await;
    });
    Ok(format!("http://{addr}"))
}

#[tokio::test]
async fn rest_lenient_bool_query_params_and_range_insert_list() {
    let base = spawn_server().await.unwrap();
    let client = reqwest::Client::new();

    let ds_resp = client
        .post(format!("{base}/bigquery/v2/projects/test-proj/datasets"))
        .json(&json!({ "datasetReference": { "datasetId": "wire_ds" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(ds_resp.status(), StatusCode::OK);

    let tbl_resp = client
        .post(format!(
            "{base}/bigquery/v2/projects/test-proj/datasets/wire_ds/tables"
        ))
        .json(&json!({
            "tableReference": { "tableId": "t" },
            "schema": {
                "fields": [
                    { "name": "id", "type": "INT64", "mode": "REQUIRED" },
                    { "name": "num", "type": "NUMERIC" },
                    { "name": "bnum", "type": "BIGNUMERIC" },
                    { "name": "ts", "type": "TIMESTAMP" },
                    { "name": "r_date", "type": "RANGE", "rangeElementType": { "type": "DATE" } },
                    { "name": "r_ts", "type": "RANGE", "rangeElementType": { "type": "TIMESTAMP" } }
                ]
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(tbl_resp.status(), StatusCode::OK);

    let ins_resp: JsonValue = client
        .post(format!(
            "{base}/bigquery/v2/projects/test-proj/datasets/wire_ds/tables/t/insertAll"
        ))
        .json(&json!({
            "rows": [{
                "json": {
                    "id": 1,
                    "num": 19.99,
                    "bnum": 12345.5,
                    "ts": "2024-05-19 12:30:45.123456+00:00",
                    "r_date": { "start": "2024-01-01", "end": "2024-06-01" },
                    "r_ts": "[2024-01-01T00:00:00Z, UNBOUNDED)"
                }
            }]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ins_resp.get("insertErrors").is_none(), "{ins_resp}");

    let list_res: JsonValue = client
        .get(format!(
            "{base}/bigquery/v2/projects/test-proj/datasets/wire_ds/tables/t/data?formatOptions.useInt64Timestamp=True"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list_res["rows"][0]["f"][3]["v"], "1716121845123456");
    assert_eq!(list_res["rows"][0]["f"][4]["v"], "[2024-01-01, 2024-06-01)");
    assert_eq!(
        list_res["rows"][0]["f"][5]["v"],
        "[1704067200000000, UNBOUNDED)"
    );

    let del_resp = client
        .delete(format!(
            "{base}/bigquery/v2/projects/test-proj/datasets/wire_ds?deleteContents=True"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn rest_range_and_space_offset_timestamp_query_parameters() {
    let base = spawn_server().await.unwrap();
    let client = reqwest::Client::new();

    let q_res: JsonValue = client
        .post(format!("{base}/bigquery/v2/projects/test-proj/queries"))
        .json(&json!({
            "query": "SELECT @ts AS ts, RANGE_START(@r) AS rs, RANGE_END(@r) AS re",
            "useLegacySql": false,
            "formatOptions": { "useInt64Timestamp": true },
            "queryParameters": [
                {
                    "name": "ts",
                    "parameterType": { "type": "TIMESTAMP" },
                    "parameterValue": { "value": "2024-05-19 12:30:45.123456+00:00" }
                },
                {
                    "name": "r",
                    "parameterType": { "type": "RANGE", "rangeElementType": { "type": "DATE" } },
                    "parameterValue": {
                        "rangeValue": {
                            "start": { "value": "2024-01-01" },
                            "end": { "value": null }
                        }
                    }
                }
            ]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(q_res["rows"][0]["f"][0]["v"], "1716121845123456");
    assert_eq!(q_res["rows"][0]["f"][1]["v"], "2024-01-01");
    assert_eq!(q_res["rows"][0]["f"][2]["v"], JsonValue::Null);
}

#[test]
fn wire_json_range_and_timestamp_decode() {
    let d1 = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
    let d2 = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
    let cols = vec![QueryColumn::new(
        "r_date",
        BqType::Range(RangeElementType::Date),
    )];
    let schema_json = encode_schema(&cols);
    assert_eq!(schema_json["fields"][0]["rangeElementType"]["type"], "DATE");

    let decoded_schema = decode_schema_fields(&[json!({
        "name": "r",
        "type": "RANGE",
        "rangeElementType": { "type": "DATE" }
    })])
    .unwrap();
    assert_eq!(decoded_schema[0].ty, BqType::Range(RangeElementType::Date));

    let rg = BqValue::Range(Box::new(
        BqRange::new(
            RangeElementType::Date,
            Some(BqValue::Date(d1)),
            Some(BqValue::Date(d2)),
        )
        .unwrap(),
    ));
    let wire_rg = encode_wire_value_with_options(&rg, None, WireFormatOptions::default());
    assert_eq!(wire_rg, json!("[2024-01-01, 2024-06-01)"));
    assert_eq!(
        decode_wire_fv_value(&wire_rg, &BqType::Range(RangeElementType::Date)).unwrap(),
        rg
    );
    assert_eq!(
        decode_insert_all_value(
            &json!({"start": "2024-01-01", "end": "2024-06-01"}),
            &BqType::Range(RangeElementType::Date)
        )
        .unwrap(),
        rg
    );
    assert!(decode_wire_fv_value(
        &json!("2024-01-01 08:15:30.500000+00:00"),
        &BqType::Timestamp
    )
    .is_ok());
}

#[test]
fn avro_unique_records_and_arrow_range() {
    let d1 = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap();
    let d2 = NaiveDate::from_ymd_opt(2024, 6, 1).unwrap();
    let t = NaiveTime::from_hms_micro_opt(8, 15, 30, 500_000).unwrap();
    let dt = NaiveDateTime::new(d1, t);
    let rg = BqValue::Range(Box::new(
        BqRange::new(
            RangeElementType::Date,
            Some(BqValue::Date(d1)),
            Some(BqValue::Date(d2)),
        )
        .unwrap(),
    ));
    let cols = vec![
        QueryColumn::new("num", BqType::Numeric),
        QueryColumn::new("bnum", BqType::BigNumeric),
        QueryColumn::new("tm", BqType::Time),
        QueryColumn::new("dt", BqType::Datetime),
        QueryColumn::new("r_date", BqType::Range(RangeElementType::Date)),
        QueryColumn::new(
            "s1",
            BqType::structure(vec![
                StructField::named("a", BqType::Int64),
                StructField::named("b", BqType::String),
            ]),
        ),
        QueryColumn::new(
            "s2",
            BqType::structure(vec![
                StructField::named("x", BqType::Bool),
                StructField::named("y", BqType::Float64),
            ]),
        ),
    ];
    let qr = QueryResult::new(
        cols,
        vec![vec![
            BqValue::Numeric("-12.34".parse::<BqNumeric>().unwrap()),
            BqValue::BigNumeric(Box::new(
                "99999999999999999999.25".parse::<BqBigNumeric>().unwrap(),
            )),
            BqValue::Time(t),
            BqValue::Datetime(dt),
            rg,
            BqValue::Struct(vec![
                BqStructFieldValue {
                    name: Some("a".to_owned()),
                    value: BqValue::Int64(1),
                },
                BqStructFieldValue {
                    name: Some("b".to_owned()),
                    value: BqValue::String("hi".to_owned()),
                },
            ]),
            BqValue::Struct(vec![
                BqStructFieldValue {
                    name: Some("x".to_owned()),
                    value: BqValue::Bool(true),
                },
                BqStructFieldValue {
                    name: Some("y".to_owned()),
                    value: BqValue::Float64(2.5),
                },
            ]),
        ]],
    );

    let avro_schema_str = query_result_to_avro_schema_json(&qr);
    assert!(avro_schema_str.contains("\"logicalType\":\"decimal\""));
    assert!(avro_schema_str.contains("\"logicalType\":\"time-micros\""));
    assert!(avro_schema_str.contains("\"logicalType\":\"datetime\""));
    assert!(avro_schema_str.contains("\"Range_0\""));
    assert!(avro_schema_str.contains("\"Rec_1\""));
    assert!(avro_schema_str.contains("\"Rec_2\""));
    assert_ne!(query_result_to_avro_rows(&qr).unwrap(), Vec::<u8>::new());

    let (schema_msg, batch_msg) = query_result_to_arrow_storage_parts(&qr).unwrap();
    assert_ne!(schema_msg, Vec::<u8>::new());
    assert_ne!(batch_msg, Vec::<u8>::new());
}

#[test]
fn proto_rows_decode_time_json_geography_and_range() {
    let desc = DescriptorProto {
        name: Some("Row".to_owned()),
        field: vec![
            FieldDescriptorProto {
                name: Some("tm".to_owned()),
                number: Some(1),
                label: Some(1),
                r#type: Some(3),
                type_name: None,
            },
            FieldDescriptorProto {
                name: Some("js".to_owned()),
                number: Some(2),
                label: Some(1),
                r#type: Some(9),
                type_name: None,
            },
            FieldDescriptorProto {
                name: Some("geo".to_owned()),
                number: Some(3),
                label: Some(1),
                r#type: Some(9),
                type_name: None,
            },
            FieldDescriptorProto {
                name: Some("r".to_owned()),
                number: Some(4),
                label: Some(1),
                r#type: Some(9),
                type_name: None,
            },
        ],
        nested_type: Vec::new(),
    };
    let mut wire = Vec::new();
    wire.push(0x08);
    prost::encoding::encode_varint(1_000_000, &mut wire);
    for (tag, payload) in [
        (0x12_u8, b"{\"ok\":true}".as_slice()),
        (0x1A_u8, b"POINT(1 2)".as_slice()),
        (0x22_u8, b"[2024-01-01, 2024-06-01)".as_slice()),
    ] {
        wire.push(tag);
        prost::encoding::encode_varint(payload.len() as u64, &mut wire);
        wire.extend_from_slice(payload);
    }

    let table_cols = vec![
        ColumnSchema::new("tm", BqType::Time),
        ColumnSchema::new("js", BqType::Json),
        ColumnSchema::new("geo", BqType::Geography),
        ColumnSchema::new("r", BqType::Range(RangeElementType::Date)),
    ];
    let decoded_rows = decode_proto_rows(&desc, &[wire], &table_cols).unwrap();
    assert_eq!(
        decoded_rows[0][0],
        BqValue::Time(NaiveTime::from_hms_opt(0, 0, 1).unwrap())
    );
    assert_eq!(
        decoded_rows[0][1],
        BqValue::Json(std::sync::Arc::new(json!({"ok": true})))
    );
    assert_eq!(
        decoded_rows[0][2],
        BqValue::Geography("POINT(1 2)".to_owned())
    );
    assert!(matches!(decoded_rows[0][3], BqValue::Range(_)));
}
