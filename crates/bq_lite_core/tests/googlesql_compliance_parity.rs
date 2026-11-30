use bq_lite_core::{BqValue, Engine};

#[test]
fn interval_and_civil_time_parity() {
    let e = Engine::new();
    let res = e
        .query(
            "SELECT
                CAST(CAST('P1Y2M3DT4H5M6.789S' AS INTERVAL) AS STRING),
                CAST(INTERVAL '-20 30' MONTH TO DAY AS STRING),
                CAST(INTERVAL 1 MONTH * 3.5 AS STRING),
                CAST(INTERVAL 2 HOUR / 4 AS STRING),
                INTERVAL 1 MONTH = INTERVAL 30 DAY,
                EXTRACT(YEAR FROM JUSTIFY_INTERVAL(INTERVAL '1-2 -12 -40:5:6.789' YEAR TO SECOND)),
                EXTRACT(HOUR FROM JUSTIFY_INTERVAL(INTERVAL '1-2 -12 -40:5:6.789' YEAR TO SECOND)),
                ADD_MONTHS(DATE '2025-02-28', 1),
                NEXT_DAY(DATE '2025-10-09', 'Thu'),
                LAST_DAY(DATE '2020-07-24', WEEK(MONDAY)),
                MONTHS_BETWEEN(DATE '2025-11-30', DATE '2024-10-31'),
                SAFE_CAST('bad' AS INTERVAL),
                ADD_MONTHS(CAST(NULL AS DATE), 1),
             ",
        )
        .unwrap();
    assert_eq!(
        res.rows[0][0],
        BqValue::String("1-2 3 4:5:6.789".to_owned())
    );
    assert_eq!(res.rows[0][1], BqValue::String("-1-8 30 0:0:0".to_owned()));
    assert_eq!(res.rows[0][2], BqValue::String("0-3 15 0:0:0".to_owned()));
    assert_eq!(res.rows[0][3], BqValue::String("0-0 0 0:30:0".to_owned()));
    assert_eq!(res.rows[0][4], BqValue::Bool(true));
    assert_eq!(res.rows[0][5], BqValue::Int64(1));
    assert_eq!(res.rows[0][6], BqValue::Int64(7));
    assert_eq!(
        res.rows[0][7],
        BqValue::Date(chrono::NaiveDate::from_ymd_opt(2025, 3, 31).unwrap())
    );
    assert_eq!(
        res.rows[0][8],
        BqValue::Date(chrono::NaiveDate::from_ymd_opt(2025, 10, 16).unwrap())
    );
    assert_eq!(
        res.rows[0][9],
        BqValue::Date(chrono::NaiveDate::from_ymd_opt(2020, 7, 26).unwrap())
    );
    assert_eq!(res.rows[0][10], BqValue::Float64(13.0));
    assert!(res.rows[0][11].is_null());
    assert!(res.rows[0][12].is_null());

    // Overflow & invalid errors
    assert!(e.query("SELECT ADD_MONTHS(DATE '9999-12-25', 1)").is_err());
    assert!(e
        .query("SELECT NEXT_DAY(DATE '2025-10-09', 'Moonday')")
        .is_err());
    assert!(e.query("SELECT CAST('P-' AS INTERVAL)").is_err());
}

#[test]
fn cast_format_json_and_range_parity() {
    let e = Engine::new();
    let res = e
        .query(
            "SELECT
                CAST(b'abc' AS STRING FORMAT 'base32'),
                CAST('MFRGG===' AS BYTES FORMAT 'base32'),
                CAST('-0x100' AS INT64),
                SAFE_CAST(123456 AS STRING(5)),
                CAST([1, NULL] AS JSON),
                JSON_QUERY(JSON '{\"a\":[{\"b\":1},[{\"b\":2}]]}', 'lax recursive $.a.b'),
                JSON_ARRAY_INSERT(JSON '{\"a\":[10,null]}', '$.a[1]', 'foo'),
                JSON_ARRAY_APPEND(JSON '{\"a\":[10]}', '$.a', 20),
                ARRAY_LENGTH(JSON_FLATTEN(JSON '[[1,[2]],3]')),
                RANGE_IS_START_UNBOUNDED(RANGE(CAST(NULL AS DATE), DATE '2025-01-01')),
                RANGE_IS_END_UNBOUNDED(RANGE(CAST(NULL AS DATE), CAST(NULL AS DATE))),
                SAFE.RANGE(DATE '2025-01-01', DATE '2025-01-01'),
                SAFE.RANGE_INTERSECT(RANGE(DATE '2025-01-01', DATE '2025-01-05'), RANGE(DATE '2025-01-10', DATE '2025-01-20'))",
        )
        .unwrap();
    assert_eq!(res.rows[0][0], BqValue::String("MFRGG===".to_owned()));
    assert_eq!(res.rows[0][1], BqValue::Bytes(b"abc".to_vec()));
    assert_eq!(res.rows[0][2], BqValue::Int64(-256));
    assert!(res.rows[0][3].is_null());
    assert_eq!(res.rows[0][4].to_string(), "[1,null]");
    assert_eq!(res.rows[0][5].to_string(), "[1,2]");
    assert_eq!(res.rows[0][6].to_string(), "{\"a\":[10,\"foo\",null]}");
    assert_eq!(res.rows[0][7].to_string(), "{\"a\":[10,20]}");
    assert_eq!(res.rows[0][8], BqValue::Int64(3));
    assert_eq!(res.rows[0][9], BqValue::Bool(true));
    assert_eq!(res.rows[0][10], BqValue::Bool(true));
    assert!(res.rows[0][11].is_null());
    assert!(res.rows[0][12].is_null());

    assert!(e.query("SELECT CAST(123456 AS STRING(5))").is_err());
    assert!(e
        .query("SELECT RANGE(DATE '2025-01-01', DATE '2025-01-01')")
        .is_err());
    assert!(e
        .query("SELECT RANGE_INTERSECT(RANGE(DATE '2025-01-01', DATE '2025-01-02'), RANGE(DATE '2025-01-05', DATE '2025-01-06'))")
        .is_err());
}

#[test]
fn strings_bytes_arrays_aggregates_and_tablesample_parity() {
    let e = Engine::new();
    let res = e
        .query(
            "SELECT
                SPLIT_SUBSTR('www.abc.com', '.', -2, 2),
                CHR(97),
                SOUNDEX('Robert'),
                BIT_COUNT(b'a'),
                'abc' '123',
                ARRAY_IS_DISTINCT([1, 2, 3]),
                ARRAY_IS_DISTINCT([1, NULL, NULL]),
                ARRAY_INCLUDES([1, 2, 3], x -> x > 2),
                ARRAY_INCLUDES_ALL([1, 2, 3], [1, 3]),
                ARRAY_LENGTH(ARRAY_FIRST_N([1, 2, 3, 4], 2)),
                ARRAY_OFFSET(['a', 'b', 'c'], 'b'),
                DEGREES(RADIANS(180)),
                SAFE.ASCII('\\xFF'),
                SAFE.TRANSLATE('apple', 'aa', 'bc'),
                SAFE.REGEXP_INSTR('abc', '(a)(b)'),
                SAFE.PARSE_NUMERIC(' - 1 2.34 ')",
        )
        .unwrap();
    assert_eq!(res.rows[0][0], BqValue::String("abc.com".to_owned()));
    assert_eq!(res.rows[0][1], BqValue::String("a".to_owned()));
    assert_eq!(res.rows[0][2], BqValue::String("R163".to_owned()));
    assert_eq!(res.rows[0][3], BqValue::Int64(3));
    assert_eq!(res.rows[0][4], BqValue::String("abc123".to_owned()));
    assert_eq!(res.rows[0][5], BqValue::Bool(true));
    assert_eq!(res.rows[0][6], BqValue::Bool(false));
    assert_eq!(res.rows[0][7], BqValue::Bool(true));
    assert_eq!(res.rows[0][8], BqValue::Bool(true));
    assert_eq!(res.rows[0][9], BqValue::Int64(2));
    assert_eq!(res.rows[0][10], BqValue::Int64(1));
    assert_eq!(res.rows[0][11], BqValue::Float64(180.0));
    assert!(res.rows[0][12].is_null());
    assert!(res.rows[0][13].is_null());
    assert!(res.rows[0][14].is_null());
    assert!(res.rows[0][15].is_null());
}

#[test]
fn aggregates_bytes_and_tablesample_parity() {
    let e = Engine::new();
    // BIT_AND/OR/XOR on BYTES, COUNTIF(DISTINCT), ARRAY_CONCAT_AGG, TABLESAMPLE
    let agg = e
        .query(
            "SELECT
                BIT_AND(b), BIT_OR(b), BIT_XOR(b),
                COUNTIF(DISTINCT b IS NOT NULL),
                STRING_AGG(CAST(b AS STRING)) IN ('ab,ac', 'ac,ab')
             FROM UNNEST([b'ab', b'ac']) AS b",
        )
        .unwrap();
    assert_eq!(agg.rows[0][0], BqValue::Bytes(vec![b'a', b'b' & b'c']));
    assert_eq!(agg.rows[0][1], BqValue::Bytes(vec![b'a', b'b' | b'c']));
    assert_eq!(agg.rows[0][2], BqValue::Bytes(vec![0, b'b' ^ b'c']));
    assert_eq!(agg.rows[0][3], BqValue::Int64(1));
    assert_eq!(agg.rows[0][4], BqValue::Bool(true));

    let ts = e
        .query("SELECT COUNT(*) FROM (SELECT * FROM UNNEST(GENERATE_ARRAY(1, 50))) TABLESAMPLE RESERVOIR(5 ROWS)")
        .unwrap();
    assert_eq!(ts.rows[0][0], BqValue::Int64(5));
}

#[test]
fn set_ops_by_name_struct_accessors_with_expr_and_temporal_coercion_parity() {
    let e = Engine::new();

    // INNER / LEFT / FULL UNION ALL BY NAME [ON (...)]
    let full = e
        .query(
            "SELECT 1 AS b, 2 AS a, 5 AS z
             FULL UNION ALL BY NAME ON (B, z, y)
             SELECT 6 AS y, 3 AS b, 4 AS a
             ORDER BY B",
        )
        .unwrap();
    assert_eq!(
        full.columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        vec!["B", "z", "y"]
    );
    assert_eq!(
        full.rows,
        vec![
            vec![BqValue::Int64(1), BqValue::Int64(5), BqValue::Null],
            vec![BqValue::Int64(3), BqValue::Null, BqValue::Int64(6)],
        ]
    );

    // STRUCT positional accessors, empty STRUCT<>(), WITH(...) expressions + expr.*
    let s = e
        .query(
            "SELECT
                STRUCT(10, 'hi')[OFFSET(0)],
                STRUCT(10, 'hi')[ORDINAL(2)],
                STRUCT(10, 'hi')[SAFE_OFFSET(9)],
                STRUCT<>() IS DISTINCT FROM CAST(NULL AS STRUCT<>),
                WITH(x AS ARRAY_AGG(v ORDER BY v), STRUCT(ARRAY_LENGTH(x) AS n, x[OFFSET(0)] AS first)).*
             FROM UNNEST([3, 1, 2]) AS v",
        )
        .unwrap();
    assert_eq!(s.rows[0][0], BqValue::Int64(10));
    assert_eq!(s.rows[0][1], BqValue::String("hi".to_owned()));
    assert!(s.rows[0][2].is_null());
    assert_eq!(s.rows[0][3], BqValue::Bool(true));
    assert_eq!(s.rows[0][4], BqValue::Int64(3));
    assert_eq!(s.rows[0][5], BqValue::Int64(1));
    assert!(e.query("SELECT STRUCT(1)[OFFSET(5)]").is_err());

    // IANA tz TIMESTAMP literals, temporal BETWEEN/IN with string literals, ARRAY<NUMERIC> float coercion
    let t = e
        .query(
            "SELECT
                TIMESTAMP '2013-07-22 16:24:00 Europe/London' > TIMESTAMP '2011-04-29 10:48:00 Europe/London',
                DATE '2020-05-01' BETWEEN '2020-01-01' AND '2020-12-31',
                DATE '2020-05-01' IN ('2020-05-01', '2020-06-01'),
                CAST(1.25 AS NUMERIC) IN UNNEST(ARRAY<NUMERIC>[1, 1.25, 2]),
                ROUND(NUMERIC '2.45', 1, CAST('ROUND_HALF_AWAY_FROM_ZERO' AS ROUNDING_MODE)),
                ST_X(ST_GEOGPOINT(-122.4, 37.8)),
                ST_Y(ST_GEOGPOINT(-122.4, 37.8))",
        )
        .unwrap();
    assert_eq!(t.rows[0][0], BqValue::Bool(true));
    assert_eq!(t.rows[0][1], BqValue::Bool(true));
    assert_eq!(t.rows[0][2], BqValue::Bool(true));
    assert_eq!(t.rows[0][3], BqValue::Bool(true));
    assert_eq!(t.rows[0][4].to_string(), "2.5");
    assert_eq!(t.rows[0][5], BqValue::Float64(-122.4));
    assert_eq!(t.rows[0][6], BqValue::Float64(37.8));
}

#[test]
fn grouping_sets_recursive_depth_pivot_constants_and_pk_dml_parity() {
    let mut e = Engine::new();

    // GROUPING SETS expression match + QUALIFY GROUPING(a) = 0
    let gs = e
        .query(
            "WITH t AS (SELECT 10 AS a, 'x' AS b UNION ALL SELECT 20, 'y')
             SELECT a, a + 1, COUNT(*) OVER ()
             FROM t
             GROUP BY GROUPING SETS(a, a + 1)
             QUALIFY GROUPING(a) = 0
             ORDER BY a",
        )
        .unwrap();
    assert_eq!(
        gs.rows,
        vec![
            vec![BqValue::Int64(10), BqValue::Int64(11), BqValue::Int64(4)],
            vec![BqValue::Int64(20), BqValue::Int64(21), BqValue::Int64(4)],
        ]
    );

    // WITH RECURSIVE WITH DEPTH AS depth BETWEEN 1 AND 3 + pipe set op recursion
    let rec = e
        .query(
            "WITH RECURSIVE t AS (
                SELECT 0 AS n
                UNION ALL
                SELECT MOD(n + 1, 3) AS n FROM t
             ) WITH DEPTH AS depth BETWEEN 1 AND 3
             SELECT n, depth FROM t ORDER BY depth",
        )
        .unwrap();
    assert_eq!(
        rec.rows,
        vec![
            vec![BqValue::Int64(1), BqValue::Int64(1)],
            vec![BqValue::Int64(2), BqValue::Int64(2)],
            vec![BqValue::Int64(0), BqValue::Int64(3)],
        ]
    );
    let pipe_rec = e
        .query(
            "WITH RECURSIVE t AS (
                (SELECT 1 AS a, 2 AS b)
                |> UNION DISTINCT BY NAME
                (SELECT b, a FROM t)
             )
             SELECT a, b FROM t",
        )
        .unwrap();
    assert_eq!(
        pipe_rec.rows,
        vec![vec![BqValue::Int64(1), BqValue::Int64(2)]]
    );

    // CREATE TEMP CONSTANT + PIVOT FOR (expr) + empty input + UNPIVOT qualified names
    e.exec("CREATE TEMP CONSTANT C10 = 10").unwrap();
    let piv = e
        .query(
            "SELECT _10 FROM (SELECT 10 AS k, 5 AS v FROM UNNEST([1]) WHERE FALSE)
             PIVOT(ANY_VALUE(v) FOR (k) IN (C10))",
        )
        .unwrap();
    assert_eq!(piv.rows, vec![vec![BqValue::Null]]);
    let unpiv = e
        .query(
            "SELECT lbl, val FROM (SELECT 1 AS a, 2 AS b) AS t
             UNPIVOT(val FOR lbl IN (t.a, t.b))
             ORDER BY lbl",
        )
        .unwrap();
    assert_eq!(
        unpiv.rows,
        vec![
            vec![BqValue::String("a".to_owned()), BqValue::Int64(1)],
            vec![BqValue::String("b".to_owned()), BqValue::Int64(2)],
        ]
    );
}

#[test]
fn primary_key_dml_modes_and_safe_analytic_parity() {
    let mut e = Engine::new();

    // PRIMARY KEY + INSERT OR IGNORE / REPLACE / UPDATE + THEN RETURN WITH ACTION + UPDATE PK error
    e.exec("CREATE SCHEMA pkds").unwrap();
    e.exec("CREATE TABLE pkds.kv (id INT64, v INT64, extra INT64, PRIMARY KEY (id))")
        .unwrap();
    e.exec("INSERT INTO pkds.kv VALUES (1, 10, 100), (2, 20, 200)")
        .unwrap();
    assert!(e.exec("INSERT INTO pkds.kv VALUES (1, 99, 999)").is_err());

    let ign = e
        .exec("INSERT OR IGNORE INTO pkds.kv VALUES (1, 99, 999), (3, 30, 300) THEN RETURN WITH ACTION *")
        .unwrap();
    assert_eq!(ign.rows_affected, 1);
    assert_eq!(ign.rows[0][3], BqValue::String("INSERT".to_owned()));

    let upd = e
        .exec("INSERT OR UPDATE INTO pkds.kv (id, v) VALUES (1, 55) THEN RETURN WITH ACTION *")
        .unwrap();
    assert_eq!(
        upd.rows[0],
        vec![
            BqValue::Int64(1),
            BqValue::Int64(55),
            BqValue::Int64(100),
            BqValue::String("UPDATE".to_owned()),
        ]
    );

    let rep = e
        .exec("INSERT OR REPLACE INTO pkds.kv (id, v) VALUES (2, 77) THEN RETURN WITH ACTION *")
        .unwrap();
    assert_eq!(
        rep.rows[0],
        vec![
            BqValue::Int64(2),
            BqValue::Int64(77),
            BqValue::Null,
            BqValue::String("REPLACE".to_owned()),
        ]
    );

    // UPDATE causing duplicate PK must fail
    assert!(e.exec("UPDATE pkds.kv SET id = 2 WHERE id = 1").is_err());

    // SAFE.SUM analytic suppresses INT64 overflow, but propagates arg division-by-zero
    let safe_win = e
        .query(
            "SELECT SAFE.SUM(v) OVER (ORDER BY k)
             FROM (SELECT 1 AS k, 9223372036854775807 AS v UNION ALL SELECT 2, 1)
             ORDER BY k",
        )
        .unwrap();
    assert_eq!(safe_win.rows[0][0], BqValue::Int64(i64::MAX));
    assert!(safe_win.rows[1][0].is_null());
    assert!(e
        .query("SELECT SAFE.SUM(1 / 0) OVER () FROM (SELECT 1 AS x)")
        .is_err());
}

#[test]
fn session_time_zone_cast_format_and_leap_seconds_parity() {
    let mut e = Engine::new();
    assert_eq!(e.default_time_zone(), "UTC");
    assert_eq!(
        e.query("SELECT @@time_zone").unwrap().rows[0][0],
        BqValue::String("UTC".to_owned())
    );

    e.exec("SET @@time_zone = 'America/Los_Angeles'").unwrap();
    assert_eq!(e.default_time_zone(), "America/Los_Angeles");
    assert_eq!(
        e.query("SELECT @@time_zone").unwrap().rows[0][0],
        BqValue::String("America/Los_Angeles".to_owned())
    );

    // Implicit timezone on TIMESTAMP literal, CAST, STRING, CONCAT, EXTRACT, PARSE_TIMESTAMP
    let res = e
        .query(
            "SELECT CAST(TIMESTAMP '2000-01-22 23:13:14' AS STRING),
                    STRING(TIMESTAMP '2014-02-28 10:20:30', 'Europe/Amsterdam'),
                    EXTRACT(HOUR FROM TIMESTAMP '2000-01-01 00:00:00'),
                    CONCAT(TIMESTAMP '2000-01-02 03:04:05.678'),
                    CAST(TIMESTAMP '2015-11-06 12:59:60.123456' AS TIME),
                    CAST(DATETIME '2015-11-06 12:59:60.123456' AS TIME),
                    CURRENT_DATETIME() = CURRENT_DATETIME,
                    EXTRACT(YEAR FROM PARSE_TIMESTAMP('%y', '0', 'UTC') AT TIME ZONE 'UTC'),
                    EXTRACT(YEAR FROM PARSE_TIMESTAMP('%y', '0', 'UTC'))",
        )
        .unwrap();
    assert_eq!(
        res.rows[0][0],
        BqValue::String("2000-01-22 23:13:14-08".to_owned())
    );
    assert_eq!(
        res.rows[0][1],
        BqValue::String("2014-02-28 19:20:30+01".to_owned())
    );
    assert_eq!(res.rows[0][2], BqValue::Int64(0));
    assert_eq!(
        res.rows[0][3],
        BqValue::String("2000-01-02 03:04:05.678-08".to_owned())
    );
    assert_eq!(res.rows[0][4].to_string(), "13:00:00.123456");
    assert_eq!(res.rows[0][5].to_string(), "13:00:00");
    assert_eq!(res.rows[0][6], BqValue::Bool(true));
    assert_eq!(res.rows[0][7], BqValue::Int64(2000));
    assert_eq!(res.rows[0][8], BqValue::Int64(1999));

    // Script-scoped SET @@time_zone + invalid timezone error
    let script_tz = e
        .exec_script("SET @@time_zone = 'UTC'; SELECT @@time_zone;")
        .unwrap();
    assert_eq!(script_tz.rows[0][0], BqValue::String("UTC".to_owned()));
    assert!(e.exec("SET @@time_zone = 'No/Such_Zone'").is_err());
}

#[test]
fn cast_format_validation_empty_defaults_and_parse_date_whitespace() {
    let e = Engine::new();
    let def_fmt = e
        .query(
            "SELECT EXTRACT(YEAR FROM d) = EXTRACT(YEAR FROM CURRENT_DATE()),
                    EXTRACT(MONTH FROM d) = EXTRACT(MONTH FROM CURRENT_DATE()),
                    CAST(d AS STRING FORMAT 'dd')
             FROM (SELECT CAST('' AS DATE FORMAT '') AS d)",
        )
        .unwrap();
    assert_eq!(
        def_fmt.rows[0],
        vec![
            BqValue::Bool(true),
            BqValue::Bool(true),
            BqValue::String("01".to_owned()),
        ]
    );
    assert!(e
        .query("SELECT CAST(DATE '2024-05-06' AS STRING FORMAT 'yyyymi')")
        .is_err());
    assert!(e
        .query("SELECT CAST(TIME '01:02:03' AS STRING FORMAT 'yyyymi')")
        .is_err());
    assert!(e
        .query("SELECT CAST(TIMESTAMP '2024-05-06 00:00:00 UTC' AS STRING FORMAT 'ab')")
        .is_err());
    assert!(e.query("SELECT PARSE_DATE('%Y%j', '2020 50')").is_err());
}

#[test]
fn compliance_batch_numeric_overflow_stats_and_trig_parity() {
    let e = Engine::new();

    // Exact NUMERIC / BIGNUMERIC literals + parameterized precision rounding/overflow + ARRAY type modifier
    let exact = e
        .query(
            "SELECT CAST(99999999999999999999999999999.999999999 AS NUMERIC),
                    CAST(1.234567890123456789 AS BIGNUMERIC)
                      IN UNNEST(ARRAY<BIGNUMERIC>[1, 2, 1.234567890123456789]),
                    CAST(1.238 AS NUMERIC(10, 2))",
        )
        .unwrap();
    assert_eq!(
        exact.rows[0][0].to_string(),
        "99999999999999999999999999999.999999999"
    );
    assert_eq!(exact.rows[0][1], BqValue::Bool(true));
    assert_eq!(exact.rows[0][2].to_string(), "1.24");
    assert!(e
        .query("SELECT CAST(9999999999999999999999999999.999999999 AS NUMERIC(29, 1))")
        .is_err());
    assert!(e
        .query("SELECT ARRAY<STRUCT<STRING(5)>>[STRUCT('123456')]")
        .is_err());

    // FLOAT64 overflow + SAFE_DIVIDE + AVG(INT64) non-overflow + STRING_AGG NULL delim + CORR/COVAR
    assert!(e.query("SELECT 1e300 / 1e-300").is_err());
    assert_eq!(
        e.query("SELECT SAFE_DIVIDE(1e300, 1e-300)").unwrap().rows[0][0],
        BqValue::Null
    );
    assert!(e
        .query("SELECT SUM(x) FROM (SELECT 1.1e308 AS x UNION ALL SELECT 1.2e308)")
        .is_err());
    assert!(e
        .query("SELECT STRING_AGG('a', NULL) FROM UNNEST([1])")
        .is_err());
    assert_eq!(
        e.query("SELECT SAFE.STRING_AGG('a', NULL) FROM UNNEST([1])")
            .unwrap()
            .rows[0][0],
        BqValue::Null
    );
    let avg_big = e
        .query(
            "SELECT AVG(x) FROM (SELECT 9223372036854775807 AS x UNION ALL SELECT 9223372036854775807)",
        )
        .unwrap();
    assert!(matches!(avg_big.rows[0][0], BqValue::Float64(f) if f > 9e18));
    let stats = e
        .query(
            "SELECT COVAR_POP(x, y), COVAR_SAMP(x, y), CORR(x, y)
             FROM (SELECT 1.0 AS x, 2.0 AS y UNION ALL SELECT 2.0, 4.0 UNION ALL SELECT 3.0, 6.0)",
        )
        .unwrap();
    assert!(matches!(stats.rows[0][2], BqValue::Float64(f) if (f - 1.0).abs() < 1e-9));

    // Reciprocal trig functions (happy + NULL + 0 error + SAFE.)
    let trig = e
        .query(
            "SELECT SAFE.CSC(0), SAFE.COT(0), SAFE.CSCH(0), SAFE.COTH(0),
                    SEC(0), SECH(0), COT(CAST(NULL AS FLOAT64))",
        )
        .unwrap();
    assert_eq!(
        trig.rows[0],
        vec![
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
            BqValue::Null,
            BqValue::Float64(1.0),
            BqValue::Float64(1.0),
            BqValue::Null,
        ]
    );
    assert!(e.query("SELECT CSC(0)").is_err());
    assert!(e.query("SELECT COT(0)").is_err());
}

#[test]
fn compliance_batch_bytes_regex_format_and_json_parity() {
    let e = Engine::new();
    let str_rx = e
        .query(
            r#"SELECT REGEXP_MATCH(b"xE2\x82\xAC", b"xE2.\xAC"),
                      REGEXP_INSTR(b"щцфщфф", b"щ(.).", 1, 2),
                      REGEXP_INSTR("-2020-jack", "", 2),
                      FORMAT('%*i', 6, 13),
                      FORMAT('%0.*d', 4, 12),
                      FORMAT('%*d', CAST(NULL AS INT64), 12),
                      JSON_EXTRACT('{"a": "foo1", "a": "foo2"}', '$.a'),
                      JSON_VALUE('{"a": "foo1", "a": "foo2"}', '$.a')"#,
        )
        .unwrap();
    assert_eq!(
        str_rx.rows[0],
        vec![
            BqValue::Bool(true),
            BqValue::Int64(9),
            BqValue::Int64(0),
            BqValue::String("    13".to_owned()),
            BqValue::String("0012".to_owned()),
            BqValue::Null,
            BqValue::String("\"foo1\"".to_owned()),
            BqValue::String("foo1".to_owned()),
        ]
    );
    assert!(e.query("SELECT FORMAT('%d', 1, 2)").is_err());
}

#[test]
fn compliance_batch_queries_pivot_and_routines_parity() {
    let mut e = Engine::new();

    // UNION ALL string literal coercion + grouped IF short-circuit
    let query_fixes = e
        .query(
            "WITH u AS (
                SELECT DATE '2024-01-01' AS d
                UNION ALL
                SELECT '2024-01-02'
             )
             SELECT COUNT(*), IF(1 > 0, SUM(1), SUM(1 / 0)) FROM u",
        )
        .unwrap();
    assert_eq!(query_fixes.rows[0][0], BqValue::Int64(2));
    assert_eq!(query_fixes.rows[0][1], BqValue::Float64(2.0));

    // Consecutive JOIN ... JOIN ... ON ... ON ...
    let consec_join = e
        .query(
            "SELECT r.id, s.v, d.tag
             FROM (SELECT 1 AS id) r
             JOIN (SELECT 1 AS id, 'ok' AS v) s
             JOIN (SELECT 1 AS id, 't' AS tag) d
               ON s.id = d.id
               ON r.id = s.id",
        )
        .unwrap();
    assert_eq!(
        consec_join.rows[0],
        vec![
            BqValue::Int64(1),
            BqValue::String("ok".to_owned()),
            BqValue::String("t".to_owned()),
        ]
    );

    // PIVOT per-row non-deterministic aggregate pre-eval
    let piv_rand = e
        .query(
            "SELECT s1_a = s1_b, s1_a != s2_a
             FROM (SELECT 1 AS k UNION ALL SELECT 1)
             PIVOT (SUM(RAND()) AS s1, SUM(RAND()) AS s2 FOR k IN (1 AS a, 1 AS b))",
        )
        .unwrap();
    assert_eq!(
        piv_rand.rows[0],
        vec![BqValue::Bool(true), BqValue::Bool(true)]
    );

    // Templated ANY TYPE UDF + DEFAULT param + nested TABLE tvf() argument
    e.exec("CREATE SCHEMA tvfds").unwrap();
    e.exec("CREATE TEMP FUNCTION id_any(x ANY TYPE) AS (x)")
        .unwrap();
    e.exec("CREATE TEMP FUNCTION opt_num(x NUMERIC(10, 2) DEFAULT 1.238) AS (x)")
        .unwrap();
    e.exec("CREATE TABLE FUNCTION tvfds.base_rows() AS SELECT 1 AS k UNION ALL SELECT 2")
        .unwrap();
    e.exec("CREATE TABLE FUNCTION tvfds.wrap_rows(t ANY TABLE) AS SELECT k * 10 AS k10 FROM t")
        .unwrap();
    let routines = e
        .query(
            "SELECT id_any(42), id_any('hi'), opt_num(), opt_num(4.567),
                    (SELECT SUM(k10) FROM tvfds.wrap_rows(TABLE tvfds.base_rows()))",
        )
        .unwrap();
    assert_eq!(routines.rows[0][0], BqValue::Int64(42));
    assert_eq!(routines.rows[0][1], BqValue::String("hi".to_owned()));
    assert_eq!(routines.rows[0][2].to_string(), "1.24");
    assert_eq!(routines.rows[0][3].to_string(), "4.57");
    assert_eq!(routines.rows[0][4], BqValue::Int64(30));
}
