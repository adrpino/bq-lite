use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use bq_lite_core::ast::ExportDataStmt;
use bq_lite_core::io::export::{
    parse_field_delimiter, serialize_export, CsvExportOptions, ExportCompression, ExportFormat,
};
use bq_lite_core::io::uri::{default_gcs_base_dir, resolve_safe_uri_path};
use bq_lite_core::{BqError, BqResult, BqValue, QueryResult};
use chrono::Utc;
use serde_json::{json, Value as JsonValue};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::state::{ExtractJobStats, JobRecord, JobStatus, ServerState};

use super::jobs_dest::{parse_table_ref, write_rows_with_dispositions};
use super::load_arrow::decode_load_payload;

const GCS_EMU_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_GCS_RESPONSE_BYTES: u64 = 256 * 1024 * 1024;

struct GcsHttpResponse {
    status: u16,
    body: Vec<u8>,
}

pub(super) fn resolve_uri_path(state: &ServerState, uri: &str) -> BqResult<PathBuf> {
    let base = state
        .data_dir
        .as_ref()
        .map_or_else(default_gcs_base_dir, |d| d.join("gcs"));
    resolve_safe_uri_path(uri, &base, state.allow_local_file_uris)
}

fn has_control_or_space(s: &str) -> bool {
    s.bytes()
        .any(|b| b <= 0x20 || b == 0x7F || b == b'\r' || b == b'\n')
}

fn percent_encode_path_segment(input: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

async fn emulator_http_request(
    emu_host: &str,
    method: &str,
    path_and_query: &str,
    body: Option<&[u8]>,
) -> BqResult<GcsHttpResponse> {
    if has_control_or_space(method) || has_control_or_space(path_and_query) {
        return Err(BqError::invalid_argument(
            "Invalid GCS emulator request path",
        ));
    }
    let trimmed = emu_host.trim().trim_end_matches('/');
    let host_and_prefix = if let Some(rest) = trimmed.strip_prefix("http://") {
        rest
    } else if trimmed.contains("://") {
        return Err(BqError::invalid_argument(format!(
            "Unsupported STORAGE_EMULATOR_HOST scheme: '{emu_host}' (expected http://)"
        )));
    } else {
        trimmed
    };
    let (authority, prefix) = match host_and_prefix.split_once('/') {
        Some((auth, p)) => (auth, format!("/{}", p.trim_matches('/'))),
        None => (host_and_prefix, String::new()),
    };
    if authority.is_empty() || has_control_or_space(authority) || has_control_or_space(&prefix) {
        return Err(BqError::invalid_argument(format!(
            "Invalid STORAGE_EMULATOR_HOST: '{emu_host}'"
        )));
    }
    let full_path = if prefix.is_empty() || prefix == "/" {
        path_and_query.to_owned()
    } else {
        format!("{prefix}{path_and_query}")
    };
    let raw = tokio::time::timeout(
        GCS_EMU_TIMEOUT,
        send_http_request(authority, method, &full_path, body),
    )
    .await
    .map_err(|_| BqError::internal(format!("GCS emulator request timed out ({emu_host})")))??;
    parse_http_response(&raw)
}

async fn send_http_request(
    authority: &str,
    method: &str,
    full_path: &str,
    body: Option<&[u8]>,
) -> BqResult<Vec<u8>> {
    let mut stream = TcpStream::connect(authority).await.map_err(|e| {
        BqError::internal(format!(
            "Failed to connect to GCS emulator '{authority}': {e}"
        ))
    })?;
    let payload = body.unwrap_or(&[]);
    let mut req =
        format!("{method} {full_path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n");
    if !payload.is_empty() || method == "POST" {
        use std::fmt::Write as _;
        let _ = write!(req, "Content-Length: {}\r\n", payload.len());
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| BqError::internal(format!("GCS emulator write failed: {e}")))?;
    if !payload.is_empty() {
        stream
            .write_all(payload)
            .await
            .map_err(|e| BqError::internal(format!("GCS emulator body write failed: {e}")))?;
    }

    let mut raw = Vec::new();
    stream
        .take(MAX_GCS_RESPONSE_BYTES.saturating_add(1))
        .read_to_end(&mut raw)
        .await
        .map_err(|e| BqError::internal(format!("GCS emulator read failed: {e}")))?;
    if u64::try_from(raw.len()).unwrap_or(u64::MAX) > MAX_GCS_RESPONSE_BYTES {
        return Err(BqError::internal(
            "GCS emulator response exceeded size limit",
        ));
    }
    Ok(raw)
}

fn parse_http_response(raw: &[u8]) -> BqResult<GcsHttpResponse> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| BqError::internal("Malformed HTTP response from GCS emulator"))?;
    let head = std::str::from_utf8(raw.get(..header_end).unwrap_or(&[]))
        .map_err(|_| BqError::internal("Non-UTF8 HTTP headers from GCS emulator"))?;
    let status_line = head
        .lines()
        .next()
        .ok_or_else(|| BqError::internal("Empty HTTP status line from GCS emulator"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| BqError::internal("Invalid HTTP status code from GCS emulator"))?;
    let body_bytes = raw.get(header_end + 4..).unwrap_or(&[]);
    let body = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked_body(body_bytes)
            .ok_or_else(|| BqError::internal("Malformed chunked body from GCS emulator"))?
    } else {
        body_bytes.to_vec()
    };
    Ok(GcsHttpResponse { status, body })
}

fn decode_chunked_body(mut bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let crlf = bytes.windows(2).position(|w| w == b"\r\n")?;
        let size_line = std::str::from_utf8(bytes.get(..crlf)?).ok()?;
        let hex_part = size_line.split(';').next()?.trim();
        let size = usize::from_str_radix(hex_part, 16).ok()?;
        bytes = bytes.get(crlf + 2..)?;
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(bytes.get(..size)?);
        bytes = bytes.get(size + 2..)?;
    }
}

fn split_gs_uri(uri: &str) -> BqResult<(&str, &str)> {
    let rel = uri
        .strip_prefix("gs://")
        .ok_or_else(|| BqError::invalid_argument(format!("Not a gs:// URI: '{uri}'")))?;
    let (bucket, obj) = rel
        .split_once('/')
        .ok_or_else(|| BqError::invalid_argument(format!("Invalid gs:// URI '{uri}'")))?;
    if bucket.is_empty() || obj.is_empty() {
        return Err(BqError::invalid_argument(format!(
            "Invalid gs:// URI '{uri}': bucket and object name must be non-empty"
        )));
    }
    Ok((bucket, obj))
}

fn gcs_http_err<T>(uri: &str, resp: &GcsHttpResponse) -> BqResult<T> {
    let body_snippet = String::from_utf8_lossy(&resp.body);
    let trimmed = body_snippet.trim();
    if resp.status == 404 {
        Err(BqError::not_found(format!(
            "Not found: '{uri}' (GCS HTTP 404: {trimmed})"
        )))
    } else if resp.status == 403 {
        Err(BqError::permission_denied(format!(
            "Access denied: '{uri}' (GCS HTTP 403: {trimmed})"
        )))
    } else {
        Err(BqError::internal(format!(
            "GCS request for '{uri}' failed with HTTP {}: {trimmed}",
            resp.status
        )))
    }
}

async fn read_uri_bytes(state: &ServerState, uri: &str) -> BqResult<Vec<u8>> {
    if uri.starts_with("gs://") {
        if let Some(ref emu_host) = state.storage_emulator_host {
            let (bucket, obj) = split_gs_uri(uri)?;
            let enc_bucket = percent_encode_path_segment(bucket);
            let enc_obj = percent_encode_path_segment(obj);
            let path = format!("/download/storage/v1/b/{enc_bucket}/o/{enc_obj}?alt=media");
            let resp = emulator_http_request(emu_host, "GET", &path, None).await?;
            if (200..300).contains(&resp.status) {
                return Ok(resp.body);
            }
            return gcs_http_err(uri, &resp);
        }
    }
    let path = resolve_uri_path(state, uri)?;
    std::fs::read(&path)
        .map_err(|e| BqError::not_found(format!("Failed to read sourceUri '{uri}': {e}")))
}

async fn write_uri_bytes(state: &ServerState, uri: &str, payload: &[u8]) -> BqResult<()> {
    if uri.starts_with("gs://") {
        let (bucket, obj) = split_gs_uri(uri)?;
        if let Some(ref emu_host) = state.storage_emulator_host {
            let enc_bucket = percent_encode_path_segment(bucket);
            let enc_obj = percent_encode_path_segment(obj);
            let path =
                format!("/upload/storage/v1/b/{enc_bucket}/o?uploadType=media&name={enc_obj}");
            let resp = emulator_http_request(emu_host, "POST", &path, Some(payload)).await?;
            if (200..300).contains(&resp.status) {
                return Ok(());
            }
            return gcs_http_err(uri, &resp);
        }
        if state.data_dir.is_none() {
            return Err(BqError::invalid_argument(format!(
                "Cannot export to '{uri}': STORAGE_EMULATOR_HOST is not configured \
                 (set STORAGE_EMULATOR_HOST for gs:// exports, or use file:// with --allow-local-files)"
            )));
        }
    }
    let path = resolve_uri_path(state, uri)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| BqError::internal(format!("Failed to create GCS dir: {e}")))?;
        }
    }
    std::fs::write(&path, payload)
        .map_err(|e| BqError::internal(format!("Failed to write extract file: {e}")))
}

async fn check_export_overwrite(
    state: &ServerState,
    uri_template: &str,
    overwrite: bool,
) -> BqResult<()> {
    if overwrite {
        return Ok(());
    }
    if uri_template.starts_with("gs://") {
        let (bucket, obj_pat) = split_gs_uri(uri_template)?;
        if let Some(ref emu_host) = state.storage_emulator_host {
            let (prefix, suffix) = obj_pat.split_once('*').unwrap_or((obj_pat, ""));
            let enc_bucket = percent_encode_path_segment(bucket);
            let enc_prefix = percent_encode_path_segment(prefix);
            let path = format!("/storage/v1/b/{enc_bucket}/o?prefix={enc_prefix}");
            let resp = emulator_http_request(emu_host, "GET", &path, None).await?;
            if !(200..300).contains(&resp.status) {
                return gcs_http_err(uri_template, &resp);
            }
            if let Ok(parsed) = serde_json::from_slice::<JsonValue>(&resp.body) {
                let exists = parsed
                    .get("items")
                    .and_then(JsonValue::as_array)
                    .is_some_and(|items| {
                        items.iter().any(|item| {
                            item.get("name")
                                .and_then(JsonValue::as_str)
                                .is_some_and(|n| n.starts_with(prefix) && n.ends_with(suffix))
                        })
                    });
                if exists {
                    return Err(BqError::already_exists(format!(
                        "Export destination '{uri_template}' already has matching files and overwrite is false"
                    )));
                }
            }
            return Ok(());
        }
        if state.data_dir.is_none() {
            return Err(BqError::invalid_argument(format!(
                "Cannot export to '{uri_template}': STORAGE_EMULATOR_HOST is not configured \
                 (set STORAGE_EMULATOR_HOST for gs:// exports, or use file:// with --allow-local-files)"
            )));
        }
    }
    let expanded = uri_template.replace('*', "000000000000");
    let path = resolve_uri_path(state, &expanded)?;
    if path.exists() {
        return Err(BqError::already_exists(format!(
            "Export destination '{uri_template}' already exists and overwrite is false"
        )));
    }
    Ok(())
}

pub(super) async fn execute_uri_load_job(
    state: &ServerState,
    project_id: &str,
    job_id: String,
    location: String,
    load_cfg: &JsonValue,
) -> BqResult<JobRecord> {
    let uris = load_cfg
        .get("sourceUris")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| BqError::invalid_argument("Load job requires sourceUris"))?;
    let dest = load_cfg
        .get("destinationTable")
        .ok_or_else(|| BqError::invalid_argument("Missing destinationTable"))?;
    let tref = parse_table_ref(dest, project_id)?;
    let format = load_cfg
        .get("sourceFormat")
        .and_then(JsonValue::as_str)
        .unwrap_or("CSV");
    let write_disp = load_cfg
        .get("writeDisposition")
        .and_then(JsonValue::as_str)
        .unwrap_or("WRITE_APPEND");
    let create_disp = load_cfg
        .get("createDisposition")
        .and_then(JsonValue::as_str)
        .unwrap_or("CREATE_IF_NEEDED");

    let mut payloads = Vec::with_capacity(uris.len());
    for u in uris {
        let uri_str = u
            .as_str()
            .ok_or_else(|| BqError::invalid_argument("sourceUris entries must be strings"))?;
        payloads.push(read_uri_bytes(state, uri_str).await?);
    }

    let mut eng = state.engine.write();
    let mut final_cols = Vec::new();
    let mut all_rows = Vec::new();
    for bytes in &payloads {
        let (cols, rows) = decode_load_payload(&eng, &tref, load_cfg, format, bytes)?;
        if final_cols.is_empty() {
            final_cols = cols;
        } else {
            super::jobs_dest::validate_matching_schema(&final_cols, &cols, "Load source")?;
        }
        all_rows.extend(rows);
    }
    let loaded_count = all_rows.len();
    write_rows_with_dispositions(
        &mut eng,
        &tref,
        &final_cols,
        all_rows,
        write_disp,
        create_disp,
    )?;
    drop(eng);
    state.persist_if_enabled();

    let now = Utc::now();
    Ok(JobRecord {
        job_id,
        project_id: project_id.to_owned(),
        location,
        state: JobStatus::Done,
        created_at: now,
        started_at: Some(now),
        ended_at: Some(now),
        result: Some(std::sync::Arc::new(QueryResult::empty())),
        error: None,
        total_bytes_processed: 0,
        query: None,
        configuration: Some(json!({ "load": load_cfg })),
        load_output_rows: Some(loaded_count),
        script_meta: crate::state::JobScriptMeta::default(),
        query_progress: None,
        extract_stats: None,
    })
}

fn parse_extract_uris(extract_cfg: &JsonValue) -> BqResult<Vec<String>> {
    if let Some(arr) = extract_cfg
        .get("destinationUris")
        .and_then(JsonValue::as_array)
    {
        let mut uris = Vec::with_capacity(arr.len());
        for entry in arr {
            let s = entry.as_str().ok_or_else(|| {
                BqError::invalid_argument("destinationUris entries must be strings")
            })?;
            uris.push(s.to_owned());
        }
        if !uris.is_empty() {
            return Ok(uris);
        }
    }
    if let Some(single) = extract_cfg
        .get("destinationUri")
        .and_then(JsonValue::as_str)
    {
        return Ok(vec![single.to_owned()]);
    }
    Err(BqError::invalid_argument(
        "Extract job requires destinationUris",
    ))
}

pub(super) async fn dry_run_uri_load_job(
    state: &ServerState,
    project_id: &str,
    job_id: String,
    location: String,
    load_cfg: &JsonValue,
) -> BqResult<JobRecord> {
    let uris = load_cfg
        .get("sourceUris")
        .and_then(JsonValue::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| BqError::invalid_argument("Load job requires non-empty sourceUris"))?;
    let dest = load_cfg
        .get("destinationTable")
        .ok_or_else(|| BqError::invalid_argument("Missing destinationTable"))?;
    let tref = parse_table_ref(dest, project_id)?;
    let format = load_cfg
        .get("sourceFormat")
        .and_then(JsonValue::as_str)
        .unwrap_or("CSV");
    let create_disp = load_cfg
        .get("createDisposition")
        .and_then(JsonValue::as_str)
        .unwrap_or("CREATE_IF_NEEDED");
    let mut payloads = Vec::with_capacity(uris.len());
    for u in uris {
        let uri_str = u
            .as_str()
            .ok_or_else(|| BqError::invalid_argument("sourceUris entries must be strings"))?;
        payloads.push(read_uri_bytes(state, uri_str).await?);
    }
    let eng = state.engine.read();
    let _ = eng.catalog().get_dataset(&tref.project, &tref.dataset)?;
    if create_disp.eq_ignore_ascii_case("CREATE_NEVER") {
        let _ = eng.catalog().get_writable_table(&tref)?;
    }
    let mut final_cols = Vec::new();
    for bytes in &payloads {
        let (cols, _) = decode_load_payload(&eng, &tref, load_cfg, format, bytes)?;
        if final_cols.is_empty() {
            final_cols = cols;
        } else {
            super::jobs_dest::validate_matching_schema(&final_cols, &cols, "Load source")?;
        }
    }
    drop(eng);
    let now = Utc::now();
    Ok(JobRecord {
        job_id,
        project_id: project_id.to_owned(),
        location,
        state: JobStatus::Done,
        created_at: now,
        started_at: Some(now),
        ended_at: Some(now),
        result: Some(std::sync::Arc::new(QueryResult::empty())),
        error: None,
        total_bytes_processed: 0,
        query: None,
        configuration: Some(serde_json::json!({ "load": load_cfg, "dryRun": true })),
        load_output_rows: None,
        script_meta: crate::state::JobScriptMeta::default(),
        query_progress: None,
        extract_stats: None,
    })
}

pub(super) fn dry_run_extract_job(
    state: &ServerState,
    project_id: &str,
    job_id: String,
    location: String,
    extract_cfg: &JsonValue,
) -> BqResult<JobRecord> {
    let src = extract_cfg
        .get("sourceTable")
        .ok_or_else(|| BqError::invalid_argument("Extract job missing sourceTable"))?;
    let tref = parse_table_ref(src, project_id)?;
    let _ = parse_extract_uris(extract_cfg)?;
    let format_raw = extract_cfg
        .get("destinationFormat")
        .and_then(JsonValue::as_str)
        .unwrap_or("CSV");
    let _ = ExportFormat::parse(format_raw, "Extract destinationFormat")?;
    if let Some(raw) = extract_cfg
        .get("fieldDelimiter")
        .and_then(JsonValue::as_str)
    {
        let _ = parse_field_delimiter(raw)?;
    }
    if let Some(raw) = extract_cfg.get("compression").and_then(JsonValue::as_str) {
        let _ = ExportCompression::parse(raw)?;
    }
    let eng = state.engine.read();
    let _ = eng.catalog().get_table(&tref)?;
    drop(eng);
    let now = Utc::now();
    Ok(JobRecord {
        job_id,
        project_id: project_id.to_owned(),
        location,
        state: JobStatus::Done,
        created_at: now,
        started_at: Some(now),
        ended_at: Some(now),
        result: Some(std::sync::Arc::new(QueryResult::empty())),
        error: None,
        total_bytes_processed: 0,
        query: None,
        configuration: Some(serde_json::json!({ "extract": extract_cfg, "dryRun": true })),
        load_output_rows: None,
        script_meta: crate::state::JobScriptMeta::default(),
        query_progress: None,
        extract_stats: None,
    })
}

pub(super) async fn execute_extract_job(
    state: &ServerState,
    project_id: &str,
    job_id: String,
    location: String,
    extract_cfg: &JsonValue,
) -> BqResult<JobRecord> {
    let src = extract_cfg
        .get("sourceTable")
        .ok_or_else(|| BqError::invalid_argument("Extract job missing sourceTable"))?;
    let tref = parse_table_ref(src, project_id)?;
    let dest_uris = parse_extract_uris(extract_cfg)?;
    let format_raw = extract_cfg
        .get("destinationFormat")
        .and_then(JsonValue::as_str)
        .unwrap_or("CSV");
    let format = ExportFormat::parse(format_raw, "Extract destinationFormat")?;
    let print_header = extract_cfg
        .get("printHeader")
        .and_then(JsonValue::as_bool)
        .unwrap_or(true);
    let field_delimiter = match extract_cfg
        .get("fieldDelimiter")
        .and_then(JsonValue::as_str)
    {
        Some(raw) => parse_field_delimiter(raw)?,
        None => b',',
    };
    let compression = match extract_cfg.get("compression").and_then(JsonValue::as_str) {
        Some(raw) => ExportCompression::parse(raw)?,
        None => ExportCompression::None,
    };
    let csv_opts = CsvExportOptions {
        print_header,
        field_delimiter,
    };

    let started = Utc::now();
    let outcome =
        run_extract_payload(state, &tref, &dest_uris, format, &csv_opts, compression).await;
    let ended = Utc::now();

    let (error, extract_stats) = match outcome {
        Ok(ex_stats) => (None, Some(ex_stats)),
        Err(err) => (Some(*err), None),
    };
    Ok(JobRecord {
        job_id,
        project_id: project_id.to_owned(),
        location,
        state: JobStatus::Done,
        created_at: started,
        started_at: Some(started),
        ended_at: Some(ended),
        result: Some(std::sync::Arc::new(QueryResult::empty())),
        error,
        total_bytes_processed: 0,
        query: None,
        configuration: Some(json!({ "extract": extract_cfg })),
        load_output_rows: None,
        script_meta: crate::state::JobScriptMeta::default(),
        query_progress: None,
        extract_stats,
    })
}

async fn run_extract_payload(
    state: &ServerState,
    tref: &bq_lite_core::catalog::TableRef,
    dest_uris: &[String],
    format: ExportFormat,
    csv_opts: &CsvExportOptions,
    compression: ExportCompression,
) -> BqResult<ExtractJobStats> {
    let (cols, rows) = {
        let eng = state.engine.read();
        let canonical = eng.catalog().canonical_table_ref(tref);
        let meta = eng.catalog().get_table(&canonical)?.clone();
        let rows = eng.storage().read_rows(&canonical);
        drop(eng);
        (meta.columns, rows)
    };
    let payload = serialize_export(&cols, &rows, format, csv_opts, compression)?;
    let input_bytes = u64::try_from(payload.len()).unwrap_or(u64::MAX);
    let mut file_counts = Vec::with_capacity(dest_uris.len());
    for dest_uri in dest_uris {
        let expanded = dest_uri.replace('*', "000000000000");
        write_uri_bytes(state, &expanded, &payload).await?;
        file_counts.push(1);
    }
    Ok(ExtractJobStats {
        destination_uri_file_counts: file_counts,
        input_bytes,
    })
}

pub(super) async fn execute_export_data_async(
    state: &ServerState,
    stmt: ExportDataStmt,
    default_ds: Option<String>,
    named: BTreeMap<String, BqValue>,
    pos: Vec<BqValue>,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> BqResult<(QueryResult, bool)> {
    let mut fork = state.engine.read().fork_isolated();
    let cancel_bg = cancel.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        fork.set_cancel_flag(cancel_bg);
        if default_ds.is_some() {
            fork.catalog_mut().set_default_dataset(default_ds);
        }
        fork.prepare_export_data_with_params(&stmt, &named, &pos)
    })
    .await
    .map_err(|e| BqError::internal(format!("EXPORT DATA worker join error: {e}")))??;

    if cancel
        .as_ref()
        .is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
    {
        return Err(BqError::stopped(
            "Job execution was cancelled: User requested cancellation",
        ));
    }
    check_export_overwrite(state, &prepared.uri, prepared.overwrite).await?;
    let expanded = prepared.uri.replace('*', "000000000000");
    if cancel
        .as_ref()
        .is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
    {
        return Err(BqError::stopped(
            "Job execution was cancelled: User requested cancellation",
        ));
    }
    write_uri_bytes(state, &expanded, &prepared.payload).await?;
    Ok((
        QueryResult::exported(prepared.file_count, prepared.row_count),
        false,
    ))
}
