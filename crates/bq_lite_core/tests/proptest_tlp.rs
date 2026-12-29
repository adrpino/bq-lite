//! Ternary Logic Partitioning (TLP) metamorphic property-based tests across
//! `WHERE`, `CASE`, `HAVING`, `QUALIFY`, `JOIN`, and `EXISTS`.
//!
//! For any deterministic 3-valued SQL predicate `P`, partitioning rows by `P`, `NOT (P)`,
//! and `(P) IS NULL` must reconstruct the exact unfiltered multiset of rows.

use std::fmt::Write as _;

use bq_lite_core::{BqValue, Engine, QueryResult};
use proptest::prelude::*;

#[derive(Debug, Clone)]
struct TlpRow {
    k: Option<i64>,
    f: Option<f64>,
    s: Option<String>,
    b: Option<bool>,
}

fn arb_tlp_row() -> impl Strategy<Value = TlpRow> {
    (
        prop_oneof![2 => Just(None), 5 => (-2i64..=3i64).prop_map(Some)],
        prop_oneof![
            2 => Just(None),
            1 => Just(Some(f64::NAN)),
            1 => Just(Some(-1.5)),
            1 => Just(Some(0.0)),
            1 => Just(Some(2.5)),
        ],
        prop_oneof![
            2 => Just(None),
            2 => Just(Some("a".to_owned())),
            2 => Just(Some("b".to_owned())),
        ],
        prop_oneof![
            1 => Just(None),
            2 => Just(Some(true)),
            2 => Just(Some(false)),
        ],
    )
        .prop_map(|(k, f, s, b)| TlpRow { k, f, s, b })
}

fn format_f64_sql(v: f64) -> String {
    if v.is_nan() {
        "CAST('NaN' AS FLOAT64)".to_owned()
    } else {
        format!("{v:?}")
    }
}

fn seed_table(engine: &mut Engine, name: &str, rows: &[TlpRow]) {
    assert!(
        engine.exec("CREATE SCHEMA IF NOT EXISTS tlp").is_ok(),
        "CREATE SCHEMA failed"
    );
    let ddl = format!("CREATE TABLE tlp.{name} (id INT64, k INT64, f FLOAT64, s STRING, b BOOL)");
    assert!(engine.exec(&ddl).is_ok(), "DDL failed: {ddl}");
    if rows.is_empty() {
        return;
    }
    let mut sql = format!("INSERT INTO tlp.{name} VALUES ");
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
        let _ = write!(sql, "({idx}, {k_s}, {f_s}, {s_s}, {b_s})");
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
                format!("F:{x:.9e}")
            }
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
        | BqValue::Range(_)
        | BqValue::Array(_)
        | BqValue::Struct(_) => format!("{v:?}"),
    }
}

fn canonical_rows(res: &QueryResult) -> Vec<Vec<String>> {
    res.rows
        .iter()
        .map(|row| row.iter().map(canonical_val).collect())
        .collect()
}

fn assert_tlp_partition(
    all: &QueryResult,
    t_part: &QueryResult,
    f_part: &QueryResult,
    n_part: &QueryResult,
    ctx: &str,
) {
    let mut expected = canonical_rows(all);
    let mut combined = canonical_rows(t_part);
    combined.extend(canonical_rows(f_part));
    combined.extend(canonical_rows(n_part));
    expected.sort();
    combined.sort();
    assert_eq!(combined, expected, "TLP partition mismatch for {ctx}");
}

fn arb_row_pred_atom() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        "k > 0",
        "k = 1",
        "k IN (0, 2, NULL)",
        "f < 1.0",
        "f = f",
        "s = 'a'",
        "b",
        "b IS TRUE",
    ])
}

fn arb_row_pred() -> impl Strategy<Value = String> {
    (arb_row_pred_atom(), arb_row_pred_atom(), 0u8..4u8).prop_map(|(a, b, mode)| match mode {
        0 => a.to_owned(),
        1 => format!("({a}) AND ({b})"),
        2 => format!("({a}) OR ({b})"),
        _ => format!("NOT ({a}) OR ({b})"),
    })
}

fn arb_having_pred() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        "SUM(k) > 0",
        "AVG(f) >= 0.0",
        "LOGICAL_AND(b)",
        "LOGICAL_OR(b) AND SUM(k) IS NOT NULL",
        "MIN(s) = 'a' OR MAX(k) < 1",
        "COUNT(f) > 1 AND AVG(f) = AVG(f)",
    ])
}

fn arb_qualify_pred() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        "LAG(k) OVER (PARTITION BY k ORDER BY id) > 0",
        "SUM(f) OVER (PARTITION BY k ORDER BY id) >= 0.0",
        "ROW_NUMBER() OVER (PARTITION BY k ORDER BY id) = 1 AND b",
        "FIRST_VALUE(s) OVER (PARTITION BY k ORDER BY id) = 'a' OR f < 0.0",
    ])
}

fn arb_join_pred() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![
        "l.k = r.k",
        "l.f < r.f",
        "l.b AND r.b",
        "l.s = r.s OR l.k > r.k",
        "l.k = r.k AND l.f = r.f",
    ])
}

fn tlp_proptest_config() -> ProptestConfig {
    let mut cfg = ProptestConfig::default();
    if std::env::var_os("PROPTEST_CASES").is_none() {
        cfg.cases = 64;
    }
    cfg
}

proptest! {
    #![proptest_config(tlp_proptest_config())]

    #[test]
    fn tlp_where_and_case(
        rows in prop::collection::vec(arb_tlp_row(), 0..=20),
        pred in arb_row_pred(),
    ) {
        let mut engine = Engine::new();
        seed_table(&mut engine, "t", &rows);

        let all = engine.query("SELECT id, k, f, s, b FROM tlp.t").unwrap();
        let t_part = engine
            .query(&format!("SELECT id, k, f, s, b FROM tlp.t WHERE ({pred})"))
            .unwrap();
        let f_part = engine
            .query(&format!("SELECT id, k, f, s, b FROM tlp.t WHERE NOT ({pred})"))
            .unwrap();
        let n_part = engine
            .query(&format!("SELECT id, k, f, s, b FROM tlp.t WHERE ({pred}) IS NULL"))
            .unwrap();
        assert_tlp_partition(&all, &t_part, &f_part, &n_part, &format!("WHERE {pred}"));

        // CASE must classify every row into bucket 1 (true), 2 (false), or 3 (null), never 4.
        let case_res = engine
            .query(&format!(
                "SELECT id, CASE WHEN ({pred}) THEN 1 WHEN NOT ({pred}) THEN 2 \
                 WHEN ({pred}) IS NULL THEN 3 ELSE 4 END AS bucket FROM tlp.t"
            ))
            .unwrap();
        let mut counts = [0usize; 3];
        for row in &case_res.rows {
            if row[1] == BqValue::Int64(1) {
                counts[0] += 1;
            } else if row[1] == BqValue::Int64(2) {
                counts[1] += 1;
            } else if row[1] == BqValue::Int64(3) {
                counts[2] += 1;
            } else {
                panic!("unexpected CASE bucket {:?} for predicate `{pred}`", row[1]);
            }
        }
        assert_eq!(counts[0], t_part.rows.len(), "CASE true bucket mismatch");
        assert_eq!(counts[1], f_part.rows.len(), "CASE false bucket mismatch");
        assert_eq!(counts[2], n_part.rows.len(), "CASE null bucket mismatch");
    }

    #[test]
    fn tlp_having(
        rows in prop::collection::vec(arb_tlp_row(), 0..=20),
        pred in arb_having_pred(),
    ) {
        let mut engine = Engine::new();
        seed_table(&mut engine, "t", &rows);

        let all = engine
            .query("SELECT k, COUNT(*) AS c FROM tlp.t GROUP BY k")
            .unwrap();
        let t_part = engine
            .query(&format!("SELECT k, COUNT(*) AS c FROM tlp.t GROUP BY k HAVING ({pred})"))
            .unwrap();
        let f_part = engine
            .query(&format!("SELECT k, COUNT(*) AS c FROM tlp.t GROUP BY k HAVING NOT ({pred})"))
            .unwrap();
        let n_part = engine
            .query(&format!("SELECT k, COUNT(*) AS c FROM tlp.t GROUP BY k HAVING ({pred}) IS NULL"))
            .unwrap();
        assert_tlp_partition(&all, &t_part, &f_part, &n_part, &format!("HAVING {pred}"));
    }

    #[test]
    fn tlp_qualify(
        rows in prop::collection::vec(arb_tlp_row(), 0..=20),
        pred in arb_qualify_pred(),
    ) {
        let mut engine = Engine::new();
        seed_table(&mut engine, "t", &rows);

        let all = engine.query("SELECT id, k FROM tlp.t").unwrap();
        let t_part = engine
            .query(&format!("SELECT id, k FROM tlp.t QUALIFY ({pred})"))
            .unwrap();
        let f_part = engine
            .query(&format!("SELECT id, k FROM tlp.t QUALIFY NOT ({pred})"))
            .unwrap();
        let n_part = engine
            .query(&format!("SELECT id, k FROM tlp.t QUALIFY ({pred}) IS NULL"))
            .unwrap();
        assert_tlp_partition(&all, &t_part, &f_part, &n_part, &format!("QUALIFY {pred}"));
    }

    #[test]
    fn tlp_join(
        left_rows in prop::collection::vec(arb_tlp_row(), 0..=7),
        right_rows in prop::collection::vec(arb_tlp_row(), 0..=7),
        pred in arb_join_pred(),
    ) {
        let mut engine = Engine::new();
        seed_table(&mut engine, "l", &left_rows);
        seed_table(&mut engine, "r", &right_rows);

        let all = engine
            .query("SELECT l.id AS lid, r.id AS rid FROM tlp.l CROSS JOIN tlp.r")
            .unwrap();
        let t_part = engine
            .query(&format!(
                "SELECT l.id AS lid, r.id AS rid FROM tlp.l INNER JOIN tlp.r ON ({pred})"
            ))
            .unwrap();
        let f_part = engine
            .query(&format!(
                "SELECT l.id AS lid, r.id AS rid FROM tlp.l INNER JOIN tlp.r ON NOT ({pred})"
            ))
            .unwrap();
        let n_part = engine
            .query(&format!(
                "SELECT l.id AS lid, r.id AS rid FROM tlp.l INNER JOIN tlp.r ON ({pred}) IS NULL"
            ))
            .unwrap();
        assert_tlp_partition(&all, &t_part, &f_part, &n_part, &format!("JOIN ON {pred}"));
    }

    #[test]
    fn tlp_exists(
        left_rows in prop::collection::vec(arb_tlp_row(), 0..=10),
        right_rows in prop::collection::vec(arb_tlp_row(), 0..=10),
        pred in arb_join_pred(),
    ) {
        let mut engine = Engine::new();
        seed_table(&mut engine, "l", &left_rows);
        seed_table(&mut engine, "r", &right_rows);

        // EXISTS is strictly 2-valued: EXISTS(sub) ∪ NOT EXISTS(sub) == all outer rows.
        let all = engine.query("SELECT l.id FROM tlp.l").unwrap();
        let exists_rows = engine
            .query(&format!(
                "SELECT l.id FROM tlp.l WHERE EXISTS (SELECT 1 FROM tlp.r WHERE ({pred}))"
            ))
            .unwrap();
        let not_exists_rows = engine
            .query(&format!(
                "SELECT l.id FROM tlp.l WHERE NOT EXISTS (SELECT 1 FROM tlp.r WHERE ({pred}))"
            ))
            .unwrap();
        let empty_null = QueryResult::new(all.columns.clone(), Vec::new());
        assert_tlp_partition(
            &all,
            &exists_rows,
            &not_exists_rows,
            &empty_null,
            &format!("EXISTS/NOT EXISTS {pred}"),
        );

        // Correlated scalar subquery TLP: for every outer row, the 3 partitions of r sum to |r|.
        let check = engine
            .query(&format!(
                "SELECT l.id, \
                   (SELECT COUNT(*) FROM tlp.r WHERE ({pred})) \
                   + (SELECT COUNT(*) FROM tlp.r WHERE NOT ({pred})) \
                   + (SELECT COUNT(*) FROM tlp.r WHERE ({pred}) IS NULL) AS total \
                 FROM tlp.l"
            ))
            .unwrap();
        let expected_r = i64::try_from(right_rows.len()).unwrap();
        for row in &check.rows {
            assert_eq!(row[1], BqValue::Int64(expected_r), "correlated TLP count mismatch");
        }
    }

    #[test]
    fn tlp_in_subquery(
        left_rows in prop::collection::vec(arb_tlp_row(), 0..=12),
        right_rows in prop::collection::vec(arb_tlp_row(), 0..=12),
    ) {
        let mut engine = Engine::new();
        seed_table(&mut engine, "l", &left_rows);
        seed_table(&mut engine, "r", &right_rows);

        let all = engine.query("SELECT id FROM tlp.l").unwrap();

        for (label, col, sub_sql) in [
            ("uncorrelated INT64", "k", "SELECT k FROM tlp.r"),
            ("uncorrelated FLOAT64", "f", "SELECT f FROM tlp.r"),
            ("uncorrelated STRING", "s", "SELECT s FROM tlp.r"),
            ("correlated INT64", "k", "SELECT r.k FROM tlp.r WHERE r.s = l.s"),
        ] {
            let in_part = engine
                .query(&format!("SELECT l.id FROM tlp.l WHERE l.{col} IN ({sub_sql})"))
                .unwrap();
            let not_in_part = engine
                .query(&format!("SELECT l.id FROM tlp.l WHERE l.{col} NOT IN ({sub_sql})"))
                .unwrap();
            let neg_in_part = engine
                .query(&format!("SELECT l.id FROM tlp.l WHERE NOT (l.{col} IN ({sub_sql}))"))
                .unwrap();
            let null_part = engine
                .query(&format!("SELECT l.id FROM tlp.l WHERE (l.{col} IN ({sub_sql})) IS NULL"))
                .unwrap();

            // `x NOT IN (sub)` must be identical to `NOT (x IN (sub))` even with NULLs/NaN.
            let mut not_in_rows = canonical_rows(&not_in_part);
            let mut neg_in_rows = canonical_rows(&neg_in_part);
            not_in_rows.sort();
            neg_in_rows.sort();
            assert_eq!(not_in_rows, neg_in_rows, "NOT IN vs NOT (IN) mismatch for {label}");

            assert_tlp_partition(
                &all,
                &in_part,
                &not_in_part,
                &null_part,
                &format!("IN subquery {label}"),
            );
        }
    }
}
