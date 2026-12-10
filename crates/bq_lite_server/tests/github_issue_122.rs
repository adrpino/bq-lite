//! Regression tests for GitHub issue #122:
//! `BigQuery` receives an empty `ARRAY` query parameter (`{}` or `{"arrayValues": []}`),
//! including array fields inside `STRUCT` parameters, as `NULL`.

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

async fn run_query(
    client: &reqwest::Client,
    base: &str,
    body: JsonValue,
) -> Result<JsonValue, Box<dyn std::error::Error>> {
    let resp = client
        .post(format!("{base}/bigquery/v2/projects/test-proj/queries"))
        .json(&body)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    Ok(resp.json().await?)
}

#[tokio::test]
async fn issue_122_empty_array_query_param_is_null() -> Result<(), Box<dyn std::error::Error>> {
    let base = spawn_server().await?;
    let client = reqwest::Client::new();

    for param_value in [json!({}), json!({ "arrayValues": [] })] {
        let resp = run_query(
            &client,
            &base,
            json!({
                "query": "SELECT ARRAY_LENGTH(@ids) AS length, @ids IS NULL AS is_null",
                "useLegacySql": false,
                "queryParameters": [{
                    "name": "ids",
                    "parameterType": { "type": "ARRAY", "arrayType": { "type": "STRING" } },
                    "parameterValue": param_value
                }]
            }),
        )
        .await?;

        assert_eq!(resp["rows"][0]["f"][0]["v"], JsonValue::Null);
        assert_eq!(resp["rows"][0]["f"][1]["v"], "true");
    }

    // Non-empty ARRAY parameter still decodes normally.
    let non_empty = run_query(
        &client,
        &base,
        json!({
            "query": "SELECT ARRAY_LENGTH(@ids) AS length, @ids IS NULL AS is_null",
            "useLegacySql": false,
            "queryParameters": [{
                "name": "ids",
                "parameterType": { "type": "ARRAY", "arrayType": { "type": "STRING" } },
                "parameterValue": { "arrayValues": [{ "value": "a" }, { "value": "b" }] }
            }]
        }),
    )
    .await?;
    assert_eq!(non_empty["rows"][0]["f"][0]["v"], "2");
    assert_eq!(non_empty["rows"][0]["f"][1]["v"], "false");

    Ok(())
}

#[tokio::test]
async fn issue_122_empty_array_filter_drops_rows_and_unnest_is_empty(
) -> Result<(), Box<dyn std::error::Error>> {
    let base = spawn_server().await?;
    let client = reqwest::Client::new();

    for param_value in [json!({}), json!({ "arrayValues": [] })] {
        // Filter pattern from #122: ARRAY_LENGTH(@ids) = 0 OR x IN UNNEST(@ids) drops every row.
        let filtered = run_query(
            &client,
            &base,
            json!({
                "query": "SELECT x FROM UNNEST(['a', 'b']) AS x WHERE ARRAY_LENGTH(@ids) = 0 OR x IN UNNEST(@ids)",
                "useLegacySql": false,
                "queryParameters": [{
                    "name": "ids",
                    "parameterType": { "type": "ARRAY", "arrayType": { "type": "STRING" } },
                    "parameterValue": param_value.clone()
                }]
            }),
        )
        .await?;
        assert_eq!(filtered["totalRows"], "0");

        // Direct UNNEST(@ids) over NULL array yields 0 rows without error.
        let unnested = run_query(
            &client,
            &base,
            json!({
                "query": "SELECT x FROM UNNEST(@ids) AS x",
                "useLegacySql": false,
                "queryParameters": [{
                    "name": "ids",
                    "parameterType": { "type": "ARRAY", "arrayType": { "type": "STRING" } },
                    "parameterValue": param_value
                }]
            }),
        )
        .await?;
        assert_eq!(unnested["totalRows"], "0");
    }

    Ok(())
}

#[tokio::test]
async fn issue_122_empty_array_inside_struct_param_is_null(
) -> Result<(), Box<dyn std::error::Error>> {
    let base = spawn_server().await?;
    let client = reqwest::Client::new();

    let resp = run_query(
        &client,
        &base,
        json!({
            "query": "SELECT item.name, ARRAY_LENGTH(item.tags) AS len, item.tags IS NULL AS is_null FROM UNNEST(@items) AS item ORDER BY item.name",
            "useLegacySql": false,
            "queryParameters": [{
                "name": "items",
                "parameterType": {
                    "type": "ARRAY",
                    "arrayType": {
                        "type": "STRUCT",
                        "structTypes": [
                            { "name": "name", "type": { "type": "STRING" } },
                            { "name": "tags", "type": { "type": "ARRAY", "arrayType": { "type": "STRING" } } }
                        ]
                    }
                },
                "parameterValue": {
                    "arrayValues": [
                        { "structValues": { "name": { "value": "a_empty_obj" }, "tags": {} } },
                        { "structValues": { "name": { "value": "b_empty_arr" }, "tags": { "arrayValues": [] } } },
                        { "structValues": { "name": { "value": "c_omitted" } } },
                        { "structValues": { "name": { "value": "d_non_empty" }, "tags": { "arrayValues": [{ "value": "t1" }] } } }
                    ]
                }
            }]
        }),
    )
    .await?;

    let rows = resp["rows"].as_array().ok_or("missing rows")?;
    assert_eq!(rows.len(), 4);

    for (idx, expected_name) in ["a_empty_obj", "b_empty_arr", "c_omitted"]
        .into_iter()
        .enumerate()
    {
        assert_eq!(rows[idx]["f"][0]["v"], expected_name);
        assert_eq!(rows[idx]["f"][1]["v"], JsonValue::Null);
        assert_eq!(rows[idx]["f"][2]["v"], "true");
    }

    assert_eq!(rows[3]["f"][0]["v"], "d_non_empty");
    assert_eq!(rows[3]["f"][1]["v"], "1");
    assert_eq!(rows[3]["f"][2]["v"], "false");

    Ok(())
}

#[tokio::test]
async fn issue_122_jobs_insert_and_positional_empty_array_param(
) -> Result<(), Box<dyn std::error::Error>> {
    let base = spawn_server().await?;
    let client = reqwest::Client::new();

    // Positional parameter `?` with empty array.
    let pos_resp = run_query(
        &client,
        &base,
        json!({
            "query": "SELECT ARRAY_LENGTH(?) AS length, ? IS NULL AS is_null",
            "useLegacySql": false,
            "parameterMode": "POSITIONAL",
            "queryParameters": [
                {
                    "parameterType": { "type": "ARRAY", "arrayType": { "type": "STRING" } },
                    "parameterValue": { "arrayValues": [] }
                },
                {
                    "parameterType": { "type": "ARRAY", "arrayType": { "type": "STRING" } },
                    "parameterValue": {}
                }
            ]
        }),
    )
    .await?;
    assert_eq!(pos_resp["rows"][0]["f"][0]["v"], JsonValue::Null);
    assert_eq!(pos_resp["rows"][0]["f"][1]["v"], "true");

    // jobs.insert path also uses parse_query_params.
    let insert_resp = client
        .post(format!("{base}/bigquery/v2/projects/test-proj/jobs"))
        .json(&json!({
            "configuration": {
                "query": {
                    "query": "SELECT ARRAY_LENGTH(@ids) AS length, @ids IS NULL AS is_null",
                    "useLegacySql": false,
                    "queryParameters": [{
                        "name": "ids",
                        "parameterType": { "type": "ARRAY", "arrayType": { "type": "STRING" } },
                        "parameterValue": {}
                    }]
                }
            }
        }))
        .send()
        .await?;
    assert_eq!(insert_resp.status(), StatusCode::OK);
    let job: JsonValue = insert_resp.json().await?;
    let job_id = job["jobReference"]["jobId"]
        .as_str()
        .ok_or("missing jobId")?;

    let results: JsonValue = client
        .get(format!(
            "{base}/bigquery/v2/projects/test-proj/queries/{job_id}"
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(results["rows"][0]["f"][0]["v"], JsonValue::Null);
    assert_eq!(results["rows"][0]["f"][1]["v"], "true");

    Ok(())
}
