//! The REST schema gives the collation of `STRING` columns, as in `BigQuery`.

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

#[tokio::test]
async fn schema_has_the_collation() -> Result<(), TestErr> {
    let (base, client, handle) = spawn_server().await?;
    create_dataset(&client, &base, "p", "d").await?;
    let script = "CREATE TABLE d.t (k STRING COLLATE 'und:ci', plain STRING, \
                  tags ARRAY<STRING COLLATE 'und:ci'>, s STRUCT<x STRING COLLATE 'und:ci'>);";
    let (ok, body) = query(&client, &base, "p", sql(script)).await?;
    assert!(ok, "create: {body}");

    let (ok, body) = query(&client, &base, "p", sql("SELECT * FROM d.t")).await?;
    assert!(ok, "select: {body}");
    let table: JsonValue = client
        .get(format!("{base}/p/datasets/d/tables/t"))
        .send()
        .await?
        .json()
        .await?;
    for schema in [&body["schema"], &table["schema"]] {
        assert_eq!(schema["fields"][0]["collation"], "und:ci", "{schema}");
        assert!(schema["fields"][1].get("collation").is_none(), "{schema}");
        assert_eq!(schema["fields"][2]["collation"], "und:ci", "{schema}");
        assert_eq!(
            schema["fields"][3]["fields"][0]["collation"], "und:ci",
            "{schema}"
        );
    }
    handle.abort();
    Ok(())
}
