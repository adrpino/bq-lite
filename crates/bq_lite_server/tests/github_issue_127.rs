//! Regression tests for GitHub issue #127:
//! `datasets.patch` / `datasets.update` with a stale `If-Match` etag must fail
//! with HTTP 412 Precondition Failed without mutating the dataset.

use bq_lite_server::{build_router, ServerState};
use reqwest::StatusCode;
use serde_json::{json, Value as JsonValue};
use tokio::net::TcpListener;

async fn spawn_server() -> Result<String, Box<dyn std::error::Error>> {
    let state = ServerState::new("test-proj");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, build_router(state)).await;
    });
    Ok(format!("http://{addr}"))
}

async fn create_dataset(
    client: &reqwest::Client,
    base: &str,
    dataset_id: &str,
) -> Result<JsonValue, Box<dyn std::error::Error>> {
    let resp = client
        .post(format!("{base}/bigquery/v2/projects/test-proj/datasets"))
        .json(&json!({ "datasetReference": { "datasetId": dataset_id } }))
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    Ok(resp.json().await?)
}

async fn get_dataset(
    client: &reqwest::Client,
    base: &str,
    dataset_id: &str,
) -> Result<JsonValue, Box<dyn std::error::Error>> {
    let resp = client
        .get(format!(
            "{base}/bigquery/v2/projects/test-proj/datasets/{dataset_id}"
        ))
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    Ok(resp.json().await?)
}

#[tokio::test]
async fn issue_127_patch_dataset_with_stale_etag_returns_412(
) -> Result<(), Box<dyn std::error::Error>> {
    let base = spawn_server().await?;
    let client = reqwest::Client::new();
    let _ = create_dataset(&client, &base, "d1").await?;

    let md1 = get_dataset(&client, &base, "d1").await?;
    let e1 = md1["etag"].as_str().ok_or("missing etag")?.to_owned();
    let url = format!("{base}/bigquery/v2/projects/test-proj/datasets/d1");

    // First patch with current etag E1 succeeds and advances etag to E2.
    let resp1 = client
        .patch(&url)
        .header("If-Match", &e1)
        .json(&json!({ "description": "first" }))
        .send()
        .await?;
    assert_eq!(resp1.status(), StatusCode::OK);
    let md2: JsonValue = resp1.json().await?;
    let e2 = md2["etag"].as_str().ok_or("missing etag")?.to_owned();
    assert_ne!(e1, e2, "etag must change after dataset metadata update");
    assert_eq!(md2["description"], json!("first"));

    // Second patch with stale etag E1 fails with 412 and leaves description unchanged.
    let resp2 = client
        .patch(&url)
        .header("If-Match", &e1)
        .json(&json!({ "description": "second" }))
        .send()
        .await?;
    assert_eq!(resp2.status(), StatusCode::PRECONDITION_FAILED);
    let err_body: JsonValue = resp2.json().await?;
    assert_eq!(err_body["error"]["code"], json!(412));
    assert_eq!(err_body["error"]["status"], json!("FAILED_PRECONDITION"));
    assert_eq!(
        err_body["error"]["errors"][0]["reason"],
        json!("conditionNotMet")
    );

    let after_failed = get_dataset(&client, &base, "d1").await?;
    assert_eq!(after_failed["description"], json!("first"));
    assert_eq!(after_failed["etag"], json!(e2));

    // Patching with the current etag E2 succeeds.
    let resp3 = client
        .patch(&url)
        .header("If-Match", &e2)
        .json(&json!({ "description": "second" }))
        .send()
        .await?;
    assert_eq!(resp3.status(), StatusCode::OK);
    let md3: JsonValue = resp3.json().await?;
    assert_eq!(md3["description"], json!("second"));
    assert_ne!(md3["etag"], json!(e2));
    Ok(())
}

#[tokio::test]
async fn issue_127_put_dataset_stale_etag_and_wildcard_and_no_header(
) -> Result<(), Box<dyn std::error::Error>> {
    let base = spawn_server().await?;
    let client = reqwest::Client::new();
    let md1 = create_dataset(&client, &base, "d2").await?;
    let e1 = md1["etag"].as_str().ok_or("missing etag")?.to_owned();
    let url = format!("{base}/bigquery/v2/projects/test-proj/datasets/d2");

    // PUT with bogus etag fails with 412.
    let stale = client
        .put(&url)
        .header("If-Match", "\"wrong-etag\"")
        .json(&json!({ "description": "nope" }))
        .send()
        .await?;
    assert_eq!(stale.status(), StatusCode::PRECONDITION_FAILED);

    // PUT with matching etag succeeds.
    let ok_put = client
        .put(&url)
        .header("If-Match", &e1)
        .json(&json!({ "description": "put-v1" }))
        .send()
        .await?;
    assert_eq!(ok_put.status(), StatusCode::OK);
    let md2: JsonValue = ok_put.json().await?;
    assert_ne!(md2["etag"], json!(e1));

    // PUT with stale E1 now fails with 412.
    let stale_put = client
        .put(&url)
        .header("If-Match", &e1)
        .json(&json!({ "description": "put-v2" }))
        .send()
        .await?;
    assert_eq!(stale_put.status(), StatusCode::PRECONDITION_FAILED);
    assert_eq!(
        get_dataset(&client, &base, "d2").await?["description"],
        json!("put-v1")
    );

    // Wildcard If-Match and omitted If-Match both succeed unconditionally.
    let star = client
        .patch(&url)
        .header("If-Match", "*")
        .json(&json!({ "description": "star-ok" }))
        .send()
        .await?;
    assert_eq!(star.status(), StatusCode::OK);

    let no_hdr = client
        .patch(&url)
        .json(&json!({ "description": "no-hdr-ok" }))
        .send()
        .await?;
    assert_eq!(no_hdr.status(), StatusCode::OK);
    assert_eq!(
        get_dataset(&client, &base, "d2").await?["description"],
        json!("no-hdr-ok")
    );
    Ok(())
}

#[tokio::test]
async fn issue_127_alter_schema_invalidates_previous_etag() -> Result<(), Box<dyn std::error::Error>>
{
    let base = spawn_server().await?;
    let client = reqwest::Client::new();
    let md1 = create_dataset(&client, &base, "d3").await?;
    let e1 = md1["etag"].as_str().ok_or("missing etag")?.to_owned();

    let alter = client
        .post(format!("{base}/bigquery/v2/projects/test-proj/queries"))
        .json(&json!({
            "query": "ALTER SCHEMA d3 SET OPTIONS(description = 'via-sql')",
            "useLegacySql": false,
        }))
        .send()
        .await?;
    assert_eq!(alter.status(), StatusCode::OK);

    let stale = client
        .patch(format!("{base}/bigquery/v2/projects/test-proj/datasets/d3"))
        .header("If-Match", &e1)
        .json(&json!({ "description": "overwrite" }))
        .send()
        .await?;
    assert_eq!(stale.status(), StatusCode::PRECONDITION_FAILED);
    assert_eq!(
        get_dataset(&client, &base, "d3").await?["description"],
        json!("via-sql")
    );
    Ok(())
}
