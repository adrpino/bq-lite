//! Regression tests for GitHub issue #121:
//! `BigQuery` refuses a correlated `EXISTS` / `NOT EXISTS` whose subquery reads an
//! aggregate over a join of an `UNNEST` array with a base table.

use bq_lite_core::{BqError, BqErrorKind, BqValue, Engine};

fn setup_engine() -> Result<Engine, Box<dyn std::error::Error>> {
    let mut engine = Engine::new();
    for stmt in [
        "CREATE SCHEMA ds",
        "CREATE TABLE ds.shakespeare (word STRING, word_count INT64)",
        "INSERT INTO ds.shakespeare VALUES ('the', 1), ('and', 2), ('king', 5)",
        "CREATE TABLE ds.empty_words (word STRING, word_count INT64)",
    ] {
        engine.exec(stmt)?;
    }
    Ok(engine)
}

fn assert_unsupported_correlated(err: &BqError) {
    assert_eq!(err.kind, BqErrorKind::Query);
    assert_eq!(err.api_reason(), "invalidQuery");
    assert_eq!(err.http_status(), 400);
    assert_eq!(
        err.message,
        "Correlated subqueries that reference other tables are not supported unless they can be de-correlated, such as by transforming them into an efficient JOIN."
    );
}

#[test]
fn issue_121_repro_not_exists_with_ge_correlation_is_refused(
) -> Result<(), Box<dyn std::error::Error>> {
    let engine = setup_engine()?;
    let sql = "
        WITH picked AS (
          SELECT s.word, s.word_count
          FROM UNNEST([STRUCT([1, 2] AS counts)]) AS rule
          JOIN ds.shakespeare AS s ON s.word_count IN UNNEST(rule.counts)
        ),
        grouped AS (
          SELECT word, MAX(word_count) AS total FROM picked GROUP BY word
        )
        SELECT results.word
        FROM ds.shakespeare AS results
        WHERE NOT EXISTS (
          SELECT 1 FROM grouped
          WHERE grouped.word = results.word AND grouped.total >= results.word_count
        )
    ";
    let err = engine.query(sql).unwrap_err();
    assert_unsupported_correlated(&err);
    Ok(())
}

#[test]
fn issue_121_matrix_eq_only_correlation_is_refused() -> Result<(), Box<dyn std::error::Error>> {
    let engine = setup_engine()?;
    let sql = "
        WITH picked AS (
          SELECT s.word, s.word_count
          FROM UNNEST([STRUCT([1, 2] AS counts)]) AS rule
          JOIN ds.shakespeare AS s ON s.word_count IN UNNEST(rule.counts)
        ),
        grouped AS (
          SELECT word, MAX(word_count) AS total FROM picked GROUP BY word
        )
        SELECT results.word
        FROM ds.shakespeare AS results
        WHERE NOT EXISTS (
          SELECT 1 FROM grouped
          WHERE grouped.word = results.word AND grouped.total = results.word_count
        )
    ";
    let err = engine.query(sql).unwrap_err();
    assert_unsupported_correlated(&err);
    Ok(())
}

#[test]
fn issue_121_matrix_without_group_by_is_accepted() -> Result<(), Box<dyn std::error::Error>> {
    let engine = setup_engine()?;
    let sql = "
        WITH picked AS (
          SELECT s.word, s.word_count
          FROM UNNEST([STRUCT([1, 2] AS counts)]) AS rule
          JOIN ds.shakespeare AS s ON s.word_count IN UNNEST(rule.counts)
        ),
        grouped AS (
          SELECT word, word_count AS total FROM picked
        )
        SELECT results.word
        FROM ds.shakespeare AS results
        WHERE NOT EXISTS (
          SELECT 1 FROM grouped
          WHERE grouped.word = results.word AND grouped.total >= results.word_count
        )
        ORDER BY results.word
    ";
    let res = engine.query(sql)?;
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0][0], BqValue::String("king".to_owned()));
    Ok(())
}

#[test]
fn issue_121_matrix_group_by_directly_over_table_is_accepted(
) -> Result<(), Box<dyn std::error::Error>> {
    let engine = setup_engine()?;
    let sql = "
        WITH picked AS (
          SELECT s.word, s.word_count
          FROM ds.shakespeare AS s
          WHERE s.word_count IN (1, 2)
        ),
        grouped AS (
          SELECT word, MAX(word_count) AS total FROM picked GROUP BY word
        )
        SELECT results.word
        FROM ds.shakespeare AS results
        WHERE NOT EXISTS (
          SELECT 1 FROM grouped
          WHERE grouped.word = results.word AND grouped.total >= results.word_count
        )
        ORDER BY results.word
    ";
    let res = engine.query(sql)?;
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0][0], BqValue::String("king".to_owned()));
    Ok(())
}

#[test]
fn issue_121_matrix_literal_cte_instead_of_table_is_accepted(
) -> Result<(), Box<dyn std::error::Error>> {
    let engine = setup_engine()?;
    let sql = "
        WITH literal_rows AS (
          SELECT 'the' AS word, 1 AS word_count
        ),
        picked AS (
          SELECT s.word, s.word_count
          FROM UNNEST([STRUCT([1, 2] AS counts)]) AS rule
          JOIN literal_rows AS s ON s.word_count IN UNNEST(rule.counts)
        ),
        grouped AS (
          SELECT word, MAX(word_count) AS total FROM picked GROUP BY word
        )
        SELECT results.word
        FROM literal_rows AS results
        WHERE NOT EXISTS (
          SELECT 1 FROM grouped
          WHERE grouped.word = results.word AND grouped.total >= results.word_count
        )
    ";
    let res = engine.query(sql)?;
    assert_eq!(res.rows.len(), 0);
    Ok(())
}

#[test]
fn issue_121_edge_cases_exists_empty_and_inline() -> Result<(), Box<dyn std::error::Error>> {
    let engine = setup_engine()?;

    // Positive EXISTS is also refused.
    let exists_sql = "
        WITH picked AS (
          SELECT s.word, s.word_count
          FROM UNNEST([STRUCT([1, 2] AS counts)]) AS rule
          JOIN ds.shakespeare AS s ON s.word_count IN UNNEST(rule.counts)
        ),
        grouped AS (
          SELECT word, MAX(word_count) AS total FROM picked GROUP BY word
        )
        SELECT results.word
        FROM ds.shakespeare AS results
        WHERE EXISTS (
          SELECT 1 FROM grouped WHERE grouped.word = results.word
        )
    ";
    assert_unsupported_correlated(&engine.query(exists_sql).unwrap_err());

    // Empty outer table still fails at planning time.
    let empty_outer_sql = "
        WITH picked AS (
          SELECT s.word, s.word_count
          FROM UNNEST([STRUCT([1, 2] AS counts)]) AS rule
          JOIN ds.shakespeare AS s ON s.word_count IN UNNEST(rule.counts)
        ),
        grouped AS (
          SELECT word, MAX(word_count) AS total FROM picked GROUP BY word
        )
        SELECT results.word
        FROM ds.empty_words AS results
        WHERE NOT EXISTS (
          SELECT 1 FROM grouped WHERE grouped.word = results.word
        )
    ";
    assert_unsupported_correlated(&engine.query(empty_outer_sql).unwrap_err());

    // Inline derived subquery (no CTEs) is also refused.
    let inline_sql = "
        SELECT results.word
        FROM ds.shakespeare AS results
        WHERE NOT EXISTS (
          SELECT 1 FROM (
            SELECT s.word, MAX(s.word_count) AS total
            FROM UNNEST([STRUCT([1, 2] AS counts)]) AS rule
            JOIN ds.shakespeare AS s ON s.word_count IN UNNEST(rule.counts)
            GROUP BY s.word
          ) AS grouped
          WHERE grouped.word = results.word AND grouped.total >= results.word_count
        )
    ";
    assert_unsupported_correlated(&engine.query(inline_sql).unwrap_err());
    Ok(())
}

#[test]
fn issue_121_edge_cases_unqualified_uncorrelated_and_view() -> Result<(), Box<dyn std::error::Error>>
{
    let mut engine = setup_engine()?;

    // Unqualified outer column reference is also detected and refused.
    let unqualified_sql = "
        WITH picked AS (
          SELECT s.word, s.word_count
          FROM UNNEST([STRUCT([1, 2] AS counts)]) AS rule
          JOIN ds.shakespeare AS s ON s.word_count IN UNNEST(rule.counts)
        ),
        grouped AS (
          SELECT word, MAX(word_count) AS total FROM picked GROUP BY word
        )
        SELECT word
        FROM ds.shakespeare
        WHERE NOT EXISTS (
          SELECT 1 FROM grouped WHERE grouped.total >= word_count
        )
    ";
    assert_unsupported_correlated(&engine.query(unqualified_sql).unwrap_err());

    // Uncorrelated NOT EXISTS over grouped remains accepted.
    let uncorrelated_sql = "
        WITH picked AS (
          SELECT s.word, s.word_count
          FROM UNNEST([STRUCT([1, 2] AS counts)]) AS rule
          JOIN ds.shakespeare AS s ON s.word_count IN UNNEST(rule.counts)
        ),
        grouped AS (
          SELECT word, MAX(word_count) AS total FROM picked GROUP BY word
        )
        SELECT results.word
        FROM ds.shakespeare AS results
        WHERE NOT EXISTS (
          SELECT 1 FROM grouped WHERE grouped.total > 100
        )
    ";
    let res = engine.query(uncorrelated_sql)?;
    assert_eq!(res.rows.len(), 3);

    // CREATE VIEW validates the query during schema inference.
    let create_view_sql = "
        CREATE VIEW ds.bad_view AS
        WITH picked AS (
          SELECT s.word, s.word_count
          FROM UNNEST([STRUCT([1, 2] AS counts)]) AS rule
          JOIN ds.shakespeare AS s ON s.word_count IN UNNEST(rule.counts)
        ),
        grouped AS (
          SELECT word, MAX(word_count) AS total FROM picked GROUP BY word
        )
        SELECT results.word
        FROM ds.shakespeare AS results
        WHERE NOT EXISTS (
          SELECT 1 FROM grouped WHERE grouped.word = results.word
        )
    ";
    assert_unsupported_correlated(&engine.exec(create_view_sql).unwrap_err());

    Ok(())
}

#[test]
fn issue_165_groups_of_the_subquery_itself_are_accepted() -> Result<(), Box<dyn std::error::Error>>
{
    let engine = setup_engine()?;
    let subquery = "SELECT SUM(s.word_count * n) FROM ds.shakespeare AS s, UNNEST([1, 2]) AS n
        WHERE s.word = results.word";
    let totals = format!("SELECT ({subquery}) FROM ds.shakespeare AS results ORDER BY 1");
    let rows = engine.query(&totals)?.rows;
    let expected: Vec<Vec<BqValue>> = [3, 6, 15].map(|n| vec![BqValue::Int64(n)]).into();
    assert_eq!(rows, expected);

    let having = format!("SELECT ({subquery} HAVING COUNT(*) > 1) FROM ds.shakespeare AS results");
    assert_unsupported_correlated(&engine.query(&having).unwrap_err());
    Ok(())
}
