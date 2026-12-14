use bq_lite_core::bqutil::{BQUTIL_DATASET, BQUTIL_PROJECT, JS_UDFS, SQL_UDFS};
use bq_lite_core::{BqResult, BqValue, Engine};

fn eval_one(eng: &mut Engine, sql: &str) -> BqResult<BqValue> {
    let res = eng.exec(sql)?;
    Ok(res
        .rows
        .first()
        .and_then(|row| row.first())
        .cloned()
        .unwrap_or(BqValue::Null))
}

fn assert_cases(eng: &mut Engine, cases: &[(&str, BqValue)]) -> BqResult<()> {
    for (sql, expected) in cases {
        let actual = eval_one(eng, sql)?;
        assert_eq!(&actual, expected, "SQL: {sql}");
    }
    Ok(())
}

#[test]
fn bqutil_not_loaded_by_default() {
    let mut eng = Engine::with_project("my-proj");
    assert!(eng.catalog().get_project(BQUTIL_PROJECT).is_none());
    assert!(eng
        .exec("SELECT bqutil.fn.url_parse('https://example.com/a', 'HOST')")
        .is_err());
}

#[test]
fn bqutil_loads_all_bundled_udfs_and_is_idempotent() -> BqResult<()> {
    let mut eng = Engine::with_project("my-proj");
    let count = eng.load_bqutil()?;
    assert_eq!(count, SQL_UDFS.len() + JS_UDFS.len());

    // Calling load_bqutil a second time must be idempotent.
    let count2 = eng.load_bqutil()?;
    assert_eq!(count2, count);

    let ds = eng.catalog().get_dataset(BQUTIL_PROJECT, BQUTIL_DATASET)?;
    assert!(ds.ephemeral);
    assert_eq!(ds.routines.len(), count);
    Ok(())
}

#[test]
fn bqutil_sql_url_json_and_math_udfs() -> BqResult<()> {
    let mut eng = Engine::with_project("my-proj");
    eng.load_bqutil()?;

    assert_cases(
        &mut eng,
        &[
            (
                "SELECT bqutil.fn.url_parse('https://example.com/path/to/page?a=1&b=2#sec', 'HOST')",
                BqValue::String("example.com".into()),
            ),
            (
                "SELECT bqutil.fn.url_parse('https://example.com/path/to/page?a=1&b=2#sec', 'PROTOCOL')",
                BqValue::String("https".into()),
            ),
            ("SELECT bqutil.fn.url_parse(NULL, 'HOST')", BqValue::Null),
            (
                "SELECT bqutil.fn.url_trim_query('https://example.com/?a=1&utm_source=x&b=2', ['utm_source'])",
                BqValue::String("https://example.com/?a=1&b=2".into()),
            ),
            (
                r#"SELECT bqutil.fn.json_typeof('{"a": 1}')"#,
                BqValue::String("object".into()),
            ),
            (
                "SELECT bqutil.fn.json_typeof('[1, 2]')",
                BqValue::String("array".into()),
            ),
            (
                "SELECT bqutil.fn.json_typeof('true')",
                BqValue::String("boolean".into()),
            ),
            (
                "SELECT bqutil.fn.percentage_change(100.0, 125.0)",
                BqValue::Float64(0.25),
            ),
            (
                "SELECT bqutil.fn.percentage_change(0.0, 10.0)",
                BqValue::Null,
            ),
            (
                "SELECT bqutil.fn.percentage_difference(100.0, 150.0)",
                BqValue::Float64(0.4),
            ),
            (
                "SELECT bqutil.fn.zeronorm(15.0, 10.0, 2.0)",
                BqValue::Float64(2.5),
            ),
            (
                "SELECT ROUND(bqutil.fn.meters_to_miles(1609.344), 4)",
                BqValue::Float64(1.0),
            ),
            (
                "SELECT ROUND(bqutil.fn.miles_to_meters(1.0), 3)",
                BqValue::Float64(1609.344),
            ),
            (
                "SELECT ROUND(bqutil.fn.knots_to_mph(10.0), 4)",
                BqValue::Float64(11.5078),
            ),
            (
                "SELECT ROUND(bqutil.fn.mph_to_knots(11.5078), 4)",
                BqValue::Float64(10.0),
            ),
        ],
    )
}

#[test]
fn bqutil_sql_date_string_and_cw_udfs() -> BqResult<()> {
    let mut eng = Engine::with_project("my-proj");
    eng.load_bqutil()?;

    assert_cases(
        &mut eng,
        &[
            (
                "SELECT CAST(bqutil.fn.y4md_to_date('20240315') AS STRING)",
                BqValue::String("2024-03-15".into()),
            ),
            (
                "SELECT bqutil.fn.week_of_month(DATE '2024-03-15')",
                BqValue::Int64(2),
            ),
            (
                "SELECT bqutil.fn.day_occurrence_of_month(DATE '2024-03-15')",
                BqValue::Int64(3),
            ),
            (
                "SELECT bqutil.fn.find_in_set('ab', 'abc,b,ab,c,def')",
                BqValue::Int64(3),
            ),
            (
                "SELECT bqutil.fn.get_value('b', [STRUCT('a' AS key, '1' AS value), STRUCT('b' AS key, '2' AS value)])",
                BqValue::String("2".into()),
            ),
            ("SELECT bqutil.fn.median([1, 5, 3, 9])", BqValue::Float64(4.0)),
            ("SELECT bqutil.fn.from_binary('101010')", BqValue::Int64(42)),
            (
                "SELECT RIGHT(bqutil.fn.to_binary(42), 6)",
                BqValue::String("101010".into()),
            ),
            (
                "SELECT RIGHT(bqutil.fn.to_hex(42), 4)",
                BqValue::String("002a".into()),
            ),
            (
                "SELECT bqutil.fn.translate('hello', 'eo', '30')",
                BqValue::String("h3ll0".into()),
            ),
            (
                "SELECT ARRAY_LENGTH(bqutil.fn.cw_array_compact([1, NULL, 2, NULL, 3]))",
                BqValue::Int64(3),
            ),
            (
                "SELECT ARRAY_LENGTH(bqutil.fn.cw_array_distinct([1, 2, 1, 3, 2]))",
                BqValue::Int64(3),
            ),
            ("SELECT bqutil.fn.cw_array_max([3, 1, 9, 2])", BqValue::Int64(9)),
            ("SELECT bqutil.fn.cw_array_min([3, 1, 9, 2])", BqValue::Int64(1)),
            (
                "SELECT bqutil.fn.cw_array_overlap([1, 2], [2, 3])",
                BqValue::Bool(true),
            ),
            (
                "SELECT bqutil.fn.cw_array_overlap([1, 2], [3, 4])",
                BqValue::Bool(false),
            ),
            (
                "SELECT bqutil.fn.cw_find_in_list('b', 'a,b,c')",
                BqValue::Int64(2),
            ),
            (
                "SELECT bqutil.fn.cw_initcap('hELLO wORLD')",
                BqValue::String("Hello World".into()),
            ),
            (
                "SELECT bqutil.fn.cw_lower_case_ascii_only('AbC-123')",
                BqValue::String("abc-123".into()),
            ),
            (
                "SELECT bqutil.fn.cw_split_part_delimstr_idx('a|b|c', '|', 2)",
                BqValue::String("b".into()),
            ),
        ],
    )
}

#[cfg(feature = "js-udf")]
#[test]
fn bqutil_js_udfs_execute_correctly() -> BqResult<()> {
    let mut eng = Engine::with_project("my-proj");
    eng.load_bqutil()?;

    assert_cases(
        &mut eng,
        &[
            (
                r#"SELECT bqutil.fn.json_extract_keys('{"foo":"cat","bar":"dog"}')"#,
                BqValue::Array(vec![
                    BqValue::String("foo".into()),
                    BqValue::String("bar".into()),
                ]),
            ),
            (
                "SELECT bqutil.fn.json_extract_keys('not-json')",
                BqValue::Null,
            ),
            (
                r#"SELECT bqutil.fn.json_extract_values('{"foo":"cat","bar":"dog"}')"#,
                BqValue::Array(vec![
                    BqValue::String("cat".into()),
                    BqValue::String("dog".into()),
                ]),
            ),
            (
                "SELECT bqutil.fn.url_decode('hello%20world', NULL)",
                BqValue::String("hello world".into()),
            ),
            (
                "SELECT bqutil.fn.url_encode('hello world', NULL)",
                BqValue::String("hello%20world".into()),
            ),
            (
                "SELECT bqutil.fn.url_param('https://example.com/?a=1&b=hello%20world#top', 'b')",
                BqValue::String("hello world".into()),
            ),
            (
                "SELECT bqutil.fn.url_keys('https://example.com/?a=1&b=2')",
                BqValue::Array(vec![
                    BqValue::String("a".into()),
                    BqValue::String("b".into()),
                ]),
            ),
            (
                "SELECT bqutil.fn.cw_editdistance('kitten', 'sitting')",
                BqValue::Int64(3),
            ),
            ("SELECT bqutil.fn.cw_editdistance(NULL, 'a')", BqValue::Null),
            (
                "SELECT bqutil.fn.cw_url_decode('a%20b')",
                BqValue::String("a b".into()),
            ),
            (
                "SELECT bqutil.fn.cw_url_encode('a b')",
                BqValue::String("a%20b".into()),
            ),
            (
                "SELECT bqutil.fn.cw_substring_index('www.example.com', '.', 2)",
                BqValue::String("www.example".into()),
            ),
        ],
    )
}

#[cfg(feature = "persistence")]
#[test]
fn bqutil_is_not_persisted_to_redb_snapshot() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("bq_lite.redb");

    {
        let mut handle = bq_lite_core::storage::persist::PersistHandle::open(&db_path)?;
        let mut eng = Engine::from_persist_handle(&mut handle, "my-proj")?;
        eng.load_bqutil()?;
        eng.exec("CREATE SCHEMA app")?;
        eng.exec("CREATE TABLE app.items (id INT64)")?;
        eng.exec("INSERT INTO app.items VALUES (1), (2)")?;
        eng.save_to_persist_handle(&mut handle)?;
    }

    // Reopen WITHOUT calling load_bqutil(): user table persists, bqutil does NOT.
    {
        let mut handle = bq_lite_core::storage::persist::PersistHandle::open(&db_path)?;
        let mut eng = Engine::from_persist_handle(&mut handle, "my-proj")?;
        assert!(eng.catalog().get_project(BQUTIL_PROJECT).is_none());
        assert_eq!(
            eval_one(&mut eng, "SELECT COUNT(*) FROM app.items")?,
            BqValue::Int64(2)
        );
        assert!(eng
            .exec("SELECT bqutil.fn.url_parse('https://example.com', 'HOST')")
            .is_err());

        // Calling load_bqutil() after reopening restores bqutil.fn without disturbing user data.
        eng.load_bqutil()?;
        assert_eq!(
            eval_one(
                &mut eng,
                "SELECT bqutil.fn.url_parse('https://example.com', 'HOST')"
            )?,
            BqValue::String("example.com".into())
        );
        assert_eq!(
            eval_one(&mut eng, "SELECT COUNT(*) FROM app.items")?,
            BqValue::Int64(2)
        );
    }
    Ok(())
}
