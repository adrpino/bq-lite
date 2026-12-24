//! Regression tests for GitHub issue #96:
//! REST `tabledata.list` pagination (`startIndex`, `pageToken`, `maxResults`, and `$YYYYMMDD`
//! partition decorators) must return exact rows and `totalRows` via chunk-range slicing.

use bq_lite_server::{build_router, ServerState};
use serde_json::{json, Value};
use tokio::net::TcpListener;

const PROJECT_PREFIX: &str = "/bigquery/v2/projects/local";

async fn spawn_server(state: ServerState) -> Result<String, Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        let _ = axum::serve(listener, build_router(state)).await;
    });
    Ok(base)
}

async fn run_query(
    client: &reqwest::Client,
    base: &str,
    sql: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    let resp = client
        .post(format!("{base}{PROJECT_PREFIX}/queries"))
        .json(&json!({ "query": sql, "useLegacySql": false }))
        .send()
        .await?;
    Ok(resp.json().await?)
}

#[tokio::test]
async fn tabledata_list_paginates_across_chunks() -> Result<(), Box<dyn std::error::Error>> {
    let base = spawn_server(ServerState::new("local")).await?;
    let client = reqwest::Client::new();

    run_query(&client, &base, "CREATE SCHEMA ds").await?;
    run_query(
        &client,
        &base,
        "CREATE TABLE ds.t AS SELECT id FROM UNNEST(GENERATE_ARRAY(1, 2500)) AS id",
    )
    .await?;

    let mut collected = Vec::new();
    let mut token: Option<String> = None;
    let mut pages = 0_usize;
    loop {
        let mut url = format!("{base}{PROJECT_PREFIX}/datasets/ds/tables/t/data?maxResults=400");
        if let Some(ref t) = token {
            url.push_str("&pageToken=");
            url.push_str(t);
        }
        let body: Value = client.get(&url).send().await?.json().await?;
        assert_eq!(body.get("totalRows").and_then(Value::as_str), Some("2500"));
        let rows = body
            .get("rows")
            .and_then(Value::as_array)
            .ok_or("missing rows")?;
        for r in rows {
            let v = r
                .pointer("/f/0/v")
                .and_then(Value::as_str)
                .ok_or("missing cell")?
                .parse::<i64>()?;
            collected.push(v);
        }
        pages += 1;
        token = body
            .get("pageToken")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if token.is_none() {
            break;
        }
    }
    assert_eq!(pages, 7);
    assert_eq!(collected, (1..=2500).collect::<Vec<_>>());

    let tail: Value = client
        .get(format!(
            "{base}{PROJECT_PREFIX}/datasets/ds/tables/t/data?startIndex=2498&maxResults=10"
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(tail.get("totalRows").and_then(Value::as_str), Some("2500"));
    assert_eq!(
        tail.get("rows").and_then(Value::as_array).map(Vec::len),
        Some(2)
    );
    assert!(tail.get("pageToken").is_none());

    let past: Value = client
        .get(format!(
            "{base}{PROJECT_PREFIX}/datasets/ds/tables/t/data?startIndex=9999&maxResults=10"
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(past.get("totalRows").and_then(Value::as_str), Some("2500"));
    assert_eq!(
        past.get("rows").and_then(Value::as_array).map(Vec::len),
        Some(0)
    );
    assert!(past.get("pageToken").is_none());
    Ok(())
}

#[tokio::test]
async fn tabledata_list_paginates_partition_decorator() -> Result<(), Box<dyn std::error::Error>> {
    let base = spawn_server(ServerState::new("local")).await?;
    let client = reqwest::Client::new();

    run_query(&client, &base, "CREATE SCHEMA ds").await?;
    run_query(
        &client,
        &base,
        "CREATE TABLE ds.parted (id INT64) PARTITION BY _PARTITIONDATE",
    )
    .await?;
    client
        .post(format!(
            "{base}{PROJECT_PREFIX}/datasets/ds/tables/parted$20260414/insertAll"
        ))
        .json(&json!({"rows": [{"json": {"id": 1}}, {"json": {"id": 2}}]}))
        .send()
        .await?;
    client
        .post(format!(
            "{base}{PROJECT_PREFIX}/datasets/ds/tables/parted$20260415/insertAll"
        ))
        .json(&json!({"rows": [{"json": {"id": 10}}, {"json": {"id": 20}}, {"json": {"id": 30}}]}))
        .send()
        .await?;

    let part_page: Value = client
        .get(format!(
            "{base}{PROJECT_PREFIX}/datasets/ds/tables/parted$20260415/data?startIndex=1&maxResults=1"
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        part_page.get("totalRows").and_then(Value::as_str),
        Some("3")
    );
    assert_eq!(
        part_page.get("pageToken").and_then(Value::as_str),
        Some("2")
    );
    assert_eq!(
        part_page.pointer("/rows/0/f/0/v").and_then(Value::as_str),
        Some("20")
    );
    Ok(())
}
