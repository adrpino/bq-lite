use bq_lite_server::repl::{run_exec_with_options, ExecOptions, OutputFormat};
use bq_lite_server::{build_router, ServerState};
use reqwest::StatusCode;
use serde_json::{json, Value};
use tokio::net::TcpListener;

async fn spawn(state: ServerState) -> Result<String, Box<dyn std::error::Error>> {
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
    sql: &str,
) -> Result<(StatusCode, Value), Box<dyn std::error::Error>> {
    let resp = client
        .post(format!("{base}/bigquery/v2/projects/local/queries"))
        .json(&json!({
            "query": sql,
            "useLegacySql": false
        }))
        .send()
        .await?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    Ok((status, body))
}

#[tokio::test]
async fn server_bqutil_opt_in_and_reset() -> Result<(), Box<dyn std::error::Error>> {
    let client = reqwest::Client::new();

    // Flag off: bqutil.fn.* is unavailable.
    let base_off = spawn(ServerState::new("local")).await?;
    let (status, _) = post_query(
        &client,
        &base_off,
        "SELECT bqutil.fn.url_parse('https://example.com/a', 'HOST')",
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);

    // Flag on: SQL and JS bqutil.fn.* UDFs work over REST, including after reset().
    let state = ServerState::new("local").with_bqutil(true)?;
    let base_on = spawn(state.clone()).await?;
    let (status, body) = post_query(
        &client,
        &base_on,
        "SELECT bqutil.fn.url_parse('https://example.com/a', 'HOST') AS host",
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["rows"][0]["f"][0]["v"], "example.com");

    let (status, body) = post_query(
        &client,
        &base_on,
        r#"SELECT bqutil.fn.json_extract_keys('{"x":1,"y":2}') AS ks"#,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["rows"][0]["f"][0]["v"][0]["v"], "x");
    assert_eq!(body["rows"][0]["f"][0]["v"][1]["v"], "y");

    state.reset();
    let (status, body) = post_query(
        &client,
        &base_on,
        "SELECT bqutil.fn.url_parse('https://after-reset.test/p', 'HOST') AS host",
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["rows"][0]["f"][0]["v"], "after-reset.test");
    Ok(())
}

#[tokio::test]
async fn server_data_dir_does_not_persist_bqutil() -> Result<(), Box<dyn std::error::Error>> {
    let client = reqwest::Client::new();
    let dir = tempfile::tempdir()?;
    {
        let state =
            ServerState::with_data_dir("local", dir.path().to_path_buf())?.with_bqutil(true)?;
        state.engine.write().exec("CREATE SCHEMA persisted")?;
        state.persist_if_enabled();
    }

    // Reopen same data_dir WITHOUT --with-bqutil: user dataset exists, bqutil does not.
    let state_off = ServerState::with_data_dir("local", dir.path().to_path_buf())?;
    assert!(state_off
        .engine
        .read()
        .catalog()
        .get_dataset("local", "persisted")
        .is_ok());
    assert!(state_off
        .engine
        .read()
        .catalog()
        .get_project("bqutil")
        .is_none());
    let base_off = spawn(state_off).await?;
    let (status, _) = post_query(
        &client,
        &base_off,
        "SELECT bqutil.fn.url_parse('https://example.com/a', 'HOST')",
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    Ok(())
}

#[test]
fn exec_subcommand_supports_with_bqutil() -> Result<(), Box<dyn std::error::Error>> {
    let mut out = Vec::new();
    run_exec_with_options(
        "local",
        None,
        "SELECT bqutil.fn.url_parse('https://example.com/p', 'HOST') AS host",
        OutputFormat::Json,
        ExecOptions { with_bqutil: true },
        &mut out,
    )?;
    let json: Value = serde_json::from_slice(&out)?;
    assert_eq!(json[0]["host"], "example.com");
    Ok(())
}
