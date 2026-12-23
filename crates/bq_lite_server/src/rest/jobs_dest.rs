use std::collections::BTreeMap;
use std::sync::Arc;

use bq_lite_core::catalog::{ColumnSchema, TableKind, TableMeta, TableRef};
use bq_lite_core::storage::TableSnapshot;
use bq_lite_core::{BqError, BqResult, BqValue, Engine, QueryResult};
use chrono::Utc;
use serde_json::Value as JsonValue;

use crate::state::{JobRecord, JobScriptMeta, JobStatus, ServerState};

use super::tabledata::split_partition_decorator;

fn run_copy_on_snapshot(
    state: &ServerState,
    start_epoch: u64,
    sources: &[TableRef],
    dest_ref: &TableRef,
    write_disp: &str,
    create_disp: &str,
) -> BqResult<()> {
    // Take an O(1) CoW read snapshot (pinning gc_token so shared chunks cannot be evicted
    // before commit) and assemble the destination snapshot from source chunk handles without
    // decoding rows or holding the engine write lock.
    let snapshot = state.engine.read().fork_isolated();
    let first_ref = sources
        .first()
        .ok_or_else(|| BqError::invalid_argument("Missing source table"))?;
    let first_meta = snapshot.catalog().get_table(first_ref)?.clone();
    let mut combined = TableSnapshot::default();
    for sref in sources {
        let smeta = snapshot.catalog().get_table(sref)?;
        validate_matching_schema(&first_meta.columns, &smeta.columns, "Copy source")?;
        let canonical_src = snapshot.catalog().canonical_table_ref(sref);
        combined.extend_snapshot(snapshot.storage().current_snapshot(&canonical_src));
    }

    let write_guard = state.write_lock.lock();
    if state.reset_epoch() != start_epoch {
        drop(write_guard);
        drop(snapshot);
        return Err(BqError::internal("Server was reset during job execution"));
    }
    {
        let mut eng = state.engine.write();
        let res = write_snapshot_with_dispositions(
            &mut eng,
            dest_ref,
            &first_meta.columns,
            combined,
            write_disp,
            create_disp,
        );
        drop(snapshot);
        eng.storage_mut().gc_orphaned_chunks();
        drop(eng);
        res?;
    }
    drop(write_guard);
    state.persist_if_enabled();
    Ok(())
}

pub(super) async fn execute_copy_job(
    state: &ServerState,
    project_id: &str,
    job_id: String,
    location: String,
    copy_cfg: &JsonValue,
) -> BqResult<JobRecord> {
    let dest_ref = parse_table_ref(
        copy_cfg
            .get("destinationTable")
            .ok_or_else(|| BqError::invalid_argument("Copy job missing destinationTable"))?,
        project_id,
    )?;
    let mut sources = Vec::new();
    if let Some(src) = copy_cfg.get("sourceTable") {
        sources.push(parse_table_ref(src, project_id)?);
    }
    if let Some(arr) = copy_cfg.get("sourceTables").and_then(JsonValue::as_array) {
        for item in arr {
            sources.push(parse_table_ref(item, project_id)?);
        }
    }
    if sources.is_empty() {
        return Err(BqError::invalid_argument(
            "Copy job requires sourceTable or sourceTables",
        ));
    }
    let write_disp = copy_cfg
        .get("writeDisposition")
        .and_then(JsonValue::as_str)
        .unwrap_or("WRITE_EMPTY")
        .to_owned();
    let create_disp = copy_cfg
        .get("createDisposition")
        .and_then(JsonValue::as_str)
        .unwrap_or("CREATE_IF_NEEDED")
        .to_owned();

    let start_epoch = state.reset_epoch();
    let state_clone = state.clone();
    tokio::task::spawn_blocking(move || {
        run_copy_on_snapshot(
            &state_clone,
            start_epoch,
            &sources,
            &dest_ref,
            &write_disp,
            &create_disp,
        )
    })
    .await
    .map_err(|e| BqError::internal(format!("Copy worker join error: {e}")))??;

    let now = Utc::now();
    Ok(JobRecord {
        job_id,
        project_id: project_id.to_owned(),
        location,
        state: JobStatus::Done,
        created_at: now,
        started_at: Some(now),
        ended_at: Some(now),
        result: Some(Arc::new(QueryResult::empty())),
        error: None,
        total_bytes_processed: 0,
        query: None,
        configuration: Some(serde_json::json!({ "copy": copy_cfg })),
        load_output_rows: None,
        script_meta: JobScriptMeta::default(),
        query_progress: None,
        extract_stats: None,
    })
}

pub(super) fn apply_query_destination(
    eng: &mut Engine,
    default_project: &str,
    query_cfg: &JsonValue,
    qr: &QueryResult,
) -> BqResult<()> {
    let Some(dest_json) = query_cfg.get("destinationTable") else {
        return Ok(());
    };
    let dest_ref = parse_table_ref(dest_json, default_project)?;
    let write_disp = query_cfg
        .get("writeDisposition")
        .and_then(JsonValue::as_str)
        .unwrap_or("WRITE_EMPTY");
    let create_disp = query_cfg
        .get("createDisposition")
        .and_then(JsonValue::as_str)
        .unwrap_or("CREATE_IF_NEEDED");
    let cols: Vec<ColumnSchema> = qr
        .columns
        .iter()
        .map(|c| ColumnSchema::new(&c.name, c.ty.clone()))
        .collect();
    write_rows_with_dispositions(
        eng,
        &dest_ref,
        &cols,
        qr.rows.clone(),
        write_disp,
        create_disp,
    )
}

fn ensure_destination_table(
    eng: &mut Engine,
    dest_ref: &TableRef,
    columns: &[ColumnSchema],
    create_disp: &str,
) -> BqResult<TableRef> {
    if eng.catalog().get_table(dest_ref).is_err() {
        if create_disp.eq_ignore_ascii_case("CREATE_NEVER") {
            return Err(BqError::not_found(format!(
                "Not found: Table {}:{}.{}",
                dest_ref.project, dest_ref.dataset, dest_ref.table
            )));
        }
        let now = Utc::now();
        eng.create_table(
            dest_ref,
            TableMeta {
                name: dest_ref.table.clone(),
                kind: TableKind::Table,
                columns: columns.to_vec(),
                partition_by: None,
                cluster_by: Vec::new(),
                view_query: None,
                created_at: now,
                updated_at: now,
                options: BTreeMap::new(),
                description: None,
                friendly_name: None,
                labels: BTreeMap::new(),
                view_sql: None,
                expiration_ms: None,
                external_uris: Vec::new(),
                external_format: None,
                primary_key: Vec::new(),
            },
        )?;
    }
    Ok(eng.catalog().canonical_table_ref(dest_ref))
}

fn replace_table_schema(
    eng: &mut Engine,
    canonical: &TableRef,
    columns: &[ColumnSchema],
) -> BqResult<()> {
    let mut meta = eng.catalog().get_writable_table(canonical)?.clone();
    meta.columns = columns.to_vec();
    meta.updated_at = Utc::now();
    let _ = eng.catalog_mut().put_table(canonical, meta, true, false)?;
    Ok(())
}

fn write_snapshot_with_dispositions(
    eng: &mut Engine,
    dest_ref: &TableRef,
    columns: &[ColumnSchema],
    snapshot: TableSnapshot,
    write_disp: &str,
    create_disp: &str,
) -> BqResult<()> {
    let canonical = ensure_destination_table(eng, dest_ref, columns, create_disp)?;
    let _ = eng.catalog().get_writable_table(&canonical)?;
    match write_disp.to_ascii_uppercase().as_str() {
        "WRITE_TRUNCATE" => {
            replace_table_schema(eng, &canonical, columns)?;
            eng.storage_mut()
                .replace_table_snapshot(&canonical, snapshot);
        }
        "WRITE_EMPTY" => {
            if eng.storage().row_count(&canonical) > 0 {
                return Err(BqError::already_exists(
                    "Destination table already has rows with WRITE_EMPTY",
                ));
            }
            eng.storage_mut().append_snapshot(&canonical, snapshot);
        }
        _ => {
            eng.storage_mut().append_snapshot(&canonical, snapshot);
        }
    }
    Ok(())
}

pub(super) fn write_rows_with_dispositions(
    eng: &mut Engine,
    dest_ref: &TableRef,
    columns: &[ColumnSchema],
    rows: Vec<Vec<BqValue>>,
    write_disp: &str,
    create_disp: &str,
) -> BqResult<()> {
    let canonical = ensure_destination_table(eng, dest_ref, columns, create_disp)?;
    let _ = eng.catalog().get_writable_table(&canonical)?;
    match write_disp.to_ascii_uppercase().as_str() {
        "WRITE_TRUNCATE" => {
            replace_table_schema(eng, &canonical, columns)?;
            eng.storage_mut().replace_rows(&canonical, rows);
            Ok(())
        }
        "WRITE_EMPTY" => {
            if eng.storage().row_count(&canonical) > 0 {
                return Err(BqError::already_exists(
                    "Destination table already has rows with WRITE_EMPTY",
                ));
            }
            eng.insert_rows(&canonical, rows)
        }
        _ => eng.insert_rows(&canonical, rows),
    }
}

pub(super) fn validate_matching_schema(
    expected: &[ColumnSchema],
    actual: &[ColumnSchema],
    label: &str,
) -> BqResult<()> {
    if expected.len() != actual.len() {
        return Err(BqError::invalid_argument(format!(
            "{label} schema mismatch: expected {} columns, got {}",
            expected.len(),
            actual.len()
        )));
    }
    for (exp, act) in expected.iter().zip(actual) {
        if !exp.name.eq_ignore_ascii_case(&act.name) || exp.ty != act.ty {
            return Err(BqError::invalid_argument(format!(
                "{label} schema mismatch: expected '{} {}', got '{} {}'",
                exp.name, exp.ty, act.name, act.ty
            )));
        }
    }
    Ok(())
}

#[expect(
    clippy::redundant_pub_crate,
    reason = "Re-exported pub(crate) from private rest module for gRPC Write schema alignment"
)]
pub(crate) fn align_columns_and_rows(
    expected: &[ColumnSchema],
    actual: &[ColumnSchema],
    rows: Vec<Vec<BqValue>>,
) -> BqResult<Vec<Vec<BqValue>>> {
    let mut mapping = Vec::with_capacity(expected.len());
    for exp in expected {
        let Some(pos) = actual
            .iter()
            .position(|a| a.name.eq_ignore_ascii_case(&exp.name))
        else {
            return Err(BqError::invalid_argument(format!(
                "Schema mismatch: missing column '{}'",
                exp.name
            )));
        };
        mapping.push(pos);
    }
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let mut aligned = Vec::with_capacity(expected.len());
        for (&src_idx, exp) in mapping.iter().zip(expected) {
            let val = row.get(src_idx).cloned().unwrap_or(BqValue::Null);
            let coerced = bq_lite_core::types::coercion::coerce_value(val, &exp.ty)?;
            aligned.push(coerced);
        }
        out.push(aligned);
    }
    Ok(out)
}

pub(super) fn dry_run_copy_job(
    state: &ServerState,
    project_id: &str,
    job_id: String,
    location: String,
    copy_cfg: &JsonValue,
) -> BqResult<JobRecord> {
    let dest_ref = parse_table_ref(
        copy_cfg
            .get("destinationTable")
            .ok_or_else(|| BqError::invalid_argument("Copy job missing destinationTable"))?,
        project_id,
    )?;
    let mut sources = Vec::new();
    if let Some(src) = copy_cfg.get("sourceTable") {
        sources.push(parse_table_ref(src, project_id)?);
    }
    if let Some(arr) = copy_cfg.get("sourceTables").and_then(JsonValue::as_array) {
        for item in arr {
            sources.push(parse_table_ref(item, project_id)?);
        }
    }
    let first_ref = sources.first().ok_or_else(|| {
        BqError::invalid_argument("Copy job requires sourceTable or sourceTables")
    })?;
    let create_disp = copy_cfg
        .get("createDisposition")
        .and_then(JsonValue::as_str)
        .unwrap_or("CREATE_IF_NEEDED");
    let eng = state.engine.read();
    let first_meta = eng.catalog().get_table(first_ref)?;
    for sref in &sources {
        let smeta = eng.catalog().get_table(sref)?;
        validate_matching_schema(&first_meta.columns, &smeta.columns, "Copy source")?;
    }
    let _ = eng
        .catalog()
        .get_dataset(&dest_ref.project, &dest_ref.dataset)?;
    if create_disp.eq_ignore_ascii_case("CREATE_NEVER") {
        let _ = eng.catalog().get_writable_table(&dest_ref)?;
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
        result: Some(Arc::new(QueryResult::empty())),
        error: None,
        total_bytes_processed: 0,
        query: None,
        configuration: Some(serde_json::json!({ "copy": copy_cfg, "dryRun": true })),
        load_output_rows: None,
        script_meta: JobScriptMeta::default(),
        query_progress: None,
        extract_stats: None,
    })
}

pub(super) fn parse_table_ref(val: &JsonValue, default_proj: &str) -> BqResult<TableRef> {
    let ds = val
        .get("datasetId")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| BqError::invalid_argument("Missing tableReference.datasetId"))?;
    let tbl_raw = val
        .get("tableId")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| BqError::invalid_argument("Missing tableReference.tableId"))?;
    let (tbl, part_ts) = split_partition_decorator(tbl_raw)?;
    if part_ts.is_some() || tbl_raw.contains('$') {
        return Err(BqError::unimplemented(
            "Partition decorators are not supported on job table references",
        ));
    }
    let proj = val
        .get("projectId")
        .and_then(JsonValue::as_str)
        .unwrap_or(default_proj);
    Ok(TableRef::new(proj, ds, tbl))
}
