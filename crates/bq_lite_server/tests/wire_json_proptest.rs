use bq_lite_core::{
    BqErrorKind, BqInterval, BqNumeric, BqStructFieldValue, BqType, BqValue, StructField,
};
use bq_lite_server::wire_json::{
    decode_insert_all_value, decode_schema_fields, decode_wire_fv_value, encode_wire_value,
};
use proptest::prelude::*;
use serde_json::json;

proptest! {
    #[test]
    fn wire_fv_roundtrips_scalars_and_nested_records(
        b in any::<bool>(),
        i in any::<i64>(),
        raw_num in -1_000_000_000_000i128..1_000_000_000_000i128,
        s in ".*",
        bytes in prop::collection::vec(any::<u8>(), 0..32),
        days in 0i64..20_000i64,
        iv_months in -1200i32..1200i32,
        iv_days in -3650i32..3650i32,
        iv_micros in -86_400_000_000i64..86_400_000_000i64,
    ) {
        let num = BqNumeric::from_scaled(raw_num).unwrap();
        let date = chrono::NaiveDate::from_ymd_opt(2000, 1, 1)
            .unwrap()
            .checked_add_signed(chrono::Duration::days(days))
            .unwrap();
        let ts = chrono::DateTime::from_timestamp_micros(1_700_000_000_123_456 + days * 1_000_000).unwrap();
        let iv = BqInterval::new(iv_months, iv_days, iv_micros);

        let struct_ty = BqType::structure(vec![
            StructField::named("b", BqType::Bool),
            StructField::named("i", BqType::Int64),
            StructField::named("n", BqType::Numeric),
            StructField::named("s", BqType::String),
            StructField::named("raw", BqType::Bytes),
            StructField::named("d", BqType::Date),
            StructField::named("ts", BqType::Timestamp),
            StructField::named("iv", BqType::Interval),
            StructField::named("tags", BqType::array(BqType::String).unwrap()),
        ]);

        let val = BqValue::Struct(vec![
            BqStructFieldValue { name: Some("b".to_owned()), value: BqValue::Bool(b) },
            BqStructFieldValue { name: Some("i".to_owned()), value: BqValue::Int64(i) },
            BqStructFieldValue { name: Some("n".to_owned()), value: BqValue::Numeric(num) },
            BqStructFieldValue { name: Some("s".to_owned()), value: BqValue::String(s.clone()) },
            BqStructFieldValue { name: Some("raw".to_owned()), value: BqValue::Bytes(bytes) },
            BqStructFieldValue { name: Some("d".to_owned()), value: BqValue::Date(date) },
            BqStructFieldValue { name: Some("ts".to_owned()), value: BqValue::Timestamp(ts) },
            BqStructFieldValue { name: Some("iv".to_owned()), value: BqValue::Interval(iv) },
            BqStructFieldValue {
                name: Some("tags".to_owned()),
                value: BqValue::Array(vec![BqValue::String(s)]),
            },
        ]);

        let encoded = encode_wire_value(&val, Some(&struct_ty));
        let decoded = decode_wire_fv_value(&encoded, &struct_ty).unwrap();
        prop_assert_eq!(decoded, val);
    }
}

#[test]
fn wire_decode_interval_valid_null_and_errors() {
    let cases = [
        ("0-0 0 0:0:0", BqInterval::new(0, 0, 0)),
        ("1-2 3 4:5:6", BqInterval::new(14, 3, 14_706_000_000)),
        (
            "-1-2 -3 -4:5:6.123456",
            BqInterval::new(-14, -3, -14_706_123_456),
        ),
        ("P1Y2M3DT4H5M6S", BqInterval::new(14, 3, 14_706_000_000)),
    ];
    for (input, expected) in cases {
        let j = json!(input);
        assert_eq!(
            decode_wire_fv_value(&j, &BqType::Interval).unwrap(),
            BqValue::Interval(expected)
        );
        assert_eq!(
            decode_insert_all_value(&j, &BqType::Interval).unwrap(),
            BqValue::Interval(expected)
        );
    }

    assert_eq!(
        decode_wire_fv_value(&json!(null), &BqType::Interval).unwrap(),
        BqValue::Null
    );
    assert_eq!(
        decode_insert_all_value(&json!(null), &BqType::Interval).unwrap(),
        BqValue::Null
    );

    for bad in [json!(""), json!("not-an-interval"), json!(123), json!({})] {
        let err = decode_wire_fv_value(&bad, &BqType::Interval).unwrap_err();
        assert_eq!(err.kind, BqErrorKind::InvalidArgument, "{bad}: {err}");
        let err = decode_insert_all_value(&bad, &BqType::Interval).unwrap_err();
        assert_eq!(err.kind, BqErrorKind::InvalidArgument, "{bad}: {err}");
    }

    let cols = decode_schema_fields(&[json!({ "name": "dur", "type": "INTERVAL" })]).unwrap();
    assert_eq!(cols.len(), 1);
    assert_eq!(cols[0].ty, BqType::Interval);
}
