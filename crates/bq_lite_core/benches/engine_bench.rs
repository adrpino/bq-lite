//! Benchmarks that CI runs on `main` and on the pull request, to compare the times.
//!
//! All data is generated. Each benchmark should take between 1 and 30 ms: shorter ones are
//! too noisy to compare.

#![expect(clippy::panic, reason = "A benchmark that cannot run must fail")]

use bq_lite_core::Engine;
use divan::{black_box, Bencher};

/// Set for the older build, which may not support the queries of new benchmarks yet.
const SKIP_UNSUPPORTED: &str = "BENCH_SKIP_UNSUPPORTED";

const SEED: &str = "
CREATE SCHEMA bench;
CREATE TABLE bench.facts AS
SELECT id,
       MOD(id, 500) AS grp,
       MOD(id * 7919, 10007) AS val,
       IF(MOD(id, 10) = 0, CAST(id AS STRING), NULL) AS sparse,
       CONCAT('item-', CAST(MOD(id * 31, 9973) AS STRING), IF(MOD(id, 2) = 0, '-Even', '-odd')) AS name,
       CAST(MOD(id, 1000) AS NUMERIC) / 8 AS price,
       DATE_ADD(DATE '2020-01-01', INTERVAL MOD(id, 900) DAY) AS day,
       TIMESTAMP_SECONDS(1600000000 + id * 61) AS ts
FROM UNNEST(GENERATE_ARRAY(1, 10000)) AS id;
CREATE TABLE bench.dims AS
SELECT grp, CONCAT('group-', CAST(grp AS STRING)) AS label
FROM UNNEST(GENERATE_ARRAY(0, 499)) AS grp;
CREATE TABLE bench.changes AS
SELECT id * 3 AS id, id AS val FROM UNNEST(GENERATE_ARRAY(1, 1000)) AS id;
CREATE TABLE bench.lists AS
SELECT id, GENERATE_ARRAY(1, 2000) AS items FROM UNNEST(GENERATE_ARRAY(1, 40)) AS id;
CREATE TABLE bench.texts AS
SELECT id,
       FORMAT_DATE('%d/%m/%Y', DATE_ADD(DATE '2020-01-01', INTERVAL MOD(id, 900) DAY)) AS day_text,
       CONCAT('{\"id\": ', CAST(id AS STRING), ', \"tags\": [\"a\", \"b\"]}') AS doc
FROM UNNEST(GENERATE_ARRAY(1, 5000)) AS id;
";

fn main() {
    divan::main();
}

fn seeded() -> Engine {
    let mut engine = Engine::new();
    if let Err(error) = engine.exec_script(SEED) {
        panic!("cannot create the benchmark tables: {}", error.message);
    }
    engine
}

fn run_query(engine: &Engine, sql: &str) -> usize {
    match engine.query(sql) {
        Ok(result) => black_box(result).rows.len(),
        Err(error) => panic!("{}: {sql}", error.message),
    }
}

/// Runs `sql` `times` times per sample.
fn bench_query(bencher: Bencher<'_, '_>, times: usize, sql: &str) {
    let engine = seeded();
    if std::env::var_os(SKIP_UNSUPPORTED).is_some() && engine.query(sql).is_err() {
        return;
    }
    bencher.bench_local(|| {
        for _ in 0..times {
            black_box(run_query(&engine, black_box(sql)));
        }
    });
}

/// Runs `sql` on a new copy of the tables for each sample.
fn bench_write(bencher: Bencher<'_, '_>, sql: &str) {
    let engine = seeded();
    if std::env::var_os(SKIP_UNSUPPORTED).is_some()
        && engine.fork_isolated().exec_script(sql).is_err()
    {
        return;
    }
    bencher
        .with_inputs(|| engine.fork_isolated())
        .bench_local_values(|mut copy| {
            if let Err(error) = copy.exec_script(black_box(sql)) {
                panic!("{}: {sql}", error.message);
            }
            copy
        });
}

macro_rules! query_benches {
    ($($name:ident: $times:literal x $sql:literal;)*) => {
        $(
            #[divan::bench]
            fn $name(bencher: Bencher<'_, '_>) {
                bench_query(bencher, $times, $sql);
            }
        )*
    };
}

macro_rules! write_benches {
    ($($name:ident: $sql:literal;)*) => {
        $(
            #[divan::bench]
            fn $name(bencher: Bencher<'_, '_>) {
                bench_write(bencher, $sql);
            }
        )*
    };
}

query_benches! {
    // Whole queries
    tiny_selects: 500 x "SELECT 1 AS n, 'a' AS s";
    tiny_selects_with_expressions: 100 x
        "SELECT a + 1, IF(a > 1, 'x', 'y'), a IN (1, 2, 3), CAST(a AS STRING)
         FROM (SELECT 2 AS a) WHERE a BETWEEN 1 AND 5 ORDER BY a";
    join_filtered_to_one_row: 1 x "SELECT name FROM bench.dims d JOIN bench.facts f ON f.id = d.grp WHERE d.grp = 7";
    scan_all_columns: 1 x "SELECT * FROM bench.facts";
    filter_and_arithmetic: 1 x "SELECT id, val * 2 + grp FROM bench.facts WHERE val > 5000 AND grp < 400";
    order_by_limit: 1 x "SELECT id, name FROM bench.facts ORDER BY val DESC, id LIMIT 100";
    distinct_values: 1 x "SELECT DISTINCT grp, MOD(val, 7) FROM bench.facts";
    union_all_then_group: 1 x
        "SELECT grp, COUNT(*) FROM (SELECT grp FROM bench.facts UNION ALL SELECT grp FROM bench.dims) GROUP BY grp";

    // Joins and subqueries
    join_and_group: 1 x
        "SELECT d.label, SUM(f.val) FROM bench.facts f JOIN bench.dims d ON f.grp = d.grp GROUP BY d.label";
    left_join_range_condition: 1 x
        "SELECT COUNT(*) FROM bench.facts f LEFT JOIN bench.dims d ON f.grp = d.grp AND f.val > d.grp * 10";
    correlated_scalar_subquery: 1 x
        "SELECT d.grp, (SELECT MAX(f.val) FROM bench.facts f WHERE f.grp = d.grp) FROM bench.dims d";
    correlated_exists: 1 x
        "SELECT COUNT(*) FROM bench.dims d WHERE EXISTS (SELECT 1 FROM bench.facts f WHERE f.grp = d.grp AND f.val > 9000)";
    in_subquery: 1 x "SELECT COUNT(*) FROM bench.facts WHERE grp IN (SELECT grp FROM bench.dims WHERE grp < 100)";
    correlated_unnest_subquery: 1 x
        "SELECT (SELECT SUM(x) FROM UNNEST([d.grp, 1, 2]) AS x) FROM bench.dims d";

    // Aggregation and windows
    group_by_many_aggregates: 1 x
        "SELECT grp, COUNT(*), SUM(val), AVG(val), MIN(name), MAX(day) FROM bench.facts GROUP BY grp HAVING COUNT(*) > 1";
    group_by_rollup: 1 x "SELECT grp, MOD(val, 3) AS m, SUM(val) FROM bench.facts GROUP BY ROLLUP (grp, m)";
    count_distinct_strings: 1 x "SELECT COUNT(DISTINCT name) FROM bench.facts";
    approx_top_count: 1 x "SELECT APPROX_TOP_COUNT(name, 10) FROM bench.facts";
    window_running_sum: 1 x "SELECT SUM(val) OVER (PARTITION BY grp ORDER BY id) FROM bench.facts";
    window_qualify_row_number: 1 x
        "SELECT id FROM bench.facts QUALIFY ROW_NUMBER() OVER (PARTITION BY grp ORDER BY val DESC, id) = 1";

    // Expressions that run for every row
    in_list_integers: 1 x "SELECT COUNT(*) FROM bench.facts WHERE val IN (1, 5, 9, 100, 2000, 3000, 9999)";
    in_list_strings: 1 x "SELECT COUNT(*) FROM bench.facts WHERE name IN ('item-1-odd', 'item-2-Even', 'item-3-odd')";
    like_patterns: 1 x "SELECT COUNT(*) FROM bench.facts WHERE name LIKE 'item-9%' OR name LIKE '%-Even'";
    case_expressions: 1 x
        "SELECT SUM(CASE WHEN val < 100 THEN 1 WHEN val < 5000 THEN 2 ELSE 3 END) FROM bench.facts";
    string_functions: 1 x
        "SELECT UPPER(name), SUBSTR(name, 3, 5), REPLACE(name, '-', '_'), LENGTH(name) FROM bench.facts";
    compare_strings: 1 x "SELECT COUNTIF(name < 'item-5'), COUNTIF(name = 'item-31-odd') FROM bench.facts";
    collated_strings: 1 x
        "SELECT COUNTIF(COLLATE(name, 'und:ci') = 'ITEM-31-ODD'), COUNTIF(COLLATE(name, 'und:ci') LIKE 'ITEM-9%') FROM bench.facts";
    collated_group_by: 1 x "SELECT COUNT(*) FROM (SELECT 1 FROM bench.facts GROUP BY COLLATE(name, 'und:ci'))";
    cast_mostly_null_column: 1 x
        "SELECT CAST(sparse AS INT64), CAST(sparse AS FLOAT64), SAFE_CAST(sparse AS NUMERIC) FROM bench.facts";
    cast_numbers_and_text: 1 x "SELECT CAST(val AS STRING), CAST(CAST(id AS STRING) AS INT64) FROM bench.facts";
    array_literals_with_null: 1 x "SELECT ARRAY_LENGTH([sparse, name, NULL]) FROM bench.facts";
    struct_comparisons: 3 x "SELECT COUNTIF(STRUCT(grp, val) = STRUCT(7, 9)) FROM bench.facts";
    numeric_with_decimal_literals: 1 x "SELECT price * 1.075 + 0.25, price > 10.5 FROM bench.facts";
    big_array_arguments: 1 x
        "SELECT ARRAY_LENGTH(items), items[OFFSET(5)], ARRAY_LENGTH(ARRAY_REVERSE(items)) FROM bench.lists";
    unnest_big_arrays: 1 x "SELECT SUM(x) FROM bench.lists, UNNEST(items) AS x";

    // The cost of each expression: many small ones per row
    expr_comparisons: 1 x
        "SELECT COUNTIF(val > 1 AND val < 9000 AND grp >= 0 AND grp <> 7 AND id > 0 AND val <> grp) FROM bench.facts";
    expr_nested_arithmetic: 1 x "SELECT SUM(((val + 1) * 2 - (grp + 3)) * ((id - 4) + (val - 5))) FROM bench.facts";
    expr_nested_case: 1 x
        "SELECT SUM(CASE WHEN val < 10 THEN 1 WHEN grp = 3 THEN 2 WHEN val > 9000 THEN CASE WHEN grp > 9 THEN 3 ELSE 4 END ELSE 5 END)
         FROM bench.facts";

    // Dates, formats and JSON
    date_add_and_diff: 1 x
        "SELECT DATE_ADD(day, INTERVAL 3 DAY), DATE_DIFF(DATE '2024-01-01', day, MONTH), DATE_TRUNC(day, WEEK) FROM bench.facts";
    timestamp_add_and_trunc: 1 x
        "SELECT TIMESTAMP_ADD(ts, INTERVAL 90 MINUTE), TIMESTAMP_TRUNC(ts, HOUR) FROM bench.facts";
    interval_arithmetic: 1 x "SELECT day + INTERVAL 1 MONTH, ts - INTERVAL '1:30' HOUR TO MINUTE FROM bench.facts";
    format_timestamp: 1 x "SELECT FORMAT_TIMESTAMP('%Y-%m-%d %H:%M:%E3S %Z', ts, 'Europe/Madrid') FROM bench.facts";
    cast_text_to_date_with_format: 1 x "SELECT CAST(day_text AS DATE FORMAT 'DD/MM/YYYY') FROM bench.texts";
    parse_dates: 1 x "SELECT PARSE_DATE('%d/%m/%Y', day_text) FROM bench.texts";
    json_values: 1 x "SELECT JSON_VALUE(doc, '$.id'), JSON_VALUE(PARSE_JSON(doc), '$.tags[0]') FROM bench.texts";
}

write_benches! {
    insert_select: "INSERT INTO bench.changes (id, val) SELECT id, val FROM bench.facts";
    update_with_filter: "UPDATE bench.facts SET val = val + 1 WHERE grp < 250";
    delete_with_filter: "DELETE FROM bench.facts WHERE val > 5000";
    merge_changes:
        "MERGE bench.facts t USING bench.changes s ON t.id = s.id
         WHEN MATCHED THEN UPDATE SET val = s.val";
    script_loop:
        "DECLARE i INT64 DEFAULT 0; WHILE i < 500 DO SET i = i + 1; END WHILE; SELECT i;";
}
