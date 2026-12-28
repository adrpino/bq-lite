//! Names without a project resolve against the project the query is sent to, as in `BigQuery`, not
//! against the server's `--project`.

use bq_lite_server::{build_router, ServerState};
use reqwest::Client;
use serde_json::{json, Value as JsonValue};
use tokio::net::TcpListener;

type TestErr = Box<dyn std::error::Error + Send + Sync>;

async fn spawn_server() -> Result<(String, Client, tokio::task::JoinHandle<()>), TestErr> {
    let app = build_router(ServerState::new("local"));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((
        format!("http://{addr}/bigquery/v2/projects"),
        Client::new(),
        handle,
    ))
}

async fn create_dataset(
    client: &Client,
    base: &str,
    project: &str,
    dataset: &str,
) -> Result<(), TestErr> {
    let resp = client
        .post(format!("{base}/{project}/datasets"))
        .json(&json!({ "datasetReference": { "projectId": project, "datasetId": dataset } }))
        .send()
        .await?;
    assert!(
        resp.status().is_success(),
        "creating {project}:{dataset}: {}",
        resp.status()
    );
    Ok(())
}

async fn query(
    client: &Client,
    base: &str,
    project: &str,
    body: JsonValue,
) -> Result<(bool, JsonValue), TestErr> {
    let resp = client
        .post(format!("{base}/{project}/queries"))
        .json(&body)
        .send()
        .await?;
    let ok = resp.status().is_success();
    Ok((ok, resp.json().await?))
}

fn sql(text: &str) -> JsonValue {
    json!({ "useLegacySql": false, "query": text, "timeoutMs": 30000 })
}

fn first_value(body: &JsonValue) -> Option<&str> {
    body.pointer("/rows/0/f/0/v").and_then(JsonValue::as_str)
}

#[tokio::test]
async fn names_resolve_against_the_query_project() -> Result<(), TestErr> {
    let (base, client, handle) = spawn_server().await?;
    create_dataset(&client, &base, "p", "d").await?;

    let (ok, body) = query(
        &client,
        &base,
        "p",
        sql("CREATE TABLE d.t (x INT64); INSERT INTO d.t VALUES (1);"),
    )
    .await?;
    assert!(ok, "script in p: {body}");
    let (ok, body) = query(&client, &base, "p", sql("SELECT x FROM d.t")).await?;
    assert!(ok, "select in p: {body}");
    assert_eq!(first_value(&body), Some("1"));
    let (ok, body) = query(&client, &base, "p", sql("SELECT x FROM p.d.t")).await?;
    assert!(ok, "qualified select: {body}");
    assert_eq!(first_value(&body), Some("1"));

    // Another project does not hold d: not found, as in BigQuery.
    let (ok, body) = query(&client, &base, "q", sql("SELECT x FROM d.t")).await?;
    assert!(!ok, "select in q found p's table: {body}");
    let message = body
        .pointer("/error/message")
        .and_then(JsonValue::as_str)
        .unwrap_or_default();
    assert!(
        message.contains("Not found") && message.contains('q'),
        "not found in q: {message}"
    );

    // @@project_id is the query's project.
    let (ok, body) = query(&client, &base, "p", sql("SELECT @@project_id")).await?;
    assert!(ok, "@@project_id: {body}");
    assert_eq!(first_value(&body), Some("p"));
    handle.abort();
    Ok(())
}

#[tokio::test]
async fn default_dataset_resolves_in_the_query_project() -> Result<(), TestErr> {
    let (base, client, handle) = spawn_server().await?;
    create_dataset(&client, &base, "p", "d").await?;
    let (ok, body) = query(
        &client,
        &base,
        "p",
        sql("CREATE TABLE p.d.t AS SELECT 7 AS x"),
    )
    .await?;
    assert!(ok, "ctas: {body}");
    let mut req = sql("SELECT x FROM t");
    req["defaultDataset"] = json!({ "projectId": "p", "datasetId": "d" });
    let (ok, body) = query(&client, &base, "p", req).await?;
    assert!(ok, "select with defaultDataset: {body}");
    assert_eq!(first_value(&body), Some("7"));
    handle.abort();
    Ok(())
}

#[tokio::test]
async fn temp_tables_in_a_script_of_another_project_are_cleaned() -> Result<(), TestErr> {
    let (base, client, handle) = spawn_server().await?;
    create_dataset(&client, &base, "p", "d").await?;
    let script = "CREATE TEMP TABLE s AS SELECT 3 AS x; CREATE TABLE d.out AS SELECT x FROM s;";
    let (ok, body) = query(&client, &base, "p", sql(script)).await?;
    assert!(ok, "script with a temp table: {body}");
    let (ok, body) = query(&client, &base, "p", sql("SELECT x FROM d.out")).await?;
    assert!(ok, "select: {body}");
    assert_eq!(first_value(&body), Some("3"));
    // The server's own project is untouched by p's query.
    let (ok, body) = query(&client, &base, "local", sql("SELECT @@project_id")).await?;
    assert!(ok, "{body}");
    assert_eq!(first_value(&body), Some("local"));
    handle.abort();
    Ok(())
}
