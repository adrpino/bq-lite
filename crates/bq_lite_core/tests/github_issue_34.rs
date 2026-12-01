use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use bq_lite_core::{BqValue, Engine};

fn setup_issue_34_docs(eng: &mut Engine, n_docs: usize) {
    assert!(eng.exec("CREATE SCHEMA IF NOT EXISTS t").is_ok());
    let sql = format!(
        "CREATE OR REPLACE TABLE t.docs AS
         SELECT
           CAST(id AS STRING) AS message_id,
           TO_JSON(STRUCT('production' AS environment)) AS attributes,
           TO_JSON(STRUCT(
             CAST(id AS STRING) AS doc_id,
             CONCAT('u', CAST(id AS STRING)) AS upload_id,
             'p1' AS owner_id,
             '2026-01-01T00:00:00Z' AS created_at,
             CONCAT('pt', CAST(DIV(id, 2) AS STRING)) AS person_id,
             '50' AS age,
             'female' AS sex,
             'x' AS f1,
             'y' AS f2,
             'z' AS f3,
             'w' AS f4,
             ARRAY(
               SELECT AS STRUCT
                 k AS idx,
                 CONCAT('item_', CAST(k AS STRING)) AS item_id,
                 CAST(k * 1.5 AS STRING) AS value,
                 'mg/dL' AS unit,
                 REPEAT('lorem ipsum ', 120) AS note
               FROM UNNEST(GENERATE_ARRAY(1, 31)) AS k
             ) AS items
           )) AS data
         FROM UNNEST(GENERATE_ARRAY(1, {n_docs})) AS id"
    );
    assert!(eng.exec(&sql).is_ok());
}

#[test]
fn issue_34_json_arc_shares_parent_dom_across_unnest_rows() {
    let mut eng = Engine::new();
    setup_issue_34_docs(&mut eng, 2);

    let qr = eng
        .query(
            "SELECT message_id, data, JSON_VALUE(item, '$.item_id') AS item_id
             FROM t.docs LEFT JOIN UNNEST(JSON_QUERY_ARRAY(data, '$.items')) AS item
             WHERE item IS NOT NULL",
        )
        .unwrap();
    assert_eq!(qr.rows.len(), 62);

    let BqValue::Json(ref doc1_arc) = qr.rows[0][1] else {
        panic!("expected JSON value for data");
    };
    for row in &qr.rows[..31] {
        let BqValue::Json(ref row_arc) = row[1] else {
            panic!("expected JSON value");
        };
        assert!(
            Arc::ptr_eq(doc1_arc, row_arc),
            "parent JSON document was deep-cloned instead of Arc-shared across UNNEST rows"
        );
    }

    let mutated = eng
        .query("SELECT JSON_VALUE(JSON_SET(data, '$.owner_id', 'p99'), '$.owner_id') FROM t.docs")
        .unwrap();
    assert_eq!(mutated.rows[0][0], BqValue::String("p99".to_owned()));
    let original = eng
        .query("SELECT JSON_VALUE(data, '$.owner_id') FROM t.docs")
        .unwrap();
    assert_eq!(original.rows[0][0], BqValue::String("p1".to_owned()));
}

#[test]
fn issue_34_unnest_doc_level_json_value_parity_and_perf_guard() {
    let mut eng = Engine::new();
    setup_issue_34_docs(&mut eng, 200);

    let q_a = "SELECT
          JSON_VALUE(data, '$.doc_id') AS doc_id, JSON_VALUE(data, '$.upload_id') AS upload_id,
          JSON_VALUE(data, '$.owner_id') AS owner_id,
          SAFE_CAST(JSON_VALUE(data, '$.created_at') AS TIMESTAMP) AS created_at,
          JSON_VALUE(data, '$.person_id') AS person_id, JSON_VALUE(data, '$.age') AS age,
          JSON_VALUE(data, '$.sex') AS sex, JSON_VALUE(data, '$.f1') AS f1,
          JSON_VALUE(data, '$.f2') AS f2, JSON_VALUE(data, '$.f3') AS f3,
          JSON_VALUE(data, '$.f4') AS f4, JSON_VALUE(attributes, '$.environment') AS environment,
          JSON_VALUE(item, '$.item_id') AS item_id, JSON_VALUE(item, '$.value') AS value,
          JSON_VALUE(item, '$.note') AS note
        FROM t.docs LEFT JOIN UNNEST(JSON_QUERY_ARRAY(data, '$.items')) AS item
        WHERE item IS NOT NULL";

    let q_c = "WITH per_doc AS (
          SELECT
            JSON_VALUE(data, '$.doc_id') AS doc_id, JSON_VALUE(data, '$.upload_id') AS upload_id,
            JSON_VALUE(data, '$.owner_id') AS owner_id,
            SAFE_CAST(JSON_VALUE(data, '$.created_at') AS TIMESTAMP) AS created_at,
            JSON_VALUE(data, '$.person_id') AS person_id, JSON_VALUE(data, '$.age') AS age,
            JSON_VALUE(data, '$.sex') AS sex, JSON_VALUE(data, '$.f1') AS f1,
            JSON_VALUE(data, '$.f2') AS f2, JSON_VALUE(data, '$.f3') AS f3,
            JSON_VALUE(data, '$.f4') AS f4, JSON_VALUE(attributes, '$.environment') AS environment,
            JSON_QUERY_ARRAY(data, '$.items') AS items
          FROM t.docs
        )
        SELECT per_doc.* EXCEPT (items),
               JSON_VALUE(item, '$.item_id') AS item_id,
               JSON_VALUE(item, '$.value') AS value,
               JSON_VALUE(item, '$.note') AS note
        FROM per_doc LEFT JOIN UNNEST(items) AS item
        WHERE item IS NOT NULL";

    let t_a = Instant::now();
    let res_a = eng.query(q_a).unwrap();
    let elapsed_a = t_a.elapsed();

    let t_c = Instant::now();
    let res_c = eng.query(q_c).unwrap();
    let elapsed_c = t_c.elapsed();

    assert_eq!(res_a.rows.len(), 200 * 31);
    assert_eq!(res_a.columns, res_c.columns);
    assert_eq!(res_a.rows, res_c.rows);
    assert!(elapsed_a.as_secs() < 5, "Query A regressed: {elapsed_a:?}");
    assert!(elapsed_c.as_secs() < 5, "Query C regressed: {elapsed_c:?}");
}

#[test]
fn issue_34_qualify_dedup_cte_union_all_unnest_perf_guard() {
    let mut eng = Engine::new();
    setup_issue_34_docs(&mut eng, 200);

    let t_u = Instant::now();
    let res_u = eng
        .query(
            "WITH dedup AS (
               SELECT * FROM t.docs
               QUALIFY ROW_NUMBER() OVER (PARTITION BY message_id ORDER BY message_id) = 1
             )
             SELECT JSON_VALUE(data, '$.doc_id') AS doc_id, JSON_VALUE(item, '$.item_id') AS item_id
             FROM dedup LEFT JOIN UNNEST(JSON_QUERY_ARRAY(data, '$.items')) AS item
             WHERE item IS NOT NULL
             UNION ALL
             SELECT JSON_VALUE(data, '$.doc_id') AS doc_id, JSON_VALUE(item, '$.item_id') AS item_id
             FROM dedup LEFT JOIN UNNEST(JSON_QUERY_ARRAY(data, '$.items')) AS item
             WHERE item IS NOT NULL",
        )
        .unwrap();
    assert_eq!(res_u.rows.len(), 200 * 31 * 2);
    assert!(
        t_u.elapsed().as_secs() < 5,
        "QUALIFY + 2x UNNEST + UNION ALL regressed: {:?}",
        t_u.elapsed()
    );
}

fn setup_edge_events(eng: &mut Engine) {
    assert!(eng.exec("CREATE SCHEMA IF NOT EXISTS s").is_ok());
    assert!(eng
        .exec(
            "CREATE TABLE s.events AS
             SELECT 1 AS id, 10 AS x, JSON '{\"k\": \"v1\", \"arr\": [1, 2]}' AS payload,
                    '{\"k\": \"v1\", \"n\": \"42\"}' AS raw_json
             UNION ALL
             SELECT 2 AS id, 0 AS x, JSON '{\"k\": \"v2\", \"arr\": []}' AS payload,
                    '{\"k\": \"v2\", \"n\": \"not_int\"}' AS raw_json
             UNION ALL
             SELECT 3 AS id, 30 AS x, JSON '{\"k\": \"v3\"}' AS payload,
                    CAST(NULL AS STRING) AS raw_json",
        )
        .is_ok());
}

#[test]
fn issue_34_streaming_unnest_left_null_and_lazy_error_semantics() {
    let mut eng = Engine::new();
    setup_edge_events(&mut eng);

    let left_keep = eng
        .query(
            "SELECT id, JSON_VALUE(payload, '$.k') AS k, JSON_VALUE(el) AS el
             FROM s.events LEFT JOIN UNNEST(JSON_QUERY_ARRAY(payload, '$.arr')) AS el",
        )
        .unwrap();
    assert_eq!(left_keep.rows.len(), 4);
    assert_eq!(left_keep.rows[0][2], BqValue::String("1".to_owned()));
    assert_eq!(left_keep.rows[1][2], BqValue::String("2".to_owned()));
    assert_eq!(left_keep.rows[2][0], BqValue::Int64(2));
    assert_eq!(left_keep.rows[2][2], BqValue::Null);
    assert_eq!(left_keep.rows[3][0], BqValue::Int64(3));
    assert_eq!(left_keep.rows[3][2], BqValue::Null);

    // Lazy doc-level caching MUST NOT evaluate failing expressions for rows filtered out by WHERE.
    let no_err = eng
        .query(
            "SELECT id, DIV(100, x) AS ratio, JSON_VALUE(el) AS el
             FROM s.events LEFT JOIN UNNEST(JSON_QUERY_ARRAY(payload, '$.arr')) AS el
             WHERE el IS NOT NULL",
        )
        .unwrap();
    assert_eq!(no_err.rows.len(), 2);
    assert_eq!(no_err.rows[0][1], BqValue::Int64(10));
    assert_eq!(no_err.rows[1][1], BqValue::Int64(10));

    let err = eng.query(
        "SELECT id, DIV(100, x) AS ratio, JSON_VALUE(el) AS el
         FROM s.events LEFT JOIN UNNEST(JSON_QUERY_ARRAY(payload, '$.arr')) AS el",
    );
    assert!(err.is_err());
}

#[test]
fn issue_34_streaming_unnest_impure_shadowing_and_string_json_borrowed() {
    let mut eng = Engine::new();
    setup_edge_events(&mut eng);

    let uuids = eng
        .query(
            "SELECT GENERATE_UUID() AS u, el
             FROM (SELECT 1 AS id), UNNEST(GENERATE_ARRAY(1, 10)) AS el",
        )
        .unwrap();
    assert_eq!(uuids.rows.len(), 10);
    let distinct: HashSet<String> = uuids.rows.iter().map(|r| r[0].to_string()).collect();
    assert_eq!(
        distinct.len(),
        10,
        "GENERATE_UUID() was improperly cached across UNNEST rows"
    );

    let shadowed = eng
        .query(
            "SELECT e.x AS left_x, x AS right_x
             FROM (SELECT 99 AS x) AS e
             LEFT JOIN UNNEST([1, 2]) AS x",
        )
        .unwrap();
    assert_eq!(
        shadowed.rows,
        vec![
            vec![BqValue::Int64(99), BqValue::Int64(1)],
            vec![BqValue::Int64(99), BqValue::Int64(2)],
        ]
    );

    let str_qr = eng
        .query(
            "SELECT DISTINCT JSON_VALUE(raw_json, '$.k') AS k,
                             SAFE.JSON_VALUE(raw_json, '$.bad[') AS bad_path,
                             off
             FROM s.events
             LEFT JOIN UNNEST(JSON_QUERY_ARRAY(payload, '$.arr')) AS el WITH OFFSET AS off
             WHERE el IS NOT NULL
             LIMIT 1",
        )
        .unwrap();
    assert_eq!(str_qr.rows.len(), 1);
    assert_eq!(str_qr.rows[0][0], BqValue::String("v1".to_owned()));
    assert_eq!(str_qr.rows[0][1], BqValue::Null);
    assert_eq!(str_qr.rows[0][2], BqValue::Int64(0));
}
