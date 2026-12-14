use bq_lite_core::types::BqValue;
use bq_lite_core::Engine;

fn exec(engine: &mut Engine, sql: &str) {
    let res = engine.exec(sql);
    assert!(res.is_ok(), "SQL failed ({sql}): {:?}", res.err());
}

fn assert_single_i64(engine: &Engine, sql: &str, expected: i64) {
    let res = engine.query(sql);
    assert!(res.is_ok(), "query failed ({sql}): {:?}", res.err());
    if let Ok(r) = res {
        assert_eq!(r.rows.len(), 1);
        assert_eq!(
            r.rows.first().and_then(|row| row.first()),
            Some(&BqValue::Int64(expected)),
            "unexpected result for: {sql}"
        );
    }
}

#[test]
fn issue_131_join_merge_update_use_hash_plan_when_alias_matches_column_name() {
    let mut engine = Engine::new();
    exec(&mut engine, "CREATE SCHEMA IF NOT EXISTS d");
    exec(
        &mut engine,
        "CREATE OR REPLACE TABLE d.t AS \
         SELECT x AS id, CAST(x AS STRING) AS s, MOD(x * 7919, 3000) AS r \
         FROM UNNEST(GENERATE_ARRAY(1, 3000)) x",
    );

    // Alias `s` collides with column `s` on `b` (and on `s` itself).
    let expected_join = engine.query("SELECT COUNT(*) FROM d.t a JOIN d.t b ON a.id = b.r");
    assert!(expected_join.is_ok());
    let expected_cnt = expected_join
        .ok()
        .and_then(|r| r.rows.first().and_then(|row| row.first()).cloned());

    let colliding_join = engine.query("SELECT COUNT(*) FROM d.t s JOIN d.t b ON s.id = b.r");
    assert!(colliding_join.is_ok());
    let colliding_cnt = colliding_join
        .ok()
        .and_then(|r| r.rows.first().and_then(|row| row.first()).cloned());
    assert_eq!(colliding_cnt, expected_cnt);

    // MERGE where target has column `s` and source uses alias `S` (case-insensitive collision).
    exec(
        &mut engine,
        "CREATE OR REPLACE TABLE d.m AS \
         SELECT x AS id, x AS v, 'a' AS s FROM UNNEST(GENERATE_ARRAY(1, 3000)) x",
    );
    exec(
        &mut engine,
        "CREATE OR REPLACE TABLE d.src AS \
         SELECT x AS id, x + 1 AS v FROM UNNEST(GENERATE_ARRAY(1, 3000)) x",
    );
    exec(
        &mut engine,
        "MERGE d.m T USING d.src S ON T.id = S.id \
         WHEN MATCHED THEN UPDATE SET v = S.v \
         WHEN NOT MATCHED THEN INSERT (id, v, s) VALUES (S.id, S.v, 'b')",
    );
    assert_single_i64(
        &engine,
        "SELECT SUM(v) FROM d.m",
        3000_i64 * 3001 / 2 + 3000,
    );

    // UPDATE ... FROM where target has column `s` and source uses alias `S`.
    exec(
        &mut engine,
        "UPDATE d.m T SET v = S.v + 10 FROM d.src S WHERE T.id = S.id",
    );
    assert_single_i64(
        &engine,
        "SELECT SUM(v) FROM d.m",
        3000_i64 * 3001 / 2 + 3000 * 11,
    );
}
