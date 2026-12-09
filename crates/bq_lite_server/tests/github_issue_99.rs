//! Regression tests for GitHub issue #99:
//! Media uploads over 2 MiB (multipart and resumable, including chunked `Content-Range` PUTs)
//! must succeed up to the configured `max_upload_bytes` limit, and reject payloads over that limit
//! with HTTP 413.

use std::fmt::Write as _;

use bq_lite_server::{build_router, ServerState};
use reqwest::header::{CONTENT_RANGE, CONTENT_TYPE, LOCATION, RANGE};
use reqwest::StatusCode;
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

async fn count_table(
    client: &reqwest::Client,
    base: &str,
    table: &str,
) -> Result<usize, Box<dyn std::error::Error>> {
    let body = run_query(client, base, &format!("SELECT COUNT(*) FROM ds.{table}")).await?;
    let raw = body
        .get("rows")
        .and_then(|r| r.get(0))
        .and_then(|r| r.get("f"))
        .and_then(|f| f.get(0))
        .and_then(|c| c.get("v"))
        .and_then(Value::as_str)
        .ok_or("missing count cell")?;
    Ok(raw.parse()?)
}

fn load_meta(table: &str) -> Value {
    json!({
        "configuration": {
            "load": {
                "destinationTable": {
                    "projectId": "local",
                    "datasetId": "ds",
                    "tableId": table
                },
                "sourceFormat": "CSV",
                "schema": {
                    "fields": [
                        { "name": "id", "type": "INT64" },
                        { "name": "s", "type": "STRING" }
                    ]
                }
            }
        }
    })
}

fn generate_csv(rows: usize) -> Vec<u8> {
    let mut out = String::with_capacity(rows * 20);
    for i in 0..rows {
        let _ = writeln!(out, "{i},row-value-{i}");
    }
    out.into_bytes()
}

#[tokio::test]
async fn multipart_and_resumable_uploads_over_2mb_succeed() -> Result<(), Box<dyn std::error::Error>>
{
    let base = spawn_server(ServerState::new("local")).await?;
    let client = reqwest::Client::new();
    run_query(&client, &base, "CREATE SCHEMA ds").await?;

    // ~2.4 MiB CSV (well over Axum's default 2 MiB limit).
    let row_count = 135_000_usize;
    let csv = generate_csv(row_count);
    assert!(csv.len() > 2 * 1024 * 1024);

    // 1. Multipart upload > 2 MiB.
    let meta_str = serde_json::to_string(&load_meta("multi_big"))?;
    let mut mp_body = Vec::with_capacity(csv.len() + 512);
    mp_body.extend_from_slice(b"--BOUND\r\nContent-Type: application/json\r\n\r\n");
    mp_body.extend_from_slice(meta_str.as_bytes());
    mp_body.extend_from_slice(b"\r\n--BOUND\r\nContent-Type: text/csv\r\n\r\n");
    mp_body.extend_from_slice(&csv);
    mp_body.extend_from_slice(b"\r\n--BOUND--\r\n");

    let mp_resp = client
        .post(format!(
            "{base}/upload/bigquery/v2/projects/local/jobs?uploadType=multipart"
        ))
        .header(CONTENT_TYPE, "multipart/related; boundary=BOUND")
        .body(mp_body)
        .send()
        .await?;
    assert_eq!(mp_resp.status(), StatusCode::OK);
    assert_eq!(count_table(&client, &base, "multi_big").await?, row_count);

    // 2. Single-PUT resumable upload > 2 MiB.
    let init_resp = client
        .post(format!(
            "{base}/upload/bigquery/v2/projects/local/jobs?uploadType=resumable"
        ))
        .json(&load_meta("resumable_big"))
        .send()
        .await?;
    assert_eq!(init_resp.status(), StatusCode::OK);
    let loc = init_resp
        .headers()
        .get(LOCATION)
        .ok_or("missing Location header")?
        .to_str()?
        .to_owned();

    let put_resp = client
        .put(&loc)
        .header(CONTENT_TYPE, "text/csv")
        .body(csv)
        .send()
        .await?;
    assert_eq!(put_resp.status(), StatusCode::OK);
    assert_eq!(
        count_table(&client, &base, "resumable_big").await?,
        row_count
    );
    Ok(())
}

#[tokio::test]
async fn chunked_resumable_upload_honors_content_range_and_308(
) -> Result<(), Box<dyn std::error::Error>> {
    let base = spawn_server(ServerState::new("local")).await?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    run_query(&client, &base, "CREATE SCHEMA ds").await?;

    let row_count = 300_usize;
    let csv = generate_csv(row_count);
    let total = csv.len();
    let split1 = total / 3;
    let split2 = (total * 2) / 3;

    let init_resp = client
        .post(format!(
            "{base}/upload/bigquery/v2/projects/local/jobs?uploadType=resumable"
        ))
        .json(&load_meta("chunked"))
        .send()
        .await?;
    let loc = init_resp
        .headers()
        .get(LOCATION)
        .ok_or("missing Location header")?
        .to_str()?
        .to_owned();

    // Chunk 1 -> 308 Resume Incomplete
    let c1 = csv.get(..split1).ok_or("bad split1")?.to_vec();
    let r1 = client
        .put(&loc)
        .header(CONTENT_RANGE, format!("bytes 0-{}/{total}", split1 - 1))
        .body(c1)
        .send()
        .await?;
    assert_eq!(r1.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        r1.headers().get(RANGE).and_then(|v| v.to_str().ok()),
        Some(format!("bytes=0-{}", split1 - 1).as_str())
    );

    // Status probe -> 308 with current Range
    let probe = client
        .put(&loc)
        .header(CONTENT_RANGE, "bytes */*")
        .send()
        .await?;
    assert_eq!(probe.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        probe.headers().get(RANGE).and_then(|v| v.to_str().ok()),
        Some(format!("bytes=0-{}", split1 - 1).as_str())
    );

    // Chunk 2 (unknown total '*') -> 308
    let c2 = csv.get(split1..split2).ok_or("bad split2")?.to_vec();
    let r2 = client
        .put(&loc)
        .header(CONTENT_RANGE, format!("bytes {split1}-{}/*", split2 - 1))
        .body(c2)
        .send()
        .await?;
    assert_eq!(r2.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(
        r2.headers().get(RANGE).and_then(|v| v.to_str().ok()),
        Some(format!("bytes=0-{}", split2 - 1).as_str())
    );

    // Final chunk -> 200 OK
    let c3 = csv.get(split2..).ok_or("bad split3")?.to_vec();
    let r3 = client
        .put(&loc)
        .header(
            CONTENT_RANGE,
            format!("bytes {split2}-{}/{total}", total - 1),
        )
        .body(c3)
        .send()
        .await?;
    assert_eq!(r3.status(), StatusCode::OK);
    assert_eq!(count_table(&client, &base, "chunked").await?, row_count);
    Ok(())
}

#[tokio::test]
async fn upload_exceeding_configured_limit_returns_413() -> Result<(), Box<dyn std::error::Error>> {
    let base = spawn_server(ServerState::new("local").with_max_upload_bytes(1024)).await?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    run_query(&client, &base, "CREATE SCHEMA ds").await?;

    let init_resp = client
        .post(format!(
            "{base}/upload/bigquery/v2/projects/local/jobs?uploadType=resumable"
        ))
        .json(&load_meta("too_big"))
        .send()
        .await?;
    let loc = init_resp
        .headers()
        .get(LOCATION)
        .ok_or("missing Location header")?
        .to_str()?
        .to_owned();

    // Single PUT over 1024 bytes -> 413 from Axum DefaultBodyLimit.
    let big_resp = client.put(&loc).body(vec![b'a'; 2048]).send().await?;
    assert_eq!(big_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Two 600-byte chunks (cumulative 1200 > 1024) -> second chunk returns 413.
    let r1 = client
        .put(&loc)
        .header(CONTENT_RANGE, "bytes 0-599/1200")
        .body(vec![b'a'; 600])
        .send()
        .await?;
    assert_eq!(r1.status(), StatusCode::PERMANENT_REDIRECT);

    let r2 = client
        .put(&loc)
        .header(CONTENT_RANGE, "bytes 600-1199/1200")
        .body(vec![b'a'; 600])
        .send()
        .await?;
    assert_eq!(r2.status(), StatusCode::PAYLOAD_TOO_LARGE);
    Ok(())
}
