//! Regression tests for GitHub issue #151:
//! `INTERVAL` query parameters were falling through to `STRING` in `parse_param_type`.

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

async fn post_query(
    client: &reqwest::Client,
    base: &str,
    body: JsonValue,
) -> Result<(StatusCode, JsonValue), Box<dyn std::error::Error>> {
    let resp = client
        .post(format!("{base}/bigquery/v2/projects/test-proj/queries"))
        .json(&body)
        .send()
        .await?;
    let status = resp.status();
    Ok((status, resp.json().await?))
}

#[tokio::test]
async fn issue_151_interval_query_param_typed_and_arithmetic(
) -> Result<(), Box<dyn std::error::Error>> {
    let base = spawn_server().await?;
    let client = reqwest::Client::new();

    let (status, resp) = post_query(
        &client,
        &base,
        json!({
            "query": "SELECT @gap AS gap",
            "useLegacySql": false,
            "queryParameters": [{
                "name": "gap",
                "parameterType": { "type": "INTERVAL" },
                "parameterValue": { "value": "0-0 30 0:0:0" }
            }]
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["schema"]["fields"][0]["type"], "INTERVAL");
    assert_eq!(resp["rows"][0]["f"][0]["v"], "0-0 30 0:0:0");

    let (status, resp) = post_query(
        &client,
        &base,
        json!({
            "query": "SELECT DATE_ADD(DATE '2026-01-01', INTERVAL 1 DAY) + @gap AS d",
            "useLegacySql": false,
            "queryParameters": [{
                "name": "gap",
                "parameterType": { "type": "INTERVAL" },
                "parameterValue": { "value": "0-0 30 0:0:0" }
            }]
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["schema"]["fields"][0]["type"], "DATETIME");
    assert_eq!(resp["rows"][0]["f"][0]["v"], "2026-02-01T00:00:00.000000");

    Ok(())
}

#[tokio::test]
async fn issue_151_interval_query_param_null_invalid_and_array(
) -> Result<(), Box<dyn std::error::Error>> {
    let base = spawn_server().await?;
    let client = reqwest::Client::new();

    let (status, null_resp) = post_query(
        &client,
        &base,
        json!({
            "query": "SELECT @gap AS gap",
            "useLegacySql": false,
            "queryParameters": [{
                "name": "gap",
                "parameterType": { "type": "INTERVAL" },
                "parameterValue": { "value": null }
            }]
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{null_resp}");
    assert_eq!(null_resp["rows"][0]["f"][0]["v"], JsonValue::Null);

    let (status, bad_resp) = post_query(
        &client,
        &base,
        json!({
            "query": "SELECT @gap AS gap",
            "useLegacySql": false,
            "queryParameters": [{
                "name": "gap",
                "parameterType": { "type": "INTERVAL" },
                "parameterValue": { "value": "not-an-interval" }
            }]
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_resp}");

    let (status, arr_resp) = post_query(
        &client,
        &base,
        json!({
            "query": "SELECT @gaps AS gaps",
            "useLegacySql": false,
            "queryParameters": [{
                "name": "gaps",
                "parameterType": { "type": "ARRAY", "arrayType": { "type": "INTERVAL" } },
                "parameterValue": { "arrayValues": [{ "value": "1-0 0 0:0:0" }, { "value": "0-0 2 3:4:5" }] }
            }]
        }),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{arr_resp}");
    assert_eq!(arr_resp["schema"]["fields"][0]["type"], "INTERVAL");
    assert_eq!(arr_resp["schema"]["fields"][0]["mode"], "REPEATED");
    assert_eq!(
        arr_resp["rows"][0]["f"][0]["v"],
        json!([{ "v": "1-0 0 0:0:0" }, { "v": "0-0 2 3:4:5" }])
    );

    Ok(())
}
