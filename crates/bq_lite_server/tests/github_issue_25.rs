use axum::http::StatusCode;
use bq_lite_server::{build_router, ServerState};
use serde_json::{json, Value as JsonValue};
use tokio::net::TcpListener;

async fn spawn_server() -> Result<String, std::io::Error> {
    let state = ServerState::new("test-proj");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, build_router(state)).await;
    });
    Ok(format!("http://{addr}"))
}

#[tokio::test]
async fn issue_25_use_int64_timestamp_jobs_and_sync_queries() {
    let base = spawn_server().await.unwrap();
    let client = reqwest::Client::new();

    let sql = "SELECT \
        TIMESTAMP '2026-11-30 12:00:00.123456+00' AS ts, \
        TIMESTAMP '2026-11-30 12:00:00+00' AS ts_whole, \
        TIMESTAMP '1969-12-31 23:59:59.500000+00' AS ts_neg, \
        CAST(NULL AS TIMESTAMP) AS ts_null, \
        [TIMESTAMP '2026-11-30 12:00:00.123456+00', NULL] AS ts_arr, \
        STRUCT(TIMESTAMP '2026-11-30 12:00:00.123456+00' AS inner_ts, \
               [TIMESTAMP '1970-01-01 00:00:01.000005+00'] AS inner_arr) AS ts_struct, \
        RANGE(TIMESTAMP '2026-11-30 12:00:00+00', TIMESTAMP '2026-11-30 12:00:01.5+00') AS ts_range";

    let job: JsonValue = client
        .post(format!("{base}/bigquery/v2/projects/test-proj/jobs"))
        .json(&json!({
            "configuration": { "query": { "query": sql, "useLegacySql": false } }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let job_id = job["jobReference"]["jobId"].as_str().unwrap();

    // Default (omitted): float seconds
    let default_res: JsonValue = client
        .get(format!(
            "{base}/bigquery/v2/projects/test-proj/queries/{job_id}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(default_res["rows"][0]["f"][0]["v"], "1796040000.123456");
    assert_eq!(default_res["rows"][0]["f"][1]["v"], "1796040000");

    // formatOptions.useInt64Timestamp=true: int64 microseconds as strings (incl. nested)
    let int64_res: JsonValue = client
        .get(format!(
            "{base}/bigquery/v2/projects/test-proj/queries/{job_id}?formatOptions.useInt64Timestamp=true"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let cells = &int64_res["rows"][0]["f"];
    assert_eq!(cells[0]["v"], "1796040000123456");
    assert_eq!(cells[1]["v"], "1796040000000000");
    assert_eq!(cells[2]["v"], "-500000");
    assert_eq!(cells[3]["v"], JsonValue::Null);
    assert_eq!(cells[4]["v"][0]["v"], "1796040000123456");
    assert_eq!(cells[4]["v"][1]["v"], JsonValue::Null);
    assert_eq!(cells[5]["v"]["f"][0]["v"], "1796040000123456");
    assert_eq!(cells[5]["v"]["f"][1]["v"][0]["v"], "1000005");
    assert_eq!(cells[6]["v"], "[1796040000000000, 1796040001500000)");
    assert_eq!(
        int64_res["schema"]["fields"][6]["rangeElementType"]["type"],
        "TIMESTAMP"
    );

    // jobs.query (POST /queries) with formatOptions.useInt64Timestamp in JSON body
    let sync_int64: JsonValue = client
        .post(format!("{base}/bigquery/v2/projects/test-proj/queries"))
        .json(&json!({
            "query": "SELECT TIMESTAMP '2026-11-30 12:00:00.123456+00' AS ts, [TIMESTAMP '2026-11-30 12:00:00.123456+00'] AS arr",
            "useLegacySql": false,
            "formatOptions": { "useInt64Timestamp": true }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sync_int64["rows"][0]["f"][0]["v"], "1796040000123456");
    assert_eq!(
        sync_int64["rows"][0]["f"][1]["v"][0]["v"],
        "1796040000123456"
    );
}

#[tokio::test]
async fn issue_25_use_int64_timestamp_tabledata_list() {
    let base = spawn_server().await.unwrap();
    let client = reqwest::Client::new();

    for setup_sql in [
        "CREATE SCHEMA fmt_ds",
        "CREATE TABLE fmt_ds.events AS SELECT TIMESTAMP '2026-11-30 12:00:00.123456+00' AS ts, STRUCT(TIMESTAMP '2026-11-30 12:00:00.123456+00' AS t) AS s",
    ] {
        let resp = client
            .post(format!("{base}/bigquery/v2/projects/test-proj/queries"))
            .json(&json!({ "query": setup_sql, "useLegacySql": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    let td_default: JsonValue = client
        .get(format!(
            "{base}/bigquery/v2/projects/test-proj/datasets/fmt_ds/tables/events/data"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(td_default["rows"][0]["f"][0]["v"], "1796040000.123456");

    let td_int64: JsonValue = client
        .get(format!(
            "{base}/bigquery/v2/projects/test-proj/datasets/fmt_ds/tables/events/data?formatOptions.useInt64Timestamp=true"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(td_int64["rows"][0]["f"][0]["v"], "1796040000123456");
    assert_eq!(
        td_int64["rows"][0]["f"][1]["v"]["f"][0]["v"],
        "1796040000123456"
    );
}
