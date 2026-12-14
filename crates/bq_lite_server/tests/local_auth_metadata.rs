use bq_lite_server::{build_router, ServerState};
use reqwest::StatusCode;
use serde_json::{json, Value as JsonValue};
use tokio::net::TcpListener;

async fn spawn_test_server(project: &str) -> std::io::Result<String> {
    let state = ServerState::new(project);
    let app = build_router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(format!("http://{addr}"))
}

async fn get_meta_text(client: &reqwest::Client, url: &str) -> Result<String, reqwest::Error> {
    let resp = client
        .get(url)
        .header("Metadata-Flavor", "Google")
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("metadata-flavor")
            .and_then(|v| v.to_str().ok()),
        Some("Google")
    );
    resp.text().await
}

async fn get_meta_json(client: &reqwest::Client, url: &str) -> Result<JsonValue, reqwest::Error> {
    let resp = client
        .get(url)
        .header("Metadata-Flavor", "Google")
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("metadata-flavor")
            .and_then(|v| v.to_str().ok()),
        Some("Google")
    );
    resp.json().await
}

async fn run_query(
    client: &reqwest::Client,
    base: &str,
    auth: &str,
    body: JsonValue,
) -> Result<JsonValue, reqwest::Error> {
    let resp = client
        .post(format!("{base}/bigquery/v2/projects/local/queries"))
        .header("Authorization", auth)
        .json(&body)
        .send()
        .await?;
    assert_eq!(resp.status(), StatusCode::OK);
    resp.json().await
}

#[tokio::test]
async fn gce_metadata_endpoints_serve_google_flavor_and_project_info() {
    let base = spawn_test_server("my-local-proj").await.unwrap();
    let client = reqwest::Client::new();

    // Liveness / flavor probe used by google-auth when GCE_METADATA_HOST is set.
    let root = client.get(format!("{base}/")).send().await.unwrap();
    assert_eq!(root.status(), StatusCode::OK);
    assert_eq!(root.headers().get("metadata-flavor").unwrap(), "Google");
    assert_eq!(root.text().await.unwrap(), "computeMetadata/\n");

    let v1 = get_meta_text(&client, &format!("{base}/computeMetadata/v1/"))
        .await
        .unwrap();
    assert!(v1.contains("project/"));

    let proj = get_meta_text(
        &client,
        &format!("{base}/computeMetadata/v1/project/project-id"),
    )
    .await
    .unwrap();
    assert_eq!(proj, "my-local-proj");

    let num_proj = get_meta_text(
        &client,
        &format!("{base}/computeMetadata/v1/project/numeric-project-id"),
    )
    .await
    .unwrap();
    assert_ne!(num_proj, "");

    let universe = get_meta_text(
        &client,
        &format!("{base}/computeMetadata/v1/universe/universe-domain"),
    )
    .await
    .unwrap();
    assert_eq!(universe, "googleapis.com");

    let zone = get_meta_text(&client, &format!("{base}/computeMetadata/v1/instance/zone"))
        .await
        .unwrap();
    assert!(zone.contains("/zones/"));
}

#[tokio::test]
async fn gce_metadata_service_account_info_endpoints() {
    let base = spawn_test_server("dbt-dev").await.unwrap();
    let client = reqwest::Client::new();
    let sa_base = format!("{base}/computeMetadata/v1/instance/service-accounts");

    assert_eq!(
        get_meta_text(&client, &format!("{sa_base}/"))
            .await
            .unwrap(),
        "default/\n"
    );

    let idx_json = get_meta_json(&client, &format!("{sa_base}/?recursive=true"))
        .await
        .unwrap();
    assert_eq!(
        idx_json["default"]["email"],
        "bq-lite@dbt-dev.iam.gserviceaccount.com"
    );

    let info = get_meta_text(&client, &format!("{sa_base}/default/"))
        .await
        .unwrap();
    assert!(info.contains("token\n"));

    let info_rec = get_meta_json(&client, &format!("{sa_base}/default/?recursive=true"))
        .await
        .unwrap();
    assert_eq!(info_rec["email"], "bq-lite@dbt-dev.iam.gserviceaccount.com");
    assert_eq!(info_rec["aliases"], json!(["default"]));

    assert_eq!(
        get_meta_text(&client, &format!("{sa_base}/default/email"))
            .await
            .unwrap(),
        "bq-lite@dbt-dev.iam.gserviceaccount.com"
    );
    assert!(get_meta_text(&client, &format!("{sa_base}/default/scopes"))
        .await
        .unwrap()
        .contains("https://www.googleapis.com/auth/bigquery"));
    assert_eq!(
        get_meta_text(&client, &format!("{sa_base}/default/aliases"))
            .await
            .unwrap(),
        "default\n"
    );
}

#[tokio::test]
async fn gce_metadata_and_oauth_token_endpoints() {
    let base = spawn_test_server("dbt-dev").await.unwrap();
    let client = reqwest::Client::new();

    for account in ["default", "bq-lite@dbt-dev.iam.gserviceaccount.com"] {
        let tok = get_meta_json(
            &client,
            &format!("{base}/computeMetadata/v1/instance/service-accounts/{account}/token"),
        )
        .await
        .unwrap();
        assert_eq!(tok["token_type"], "Bearer");
        assert!(tok["access_token"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(tok["expires_in"].as_i64().is_some_and(|n| n > 0));
    }

    for path in ["/token", "/oauth2/v4/token"] {
        let tok: JsonValue = client
            .post(format!("{base}{path}"))
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", "bq-lite-local-refresh-token"),
            ])
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(tok["token_type"], "Bearer");
        assert!(tok["access_token"].as_str().is_some_and(|s| !s.is_empty()));
    }
}

#[tokio::test]
async fn dbt_bigquery_style_zero_credential_end_to_end_workflow() {
    let base = spawn_test_server("local").await.unwrap();
    let client = reqwest::Client::new();

    // 1. Acquire bearer token via GCE Metadata Server.
    let tok = get_meta_json(
        &client,
        &format!("{base}/computeMetadata/v1/instance/service-accounts/default/token"),
    )
    .await
    .unwrap();
    let auth = format!("Bearer {}", tok["access_token"].as_str().unwrap());

    // 2. Create dataset.
    let create_ds = client
        .post(format!("{base}/bigquery/v2/projects/local/datasets"))
        .header("Authorization", &auth)
        .json(&json!({
            "datasetReference": { "datasetId": "dbt_analytics" },
            "location": "US"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create_ds.status(), StatusCode::OK);

    // 3. Dry-run query.
    let dry_run = run_query(
        &client,
        &base,
        &auth,
        json!({ "query": "SELECT 1 AS id, 'seed' AS label", "useLegacySql": false, "dryRun": true }),
    )
    .await
    .unwrap();
    assert_eq!(dry_run["jobComplete"], true);

    // 4. Materialize table.
    let ct = run_query(
        &client,
        &base,
        &auth,
        json!({
            "query": "CREATE OR REPLACE TABLE `local.dbt_analytics.orders` AS SELECT 1 AS id, 100 AS amount UNION ALL SELECT 2, 200",
            "useLegacySql": false
        }),
    )
    .await
    .unwrap();
    assert_eq!(ct["jobComplete"], true);

    // 5. Introspect via INFORMATION_SCHEMA.TABLES.
    let info = run_query(
        &client,
        &base,
        &auth,
        json!({
            "query": "SELECT table_name, table_type FROM `local.dbt_analytics.INFORMATION_SCHEMA.TABLES` WHERE table_name = 'orders'",
            "useLegacySql": false
        }),
    )
    .await
    .unwrap();
    assert_eq!(info["totalRows"], "1");
    assert_eq!(info["rows"][0]["f"][0]["v"], "orders");

    // 6. Incremental MERGE and verify.
    let merge = run_query(
        &client,
        &base,
        &auth,
        json!({
            "query": "MERGE `local.dbt_analytics.orders` T USING (SELECT 2 AS id, 250 AS amount UNION ALL SELECT 3, 300) S ON T.id = S.id WHEN MATCHED THEN UPDATE SET amount = S.amount WHEN NOT MATCHED THEN INSERT (id, amount) VALUES (S.id, S.amount)",
            "useLegacySql": false
        }),
    )
    .await
    .unwrap();
    assert_eq!(merge["jobComplete"], true);

    let verify = run_query(
        &client,
        &base,
        &auth,
        json!({
            "query": "SELECT COUNT(*) AS cnt, SUM(amount) AS total FROM `local.dbt_analytics.orders`",
            "useLegacySql": false
        }),
    )
    .await
    .unwrap();
    assert_eq!(verify["rows"][0]["f"][0]["v"], "3");
    assert_eq!(verify["rows"][0]["f"][1]["v"], "650");
}

#[tokio::test]
async fn discovery_document_points_bq_cli_at_this_server() {
    let base = spawn_test_server("local").await.unwrap();
    let client = reqwest::Client::new();
    let authority = base.trim_start_matches("http://");

    for path in [
        "/$discovery/rest?version=v2",
        "/discovery/v1/apis/bigquery/v2/rest",
    ] {
        let resp = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        let doc: JsonValue = resp.json().await.unwrap();
        assert_eq!(doc["name"], "bigquery", "{path}");
        assert_eq!(doc["version"], "v2", "{path}");
        assert_eq!(doc["rootUrl"], format!("http://{authority}/"), "{path}");
        assert_eq!(
            doc["baseUrl"],
            format!("http://{authority}/bigquery/v2/"),
            "{path}"
        );
        assert_eq!(
            doc["resources"]["jobs"]["methods"]["query"]["path"], "projects/{+projectId}/queries",
            "{path}"
        );
    }
}
