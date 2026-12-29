//! Differential property-based tests asserting equivalence between optimized fast paths
//! (`agg_stream`, `join_stream`, `sort_stream`, `window_dedup`, `exists_decorr`, `json_fast`)
//! and their general/fallback execution paths across random tables containing `NULL`s,
//! duplicate keys, `NaN`, `-0.0`, and empty inputs.

use std::fmt::Write as _;

use bq_lite_core::{BqValue, Engine, QueryResult};
use proptest::prelude::*;

#[derive(Debug, Clone)]
struct SampleRow {
    k: Option<i64>,
    f: Option<f64>,
    s: Option<String>,
    b: Option<bool>,
    n: Option<&'static str>,
    d: Option<&'static str>,
}

fn arb_opt_i64() -> impl Strategy<Value = Option<i64>> {
    prop_oneof![
        2 => Just(None),
        5 => (-2i64..=3i64).prop_map(Some),
    ]
}

fn arb_opt_f64() -> impl Strategy<Value = Option<f64>> {
    prop_oneof![
        2 => Just(None),
        1 => Just(Some(f64::NAN)),
        1 => Just(Some(-0.0)),
        1 => Just(Some(0.0)),
        1 => Just(Some(-2.5)),
        1 => Just(Some(1.5)),
        1 => Just(Some(3.0)),
    ]
}

fn arb_opt_str() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        2 => Just(None),
        1 => Just(Some(String::new())),
        2 => Just(Some("a".to_owned())),
        2 => Just(Some("b".to_owned())),
        1 => Just(Some("c".to_owned())),
    ]
}

fn arb_opt_bool() -> impl Strategy<Value = Option<bool>> {
    prop_oneof![
        1 => Just(None),
        2 => Just(Some(true)),
        2 => Just(Some(false)),
    ]
}

fn arb_opt_numeric() -> impl Strategy<Value = Option<&'static str>> {
    prop_oneof![
        2 => Just(None),
        1 => Just(Some("-2.5")),
        1 => Just(Some("0")),
        1 => Just(Some("1")),
        1 => Just(Some("1.5")),
        1 => Just(Some("3")),
    ]
}

fn arb_opt_date() -> impl Strategy<Value = Option<&'static str>> {
    prop_oneof![
        2 => Just(None),
        2 => Just(Some("2026-01-01")),
        2 => Just(Some("2026-01-02")),
        1 => Just(Some("2026-01-03")),
    ]
}

fn arb_row() -> impl Strategy<Value = SampleRow> {
    (
        arb_opt_i64(),
        arb_opt_f64(),
        arb_opt_str(),
        arb_opt_bool(),
        arb_opt_numeric(),
        arb_opt_date(),
    )
        .prop_map(|(k, f, s, b, n, d)| SampleRow { k, f, s, b, n, d })
}

fn arb_rows(max_len: usize) -> impl Strategy<Value = Vec<SampleRow>> {
    prop::collection::vec(arb_row(), 0..=max_len)
}

fn format_f64_sql(v: f64) -> String {
    if v.is_nan() {
        "CAST('NaN' AS FLOAT64)".to_owned()
    } else if v.is_sign_negative() && v.to_bits() == (-0.0f64).to_bits() {
        "-0.0".to_owned()
    } else {
        format!("{v:?}")
    }
}

fn seed_table(engine: &mut Engine, name: &str, rows: &[SampleRow]) {
    assert!(
        engine.exec("CREATE SCHEMA IF NOT EXISTS ds").is_ok(),
        "CREATE SCHEMA failed"
    );
    let ddl = format!(
        "CREATE TABLE ds.{name} (id INT64, k INT64, f FLOAT64, s STRING, b BOOL, n NUMERIC, d DATE)"
    );
    assert!(engine.exec(&ddl).is_ok(), "DDL failed: {ddl}");
    if rows.is_empty() {
        return;
    }
    let mut sql = format!("INSERT INTO ds.{name} VALUES ");
    for (idx, row) in rows.iter().enumerate() {
        if idx > 0 {
            sql.push_str(", ");
        }
        let k_s = row.k.map_or_else(|| "NULL".to_owned(), |v| v.to_string());
        let f_s = row.f.map_or_else(|| "NULL".to_owned(), format_f64_sql);
        let s_s = row
            .s
            .as_ref()
            .map_or_else(|| "NULL".to_owned(), |v| format!("'{v}'"));
        let b_s = row.b.map_or("NULL", |v| if v { "TRUE" } else { "FALSE" });
        let n_s = row
            .n
            .map_or_else(|| "NULL".to_owned(), |v| format!("NUMERIC '{v}'"));
        let d_s = row
            .d
            .map_or_else(|| "NULL".to_owned(), |v| format!("DATE '{v}'"));
        let _ = write!(sql, "({idx}, {k_s}, {f_s}, {s_s}, {b_s}, {n_s}, {d_s})");
    }
    assert!(engine.exec(&sql).is_ok(), "INSERT failed: {sql}");
}

fn canonical_val(v: &BqValue) -> String {
    match v {
        BqValue::Float64(x) => {
            if x.is_nan() {
                "F:NaN".to_owned()
            } else if x.to_bits() == (-0.0f64).to_bits() || x.to_bits() == 0.0f64.to_bits() {
                "F:0.0".to_owned()
            } else {
                // Round to 12 significant digits so summation order diffs in FLOAT64 don't flake.
                format!("F:{x:.9e}")
            }
        }
        BqValue::Array(items) => {
            let inner: Vec<String> = items.iter().map(canonical_val).collect();
            format!("[{}]", inner.join(","))
        }
        BqValue::Struct(fields) => {
            let inner: Vec<String> = fields
                .iter()
                .map(|f| format!("{:?}:{}", f.name, canonical_val(&f.value)))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        BqValue::Null
        | BqValue::Bool(_)
        | BqValue::Int64(_)
        | BqValue::Numeric(_)
        | BqValue::BigNumeric(_)
        | BqValue::String(_)
        | BqValue::StringCi(_)
        | BqValue::Bytes(_)
        | BqValue::Date(_)
        | BqValue::Datetime(_)
        | BqValue::Time(_)
        | BqValue::Timestamp(_)
        | BqValue::Interval(_)
        | BqValue::Json(_)
        | BqValue::Geography(_)
        | BqValue::Range(_) => format!("{v:?}"),
    }
}

fn canonical_rows(res: &QueryResult) -> Vec<Vec<String>> {
    res.rows
        .iter()
        .map(|row| row.iter().map(canonical_val).collect())
        .collect()
}

fn assert_same_schema(fast: &QueryResult, slow: &QueryResult, ctx: &str) {
    let fast_cols: Vec<_> = fast.columns.iter().map(|c| (&c.name, &c.ty)).collect();
    let slow_cols: Vec<_> = slow.columns.iter().map(|c| (&c.name, &c.ty)).collect();
    assert_eq!(fast_cols, slow_cols, "schema mismatch for {ctx}");
}

fn assert_same_multiset(fast: &QueryResult, slow: &QueryResult, ctx: &str) {
    assert_same_schema(fast, slow, ctx);
    let mut f_rows = canonical_rows(fast);
    let mut s_rows = canonical_rows(slow);
    f_rows.sort();
    s_rows.sort();
    assert_eq!(f_rows, s_rows, "multiset mismatch for {ctx}");
}

fn assert_same_ordered(fast: &QueryResult, slow: &QueryResult, ctx: &str) {
    assert_same_schema(fast, slow, ctx);
    assert_eq!(
        canonical_rows(fast),
        canonical_rows(slow),
        "ordered row mismatch for {ctx}"
    );
}

fn arb_json_leaf() -> impl Strategy<Value = serde_json::Value> {
    prop_oneof![
        Just(serde_json::Value::Null),
        any::<bool>().prop_map(serde_json::Value::Bool),
        (-1000i64..=1000i64).prop_map(serde_json::Value::from),
        prop_oneof![Just(0.0f64), Just(-0.5f64), Just(3.125f64), Just(1e12f64)]
            .prop_filter_map("finite JSON float", serde_json::Number::from_f64)
            .prop_map(serde_json::Value::Number),
        prop_oneof![
            Just("hello"),
            Just(""),
            Just("a\"b\\c"),
            Just("line1\nline2"),
            Just("café"),
        ]
        .prop_map(|s| serde_json::Value::String(s.to_owned())),
    ]
}

fn arb_json_doc() -> impl Strategy<Value = serde_json::Value> {
    arb_json_leaf().prop_recursive(2, 16, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..=4).prop_map(serde_json::Value::Array),
            prop::collection::vec(
                (prop::sample::select(vec!["a", "b", "c", "arr", "x"]), inner),
                0..=4
            )
            .prop_map(|entries| {
                let mut map = serde_json::Map::new();
                for (k, v) in entries {
                    map.insert(k.to_owned(), v);
                }
                serde_json::Value::Object(map)
            }),
        ]
    })
}

fn arb_json_path() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        "$",
        "$.a",
        "$.b",
        "$.a.b",
        "$.a.x",
        "$.arr[0]",
        "$.arr[1]",
        "$.arr[1].x",
        "$.missing",
        "$[0]",
        "$[1]",
    ])
}

fn fastpath_proptest_config() -> ProptestConfig {
    let mut cfg = ProptestConfig::default();
    if std::env::var_os("PROPTEST_CASES").is_none() {
        cfg.cases = 64;
    }
    cfg
}

proptest! {
    #![proptest_config(fastpath_proptest_config())]

    #[test]
    fn diff_agg_stream_vs_fallback(rows in arb_rows(24)) {
        let mut engine = Engine::new();
        seed_table(&mut engine, "t", &rows);

        let proj = "k, COUNT(*) AS cnt, COUNT(k) AS ck, COUNT(f) AS cf, \
                    COUNTIF(b) AS cb, SUM(k) AS sk, SUM(f) AS sf, AVG(f) AS af, \
                    MIN(k) AS mink, MAX(k) AS maxk, MIN(s) AS mins, MAX(s) AS maxs, \
                    LOGICAL_AND(b) AS la, LOGICAL_OR(b) AS lo, \
                    BIT_AND(k) AS ba, BIT_OR(k) AS bo, BIT_XOR(k) AS bx, \
                    ARRAY_AGG(id IGNORE NULLS ORDER BY id) AS ids";
        let fast = engine.query(&format!("SELECT {proj} FROM ds.t GROUP BY k")).unwrap();
        let slow = engine
            .query(&format!("SELECT {proj} FROM ds.t GROUP BY k HAVING TRUE"))
            .unwrap();
        assert_same_multiset(&fast, &slow, "GROUP BY k");

        let fast_ord = engine
            .query("SELECT k, s, COUNT(*) AS c, SUM(k) AS sk FROM ds.t GROUP BY k, s ORDER BY k NULLS LAST, s NULLS FIRST")
            .unwrap();
        let slow_ord = engine
            .query("SELECT k, s, COUNT(*) AS c, SUM(k) AS sk FROM ds.t GROUP BY k, s HAVING TRUE ORDER BY k NULLS LAST, s NULLS FIRST")
            .unwrap();
        assert_same_ordered(&fast_ord, &slow_ord, "GROUP BY k, s ORDER BY");

        let fast_glob = engine
            .query("SELECT COUNT(*) AS c, SUM(k) AS sk, MIN(s) AS ms FROM ds.t")
            .unwrap();
        let slow_glob = engine
            .query("SELECT COUNT(*) AS c, SUM(k) AS sk, MIN(s) AS ms FROM ds.t HAVING TRUE")
            .unwrap();
        assert_same_ordered(&fast_glob, &slow_glob, "global agg");

        let fast_dist = engine.query("SELECT DISTINCT k, s, b FROM ds.t").unwrap();
        let slow_dist = engine
            .query("SELECT DISTINCT k, s, b FROM (SELECT * FROM ds.t WHERE TRUE)")
            .unwrap();
        assert_same_multiset(&fast_dist, &slow_dist, "SELECT DISTINCT");
    }

    #[test]
    fn diff_join_stream_vs_nested_loop(
        left_rows in arb_rows(12),
        right_rows in arb_rows(12),
        is_left_join in any::<bool>(),
    ) {
        let mut engine = Engine::new();
        seed_table(&mut engine, "l", &left_rows);
        seed_table(&mut engine, "r", &right_rows);

        let kw = if is_left_join { "LEFT JOIN" } else { "INNER JOIN" };

        for (label, fast_on, slow_on) in [
            ("int64 key", "l.k = r.k", "(l.k = r.k OR FALSE)"),
            ("float64 key", "l.f = r.f", "(l.f = r.f OR FALSE)"),
            (
                "multi key + residual",
                "l.k = r.k AND l.s = r.s AND COALESCE(l.id, 0) <= COALESCE(r.id, 0)",
                "(l.k = r.k OR FALSE) AND l.s = r.s AND COALESCE(l.id, 0) <= COALESCE(r.id, 0)",
            ),
        ] {
            let fast_sql = format!(
                "SELECT l.id AS lid, r.id AS rid, l.k AS lk, r.k AS rk \
                 FROM ds.l {kw} ds.r ON {fast_on}"
            );
            let slow_sql = format!(
                "SELECT l.id AS lid, r.id AS rid, l.k AS lk, r.k AS rk \
                 FROM ds.l {kw} ds.r ON {slow_on}"
            );
            let fast = engine.query(&fast_sql).unwrap();
            let slow = engine.query(&slow_sql).unwrap();
            assert_same_multiset(&fast, &slow, &format!("{kw} {label}"));
        }

        // Streaming JOIN + GROUP BY alias + ORDER BY vs HAVING TRUE fallback.
        let fast_jg = engine
            .query(&format!(
                "SELECT l.k AS gk, COUNT(*) AS cnt, COUNT(r.id) AS matched, SUM(r.k) AS sr \
                 FROM ds.l {kw} ds.r ON l.k = r.k GROUP BY gk ORDER BY gk NULLS LAST"
            ))
            .unwrap();
        let slow_jg = engine
            .query(&format!(
                "SELECT l.k AS gk, COUNT(*) AS cnt, COUNT(r.id) AS matched, SUM(r.k) AS sr \
                 FROM ds.l {kw} ds.r ON (l.k = r.k OR FALSE) GROUP BY gk HAVING TRUE ORDER BY gk NULLS LAST"
            ))
            .unwrap();
        assert_same_ordered(&fast_jg, &slow_jg, &format!("{kw} + GROUP BY alias"));
    }

    #[test]
    fn diff_outer_and_using_joins(
        left_rows in arb_rows(10),
        right_rows in arb_rows(10),
    ) {
        let mut engine = Engine::new();
        seed_table(&mut engine, "l", &left_rows);
        seed_table(&mut engine, "r", &right_rows);

        for kw in ["RIGHT JOIN", "FULL OUTER JOIN"] {
            let fast = engine
                .query(&format!(
                    "SELECT l.id AS lid, r.id AS rid, l.k AS lk, r.k AS rk \
                     FROM ds.l {kw} ds.r ON l.k = r.k"
                ))
                .unwrap();
            let slow = engine
                .query(&format!(
                    "SELECT l.id AS lid, r.id AS rid, l.k AS lk, r.k AS rk \
                     FROM ds.l {kw} ds.r ON (l.k = r.k OR FALSE)"
                ))
                .unwrap();
            assert_same_multiset(&fast, &slow, &format!("{kw} ON k"));
        }

        for kw in ["INNER JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL OUTER JOIN"] {
            let using_res = engine
                .query(&format!(
                    "SELECT k, l.id AS lid, r.id AS rid FROM ds.l {kw} ds.r USING (k)"
                ))
                .unwrap();
            let on_res = engine
                .query(&format!(
                    "SELECT COALESCE(l.k, r.k) AS k, l.id AS lid, r.id AS rid \
                     FROM ds.l {kw} ds.r ON (l.k = r.k OR FALSE)"
                ))
                .unwrap();
            assert_same_multiset(&using_res, &on_res, &format!("{kw} USING (k)"));
        }
    }

    #[test]
    fn diff_numeric_and_date_fastpaths(
        left_rows in arb_rows(12),
        right_rows in arb_rows(12),
        limit in 0usize..=8,
        offset in 0usize..=6,
    ) {
        let mut engine = Engine::new();
        seed_table(&mut engine, "l", &left_rows);
        seed_table(&mut engine, "r", &right_rows);

        // NUMERIC and DATE in streaming GROUP BY.
        let fast_agg = engine
            .query("SELECT n, d, COUNT(*) AS c, SUM(n) AS sn, MIN(d) AS md, MAX(n) AS mx FROM ds.l GROUP BY n, d")
            .unwrap();
        let slow_agg = engine
            .query("SELECT n, d, COUNT(*) AS c, SUM(n) AS sn, MIN(d) AS md, MAX(n) AS mx FROM ds.l GROUP BY n, d HAVING TRUE")
            .unwrap();
        assert_same_multiset(&fast_agg, &slow_agg, "NUMERIC/DATE GROUP BY");

        // NUMERIC and DATE in streaming Top-K ORDER BY.
        for col in ["n", "d"] {
            let fast_topk = engine
                .query(&format!(
                    "SELECT id, {col} FROM ds.l ORDER BY {col} DESC NULLS LAST, id ASC LIMIT {limit} OFFSET {offset}"
                ))
                .unwrap();
            let slow_topk = engine
                .query(&format!(
                    "SELECT * FROM (SELECT id, {col} FROM ds.l ORDER BY {col} DESC NULLS LAST, id ASC) LIMIT {limit} OFFSET {offset}"
                ))
                .unwrap();
            assert_same_ordered(&fast_topk, &slow_topk, &format!("top-k ORDER BY {col}"));
        }

        // Cross-type (INT64/FLOAT64 vs NUMERIC) and DATE equi-joins & correlated EXISTS.
        for (label, fast_cond, slow_cond) in [
            ("NUMERIC = NUMERIC", "l.n = r.n", "(l.n = r.n OR FALSE)"),
            ("INT64 = NUMERIC", "l.k = r.n", "(l.k = r.n OR FALSE)"),
            ("FLOAT64 = NUMERIC", "l.f = r.n", "(l.f = r.n OR FALSE)"),
            ("DATE = DATE", "l.d = r.d", "(l.d = r.d OR FALSE)"),
            ("DATE = DATETIME", "l.d = CAST(r.d AS DATETIME)", "(l.d = CAST(r.d AS DATETIME) OR FALSE)"),
        ] {
            let fast_j = engine
                .query(&format!("SELECT l.id AS lid, r.id AS rid FROM ds.l LEFT JOIN ds.r ON {fast_cond}"))
                .unwrap();
            let slow_j = engine
                .query(&format!("SELECT l.id AS lid, r.id AS rid FROM ds.l LEFT JOIN ds.r ON {slow_cond}"))
                .unwrap();
            assert_same_multiset(&fast_j, &slow_j, &format!("LEFT JOIN {label}"));

            let fast_ex = engine
                .query(&format!("SELECT l.id FROM ds.l WHERE EXISTS (SELECT 1 FROM ds.r WHERE {fast_cond})"))
                .unwrap();
            let slow_ex = engine
                .query(&format!("SELECT l.id FROM ds.l WHERE EXISTS (SELECT 1 FROM ds.r WHERE {slow_cond})"))
                .unwrap();
            assert_same_multiset(&fast_ex, &slow_ex, &format!("EXISTS {label}"));
        }
    }

    #[test]
    fn diff_sort_stream_topk_vs_full_sort(
        rows in arb_rows(28),
        limit in 0usize..=10,
        offset in 0usize..=8,
        desc in any::<bool>(),
        nulls_last in any::<bool>(),
    ) {
        let mut engine = Engine::new();
        seed_table(&mut engine, "t", &rows);

        let dir = if desc { "DESC" } else { "ASC" };
        let nulls = if nulls_last { "NULLS LAST" } else { "NULLS FIRST" };

        let fast_sql = format!(
            "SELECT id, k, f, s FROM ds.t ORDER BY f {dir} {nulls}, id ASC LIMIT {limit} OFFSET {offset}"
        );
        let slow_sql = format!(
            "SELECT * FROM (SELECT id, k, f, s FROM ds.t ORDER BY f {dir} {nulls}, id ASC) \
             LIMIT {limit} OFFSET {offset}"
        );
        let fast = engine.query(&fast_sql).unwrap();
        let slow = engine.query(&slow_sql).unwrap();
        assert_same_ordered(&fast, &slow, "sort_stream top-k");

        let fast_filt = engine
            .query(&format!(
                "SELECT id, k, f, s FROM ds.t WHERE k IS NOT NULL OR b = TRUE \
                 ORDER BY k {dir} {nulls}, id ASC LIMIT {limit} OFFSET {offset}"
            ))
            .unwrap();
        let slow_filt = engine
            .query(&format!(
                "SELECT * FROM (SELECT id, k, f, s FROM ds.t WHERE k IS NOT NULL OR b = TRUE \
                 ORDER BY k {dir} {nulls}, id ASC) LIMIT {limit} OFFSET {offset}"
            ))
            .unwrap();
        assert_same_ordered(&fast_filt, &slow_filt, "sort_stream top-k filtered");
    }

    #[test]
    fn diff_window_dedup_vs_general_window(
        rows in arb_rows(24),
        desc in any::<bool>(),
        nulls_last in any::<bool>(),
    ) {
        let mut engine = Engine::new();
        seed_table(&mut engine, "t", &rows);

        let dir = if desc { "DESC" } else { "ASC" };
        let nulls = if nulls_last { "NULLS LAST" } else { "NULLS FIRST" };
        let over = format!("PARTITION BY k ORDER BY f {dir} {nulls}, id ASC");

        let fast_qualify = engine
            .query(&format!(
                "SELECT id, k, f, s FROM ds.t QUALIFY ROW_NUMBER() OVER ({over}) = 1"
            ))
            .unwrap();
        let fast_derived = engine
            .query(&format!(
                "SELECT id, k, f, s FROM (SELECT id, k, f, s, ROW_NUMBER() OVER ({over}) AS rn FROM ds.t) WHERE rn = 1"
            ))
            .unwrap();
        let slow_general = engine
            .query(&format!(
                "SELECT id, k, f, s FROM ds.t QUALIFY ROW_NUMBER() OVER ({over}) < 2"
            ))
            .unwrap();

        assert_same_multiset(&fast_qualify, &slow_general, "window_dedup QUALIFY = 1");
        assert_same_multiset(&fast_derived, &slow_general, "window_dedup derived rn = 1");
    }

    #[test]
    fn diff_exists_decorr_vs_row_by_row(
        left_rows in arb_rows(12),
        right_rows in arb_rows(12),
        negated in any::<bool>(),
    ) {
        let mut engine = Engine::new();
        seed_table(&mut engine, "l", &left_rows);
        seed_table(&mut engine, "r", &right_rows);

        let op = if negated { "NOT EXISTS" } else { "EXISTS" };

        for (label, fast_where, slow_where) in [
            ("int64 key", "r.k = l.k", "(r.k = l.k OR FALSE)"),
            ("string key", "r.s = l.s", "(r.s = l.s OR FALSE)"),
            ("float64 key", "r.f = l.f", "(r.f = l.f OR FALSE)"),
            (
                "multi-key + residual",
                "r.k = l.k AND r.s = l.s AND r.id >= l.id",
                "(r.k = l.k OR FALSE) AND r.s = l.s AND r.id >= l.id",
            ),
            (
                "inner + outer filter",
                "r.k = l.k AND r.b = TRUE AND l.id >= 0",
                "(r.k = l.k OR FALSE) AND r.b = TRUE AND l.id >= 0",
            ),
        ] {
            let fast = engine
                .query(&format!(
                    "SELECT l.id FROM ds.l WHERE {op} (SELECT 1 FROM ds.r WHERE {fast_where})"
                ))
                .unwrap();
            let slow = engine
                .query(&format!(
                    "SELECT l.id FROM ds.l WHERE {op} (SELECT 1 FROM ds.r WHERE {slow_where})"
                ))
                .unwrap();
            assert_same_multiset(&fast, &slow, &format!("{op} {label}"));
        }
    }

    #[test]
    fn diff_json_fast_vs_dom(doc in arb_json_doc(), path in arb_json_path()) {
        let engine = Engine::new();
        let raw = doc.to_string();
        let escaped = raw.replace('\\', "\\\\").replace('\'', "\\'");

        for fn_name in ["JSON_VALUE", "JSON_EXTRACT_SCALAR"] {
            let fast = engine
                .query(&format!("SELECT {fn_name}('{escaped}', '{path}') AS v"))
                .unwrap();
            let slow = engine
                .query(&format!(
                    "SELECT {fn_name}(PARSE_JSON('{escaped}'), '{path}') AS v"
                ))
                .unwrap();
            assert_same_ordered(&fast, &slow, &format!("{fn_name} on {path}"));
        }
    }
}

#[test]
fn diff_json_fast_duplicate_keys_and_invalid_json() {
    let engine = Engine::new();
    for raw in [
        r#"{"a": 1, "a": 2}"#,
        r#"{"a": {"b": "first"}, "a": {"b": "second"}}"#,
        r#"{"a": null, "a": "later"}"#,
        r#"{"x": [1, 2, 3], "y": true, "z": -0.5}"#,
    ] {
        let escaped = raw.replace('\\', "\\\\").replace('\'', "\\'");
        for path in ["$", "$.a", "$.a.b", "$.x[1]", "$.y", "$.z"] {
            let fast = engine
                .query(&format!("SELECT JSON_VALUE('{escaped}', '{path}') AS v"))
                .unwrap();
            let slow = engine
                .query(&format!(
                    "SELECT JSON_VALUE(PARSE_JSON('{escaped}'), '{path}') AS v"
                ))
                .unwrap();
            assert_same_ordered(&fast, &slow, &format!("dup/edge JSON {raw} @ {path}"));
        }
    }

    for bad in ["", "{", "[1, 2"] {
        let escaped = bad.replace('\\', "\\\\").replace('\'', "\\'");
        let fast = engine
            .query(&format!("SELECT SAFE.JSON_VALUE('{escaped}', '$.a') AS v"))
            .unwrap();
        let slow = engine
            .query(&format!(
                "SELECT SAFE.JSON_VALUE(SAFE.PARSE_JSON('{escaped}'), '$.a') AS v"
            ))
            .unwrap();
        assert_same_ordered(&fast, &slow, &format!("invalid JSON {bad}"));
    }
}
