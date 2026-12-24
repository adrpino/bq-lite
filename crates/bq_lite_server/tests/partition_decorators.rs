//! `tabledata.list` partition decorators must return only the rows of that partition.
//! Expected rows were checked on real `BigQuery`, with the same data in partitioned temp tables.

use bq_lite_server::{build_router, ServerState};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value as JsonValue};
use tokio::net::TcpListener;

type TestErr = Box<dyn std::error::Error + Send + Sync>;

/// String at a JSON pointer, or `""` when it is missing.
fn text<'a>(body: &'a JsonValue, pointer: &str) -> &'a str {
    body.pointer(pointer)
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
}

struct Api {
    base: String,
    client: Client,
}

impl Api {
    /// Starts a server with an empty dataset `ds` and runs `sql` in it.
    async fn start(sql: &str) -> Result<Self, TestErr> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let _server = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(ServerState::new("demo"))).await;
        });
        let api = Self {
            base: format!("http://{addr}/bigquery/v2/projects/demo"),
            client: Client::new(),
        };
        api.query(&format!("CREATE SCHEMA ds; {sql}")).await?;
        Ok(api)
    }

    async fn query(&self, sql: &str) -> Result<(), TestErr> {
        self.post("queries", json!({ "useLegacySql": false, "query": sql }))
            .await
    }

    async fn post(&self, path: &str, body: JsonValue) -> Result<(), TestErr> {
        let resp = self
            .client
            .post(format!("{}/{path}", self.base))
            .json(&body)
            .send()
            .await?;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "{path}: {}",
            resp.text().await?
        );
        Ok(())
    }

    async fn list(&self, table: &str) -> Result<(StatusCode, JsonValue), TestErr> {
        let url = if table.contains('?') {
            table.replacen('?', "/data?", 1)
        } else {
            format!("{table}/data")
        };
        let resp = self
            .client
            .get(format!("{}/datasets/ds/tables/{url}", self.base))
            .send()
            .await?;
        Ok((resp.status(), resp.json().await?))
    }

    /// Asserts the first column of the returned rows and that `totalRows` counts the partition.
    async fn assert_ids(&self, table: &str, total: &str, ids: &[&str]) -> Result<(), TestErr> {
        let (status, body) = self.list(table).await?;
        assert_eq!(status, StatusCode::OK, "{table}: {body}");
        assert_eq!(text(&body, "/totalRows"), total, "totalRows of {table}");
        let got: Vec<&str> = body
            .get("rows")
            .and_then(JsonValue::as_array)
            .into_iter()
            .flatten()
            .map(|r| text(r, "/f/0/v"))
            .collect();
        assert_eq!(got, ids, "rows of {table}");
        Ok(())
    }

    async fn assert_400(&self, table: &str, message: &str) -> Result<(), TestErr> {
        let (status, body) = self.list(table).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{table}: {body}");
        let got = text(&body, "/error/message");
        assert!(got.contains(message), "{table}: {got}");
        Ok(())
    }
}

const DAILY_ROWS: &str = "INSERT INTO ds.t VALUES
    (1, DATE '2025-06-01'), (2, NULL), (3, DATE '2025-06-02'),
    (4, NULL), (5, DATE '2025-06-01'), (6, NULL);";

#[tokio::test]
async fn date_column_decorators_return_only_their_partition() -> Result<(), TestErr> {
    let api = Api::start(&format!(
        "CREATE TABLE ds.t (id INT64, d DATE) PARTITION BY d; {DAILY_ROWS}"
    ))
    .await?;
    api.assert_ids("t", "6", &["1", "2", "3", "4", "5", "6"])
        .await?;
    api.assert_ids("t$__NULL__", "3", &["2", "4", "6"]).await?;
    api.assert_ids("t$__UNPARTITIONED__", "0", &[]).await?;
    api.assert_ids("t$20250601", "2", &["1", "5"]).await?;
    api.assert_ids("t$20250602", "1", &["3"]).await?;
    api.assert_ids("t$20240101", "0", &[]).await?;
    Ok(())
}

#[tokio::test]
async fn null_partition_paginates_over_its_own_rows() -> Result<(), TestErr> {
    let api = Api::start(&format!(
        "CREATE TABLE ds.t (id INT64, d DATE) PARTITION BY d; {DAILY_ROWS}"
    ))
    .await?;
    api.assert_ids("t$__NULL__?maxResults=2", "3", &["2", "4"])
        .await?;
    let (_, first) = api.list("t$__NULL__?maxResults=2").await?;
    let token = text(&first, "/pageToken");
    let next = format!("t$__NULL__?maxResults=2&pageToken={token}");
    api.assert_ids(&next, "3", &["6"]).await?;
    let (_, last) = api.list(&next).await?;
    assert!(last.get("pageToken").is_none());
    api.assert_ids("t$__NULL__?startIndex=9", "3", &[]).await?;
    Ok(())
}

#[tokio::test]
async fn null_partition_is_empty_without_null_keys() -> Result<(), TestErr> {
    let api = Api::start(
        "CREATE TABLE ds.t (id INT64, d DATE) PARTITION BY d;
         INSERT INTO ds.t VALUES (1, DATE '2025-06-01');",
    )
    .await?;
    api.assert_ids("t$__NULL__", "0", &[]).await
}

#[tokio::test]
async fn timestamp_expressions_partition_by_day_or_month() -> Result<(), TestErr> {
    let rows = "(1, TIMESTAMP '2025-06-01 23:59:59 UTC'), (2, NULL),
                (3, TIMESTAMP '2025-06-02 00:00:00 UTC')";
    let api = Api::start(&format!(
        "CREATE TABLE ds.by_date (id INT64, ts TIMESTAMP) PARTITION BY DATE(ts);
         INSERT INTO ds.by_date VALUES {rows};
         CREATE TABLE ds.by_day (id INT64, ts TIMESTAMP) PARTITION BY TIMESTAMP_TRUNC(ts, DAY);
         INSERT INTO ds.by_day VALUES {rows};
         CREATE TABLE ds.by_month (id INT64, ts TIMESTAMP) PARTITION BY TIMESTAMP_TRUNC(ts, MONTH);
         INSERT INTO ds.by_month VALUES {rows};"
    ))
    .await?;
    for table in ["by_date", "by_day"] {
        api.assert_ids(&format!("{table}$20250601"), "1", &["1"])
            .await?;
        api.assert_ids(&format!("{table}$20250602"), "1", &["3"])
            .await?;
        api.assert_ids(&format!("{table}$__NULL__"), "1", &["2"])
            .await?;
    }
    api.assert_ids("by_month$__NULL__", "1", &["2"]).await?;
    api.assert_400("by_month$20250601", "Partition key is invalid: 20250601")
        .await
}

#[tokio::test]
async fn ingestion_time_table_has_no_null_partition() -> Result<(), TestErr> {
    let api = Api::start("SELECT 1;").await?;
    api.post(
        "datasets/ds/tables",
        json!({
            "tableReference": { "tableId": "t" },
            "timePartitioning": { "type": "DAY" },
            "schema": { "fields": [{ "name": "id", "type": "INT64" }] }
        }),
    )
    .await?;
    api.post(
        "datasets/ds/tables/t$20240517/insertAll",
        json!({ "rows": [{ "json": { "id": 7 } }] }),
    )
    .await?;
    api.assert_ids("t$20240517", "1", &["7"]).await?;
    api.assert_ids("t$__NULL__", "0", &[]).await?;
    api.assert_ids("t$__UNPARTITIONED__", "0", &[]).await
}

#[tokio::test]
async fn special_decorators_reject_unpartitioned_tables() -> Result<(), TestErr> {
    let api = Api::start("CREATE TABLE ds.t (id INT64); INSERT INTO ds.t VALUES (1);").await?;
    for table in ["t$__NULL__", "t$__UNPARTITIONED__", "t$20250601", "t$abc"] {
        api.assert_400(table, "a table that is not partitioned")
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn datetime_column_partitions_by_day() -> Result<(), TestErr> {
    let api = Api::start(
        "CREATE TABLE ds.t (id INT64, d DATETIME) PARTITION BY DATETIME_TRUNC(d, DAY);
         INSERT INTO ds.t VALUES (1, DATETIME '2025-06-01 23:59:59'), (2, NULL),
           (3, DATETIME '2025-06-02 00:00:00');",
    )
    .await?;
    api.assert_ids("t$__NULL__", "1", &["2"]).await?;
    api.assert_ids("t$20250601", "1", &["1"]).await?;
    api.assert_ids("t$20250602", "1", &["3"]).await
}

#[tokio::test]
async fn hour_month_and_year_keys_match_the_partition_unit() -> Result<(), TestErr> {
    let api = Api::start(
        "CREATE TABLE ds.h (id INT64, d TIMESTAMP) PARTITION BY TIMESTAMP_TRUNC(d, HOUR);
         CREATE TABLE ds.m (id INT64, d TIMESTAMP) PARTITION BY TIMESTAMP_TRUNC(d, MONTH);
         CREATE TABLE ds.y (id INT64, d TIMESTAMP) PARTITION BY TIMESTAMP_TRUNC(d, YEAR);
         INSERT INTO ds.h VALUES
           (1, TIMESTAMP '2025-06-01 05:10:00+00'), (2, NULL),
           (3, TIMESTAMP '2025-06-02 23:00:00+00'), (4, TIMESTAMP '2024-06-02 23:00:00+00');
         INSERT INTO ds.m SELECT * FROM ds.h;
         INSERT INTO ds.y SELECT * FROM ds.h;",
    )
    .await?;
    api.assert_ids("h$2025060105", "1", &["1"]).await?;
    api.assert_ids("h$2025060123", "0", &[]).await?;
    api.assert_ids("m$202506", "2", &["1", "3"]).await?;
    api.assert_ids("y$2025", "2", &["1", "3"]).await?;
    for table in [
        "h$2025",
        "h$202506",
        "h$20250601",
        "h$abc",
        "m$2025",
        "m$20250601",
        "m$2025060105",
        "y$202506",
        "y$2025060105",
        "y$10",
    ] {
        let key = table.split_once('$').map_or("", |(_, key)| key);
        api.assert_400(table, &format!("Partition key is invalid: {key}"))
            .await?;
    }
    for table in ["h", "m", "y"] {
        api.assert_ids(&format!("{table}$__NULL__"), "1", &["2"])
            .await?;
        api.assert_ids(&format!("{table}$__UNPARTITIONED__"), "0", &[])
            .await?;
    }
    Ok(())
}

#[tokio::test]
async fn integer_range_keys_are_range_starts() -> Result<(), TestErr> {
    let api = Api::start(
        "CREATE TABLE ds.r (id INT64, n INT64)
           PARTITION BY RANGE_BUCKET(n, GENERATE_ARRAY(0, 100, 10));
         INSERT INTO ds.r VALUES (1, 5), (2, NULL), (3, 15), (4, 1000), (5, -3);",
    )
    .await?;
    api.assert_ids("r$0", "1", &["1"]).await?;
    api.assert_ids("r$10", "1", &["3"]).await?;
    api.assert_ids("r$90", "0", &[]).await?;
    api.assert_ids("r$__NULL__", "1", &["2"]).await?;
    // Rows outside the range.
    api.assert_ids("r$__UNPARTITIONED__", "2", &["4", "5"])
        .await?;
    for key in ["5", "100", "-10", "2025", "20250601", "abc"] {
        api.assert_400(
            &format!("r${key}"),
            &format!("Partition key is invalid: {key}"),
        )
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn name_ending_in_dollar_is_a_missing_table() -> Result<(), TestErr> {
    let api = Api::start("CREATE TABLE ds.t (d DATE) PARTITION BY d;").await?;
    let (status, _) = api.list("t$").await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    Ok(())
}
