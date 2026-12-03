use std::time::{Duration, Instant};

use bq_lite_core::{BqError, BqResult, BqValue, Engine};

fn scalar_i64(eng: &mut Engine, sql: &str) -> BqResult<i64> {
    let res = eng.exec(sql)?;
    match res.rows.first().and_then(|r| r.first()) {
        Some(BqValue::Int64(n)) => Ok(*n),
        other => Err(BqError::internal(format!(
            "expected Int64 for `{sql}`, got {other:?}"
        ))),
    }
}

const DIM_SUBQUERY: &str = "(
    SELECT a, s, t FROM UNNEST(['', '0-18', '18-30', '30-45', '45-60', '60+', '60-75', '75+']) AS a
    CROSS JOIN UNNEST(['', 'female', 'male']) AS s
    CROSS JOIN UNNEST(['', 'recent']) AS t
) d";

const FILTER_WHERE: &str = "
  WHERE (d.a = '' OR (d.a = '0-18' AND e.age <= 18) OR (d.a = '18-30' AND e.age > 18 AND e.age <= 30)
         OR (d.a = '30-45' AND e.age > 30 AND e.age <= 45) OR (d.a = '45-60' AND e.age > 45 AND e.age <= 60)
         OR (d.a = '60+' AND e.age > 60) OR (d.a = '60-75' AND e.age > 60 AND e.age <= 75) OR (d.a = '75+' AND e.age > 75))
    AND (d.s = '' OR LOWER(e.sex) = d.s)
    AND (d.t = '' OR e.created_at >= TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL 30 DAY))
";

#[test]
fn issue_46_cross_join_where_streaming_parity_and_ctas() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").unwrap();
    eng.exec(
        "CREATE TABLE ds.events AS
         SELECT CONCAT('group-', CAST(MOD(n, 5) AS STRING)) AS group_id,
                CONCAT('person-', CAST(MOD(n, 300) AS STRING)) AS person_id,
                IF(MOD(n, 2) = 0, 'Female', 'Male') AS sex,
                MOD(n, 90) AS age,
                TIMESTAMP_SUB(CURRENT_TIMESTAMP(), INTERVAL n MINUTE) AS created_at
         FROM UNNEST(GENERATE_ARRAY(1, 3000)) AS n",
    )
    .unwrap();

    let t0 = Instant::now();
    let count_derived_star = scalar_i64(
        &mut eng,
        &format!(
            "SELECT COUNT(*) FROM (SELECT e.*, d.a, d.s, d.t FROM ds.events e CROSS JOIN {DIM_SUBQUERY} {FILTER_WHERE})"
        ),
    )
    .unwrap();
    let count_derived_2col = scalar_i64(
        &mut eng,
        &format!(
            "SELECT COUNT(*) FROM (SELECT e.group_id, d.a FROM ds.events e CROSS JOIN {DIM_SUBQUERY} {FILTER_WHERE})"
        ),
    )
    .unwrap();
    let count_direct = scalar_i64(
        &mut eng,
        &format!("SELECT COUNT(*) FROM ds.events e CROSS JOIN {DIM_SUBQUERY} {FILTER_WHERE}"),
    )
    .unwrap();
    let count_cte = scalar_i64(
        &mut eng,
        &format!(
            "WITH expanded AS (SELECT e.*, d.a, d.s, d.t FROM ds.events e CROSS JOIN {DIM_SUBQUERY} {FILTER_WHERE})
             SELECT COUNT(*) FROM expanded"
        ),
    )
    .unwrap();
    eng.exec(&format!(
        "CREATE TABLE ds.out AS SELECT e.*, d.a, d.s, d.t FROM ds.events e CROSS JOIN {DIM_SUBQUERY} {FILTER_WHERE}"
    ))
    .unwrap();
    let count_ctas = scalar_i64(&mut eng, "SELECT COUNT(*) FROM ds.out").unwrap();

    // Direct GROUP BY sum must match total row count.
    let grouped = eng
        .exec(&format!(
            "SELECT d.a, COUNT(*) AS c FROM ds.events e CROSS JOIN {DIM_SUBQUERY} {FILTER_WHERE} GROUP BY d.a"
        ))
        .unwrap();
    let grouped_sum: i64 = grouped
        .rows
        .iter()
        .filter_map(|r| match r.get(1) {
            Some(BqValue::Int64(n)) => Some(*n),
            _ => None,
        })
        .sum();

    assert!(count_derived_star > 3_000);
    assert_eq!(count_derived_2col, count_derived_star);
    assert_eq!(count_direct, count_derived_star);
    assert_eq!(count_cte, count_derived_star);
    assert_eq!(count_ctas, count_derived_star);
    assert_eq!(grouped_sum, count_derived_star);
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "streaming CROSS JOIN + WHERE parity suite took too long: {:?}",
        t0.elapsed()
    );
}

#[test]
fn issue_46_cross_join_edge_cases_empty_nulls_wildcards_distinct_limit_comma() {
    let mut eng = Engine::new();
    eng.exec("CREATE SCHEMA ds").unwrap();
    eng.exec("CREATE TABLE ds.a (id INT64, grp STRING, drop_me STRING)")
        .unwrap();
    eng.exec("INSERT INTO ds.a VALUES (1, 'g1', 'x'), (2, 'g1', 'y'), (3, NULL, 'z')")
        .unwrap();
    eng.exec("CREATE TABLE ds.b (tag STRING, min_id INT64)")
        .unwrap();
    eng.exec("INSERT INTO ds.b VALUES ('low', 1), ('high', 3), ('null_min', NULL)")
        .unwrap();

    // Empty RHS: 0 rows and WHERE short-circuits cleanly (no div-by-zero error).
    assert_eq!(
        scalar_i64(
            &mut eng,
            "SELECT COUNT(*) FROM ds.a a CROSS JOIN (SELECT 1 AS k LIMIT 0) b WHERE 1 / 0 = 1",
        )
        .unwrap(),
        0
    );

    // Comma cross join + NULL filtering + LIMIT/OFFSET + ORDER BY.
    let ordered = eng
        .exec(
            "SELECT a.id, b.tag FROM ds.a a, ds.b b
             WHERE a.id >= b.min_id
             ORDER BY a.id, b.tag
             LIMIT 2 OFFSET 1",
        )
        .unwrap();
    assert_eq!(ordered.rows.len(), 2);
    assert_eq!(
        ordered.rows[0],
        vec![BqValue::Int64(2), BqValue::String("low".to_owned())]
    );
    assert_eq!(
        ordered.rows[1],
        vec![BqValue::Int64(3), BqValue::String("high".to_owned())]
    );

    // SELECT a.* EXCEPT(...) REPLACE(...) over streaming CROSS JOIN.
    let wild = eng
        .exec(
            "SELECT a.* EXCEPT(drop_me) REPLACE(a.id * 10 AS id), b.tag
             FROM ds.a a CROSS JOIN ds.b b
             WHERE a.id = 1 AND b.tag = 'low'",
        )
        .unwrap();
    assert_eq!(wild.columns.len(), 3);
    assert_eq!(
        wild.rows,
        vec![vec![
            BqValue::Int64(10),
            BqValue::String("g1".to_owned()),
            BqValue::String("low".to_owned()),
        ]]
    );

    // SELECT DISTINCT over streaming CROSS JOIN.
    let distinct = eng
        .exec(
            "SELECT DISTINCT a.grp, b.tag FROM ds.a a CROSS JOIN ds.b b
             WHERE a.id >= b.min_id",
        )
        .unwrap();
    assert_eq!(distinct.rows.len(), 3);

    // Correlated table-array path (`FROM ds.arr t, t.items AS item`) must NOT be hijacked by
    // uncorrelated CrossTail and must produce exact results.
    eng.exec("CREATE TABLE ds.arr AS SELECT 1 AS id, [10, 20] AS items UNION ALL SELECT 2, [30]")
        .unwrap();
    assert_eq!(
        scalar_i64(
            &mut eng,
            "SELECT COUNT(*) FROM ds.arr t, t.items AS item WHERE item >= 20",
        )
        .unwrap(),
        2
    );
}
