use std::collections::{BTreeMap, VecDeque};

use bq_lite_core::storage::persist::PersistHandle;
use bq_lite_core::BqError;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::state::{JobRecord, JobStatus};

pub(super) const MAX_PERSISTED_QUERY_BYTES: usize = 64 * 1024;
const TRUNCATED_QUERY_SUFFIX: &str = "\n-- [truncated by bq-lite]";

#[derive(Debug, Serialize, Deserialize)]
struct PersistedJobRecord {
    job_id: String,
    project_id: String,
    location: String,
    created_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    ended_at: Option<DateTime<Utc>>,
    error_reason: Option<String>,
    error_message: Option<String>,
    total_bytes_processed: u64,
    query: Option<String>,
    configuration: Option<serde_json::Value>,
    load_output_rows: Option<usize>,
}

impl PersistedJobRecord {
    fn from_job_record(j: &JobRecord) -> Self {
        let mut cfg = j.configuration.clone();
        strip_duplicate_config_query(j.query.as_deref(), &mut cfg);
        Self {
            job_id: j.job_id.clone(),
            project_id: j.project_id.clone(),
            location: j.location.clone(),
            created_at: j.created_at,
            started_at: j.started_at,
            ended_at: j.ended_at,
            error_reason: j.error.as_ref().map(|e| e.api_reason().to_owned()),
            error_message: j.error.as_ref().map(|e| e.message.clone()),
            total_bytes_processed: j.total_bytes_processed,
            query: j.query.as_deref().map(truncate_persisted_query),
            configuration: cfg,
            load_output_rows: j.load_output_rows,
        }
    }

    fn into_job_record(mut self) -> JobRecord {
        strip_duplicate_config_query(self.query.as_deref(), &mut self.configuration);
        JobRecord {
            job_id: self.job_id,
            project_id: self.project_id,
            location: self.location,
            state: JobStatus::Done,
            created_at: self.created_at,
            started_at: self.started_at,
            ended_at: self.ended_at,
            result: None,
            error: self.error_message.map(|msg| *BqError::query(msg)),
            total_bytes_processed: self.total_bytes_processed,
            query: self.query,
            configuration: self.configuration,
            load_output_rows: self.load_output_rows,
        }
    }
}

/// Removes the duplicate `configuration.query.query` string when `query` is already stored on
/// `JobRecord`; `build_job_configuration` rehydrates it transparently for REST responses.
pub(super) fn strip_duplicate_config_query(
    query: Option<&str>,
    configuration: &mut Option<serde_json::Value>,
) {
    if query.is_none() {
        return;
    }
    if let Some(qobj) = configuration
        .as_mut()
        .and_then(|v| v.get_mut("query"))
        .and_then(serde_json::Value::as_object_mut)
    {
        qobj.remove("query");
    }
}

fn truncate_persisted_query(sql: &str) -> String {
    if sql.len() <= MAX_PERSISTED_QUERY_BYTES {
        return sql.to_owned();
    }
    let mut end = MAX_PERSISTED_QUERY_BYTES.saturating_sub(TRUNCATED_QUERY_SUFFIX.len());
    while end > 0 && !sql.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = sql.get(..end).unwrap_or("");
    format!("{prefix}{TRUNCATED_QUERY_SUFFIX}")
}

/// Loads persisted finished jobs from V2 per-job keys, transparently migrating legacy V1 blobs.
///
/// Returns `(entries_with_seq, next_seq)` in FIFO order.
pub(super) fn load_persisted_jobs(handle: &PersistHandle) -> (Vec<(u64, JobRecord)>, u64) {
    if let Ok(v2_entries) = handle.load_jobs_v2() {
        if !v2_entries.is_empty() {
            let mut out = Vec::with_capacity(v2_entries.len());
            let mut max_seq = 0_u64;
            for (seq, raw) in v2_entries {
                max_seq = max_seq.max(seq);
                if let Ok(pj) = serde_json::from_slice::<PersistedJobRecord>(&raw) {
                    out.push((seq, pj.into_job_record()));
                }
            }
            return (out, max_seq.saturating_add(1));
        }
    }

    let legacy_entries = handle
        .load_jobs_blob()
        .ok()
        .flatten()
        .and_then(|bytes| serde_json::from_slice::<Vec<PersistedJobRecord>>(&bytes).ok())
        .unwrap_or_default();
    if legacy_entries.is_empty() {
        return (Vec::new(), 1);
    }

    let mut migrated_raw: Vec<(u64, Vec<u8>)> = Vec::with_capacity(legacy_entries.len());
    let mut out: Vec<(u64, JobRecord)> = Vec::with_capacity(legacy_entries.len());
    let mut next_seq = 1_u64;
    for pj in legacy_entries {
        let rec = pj.into_job_record();
        if let Some(bytes) = encode_single_job(&rec) {
            migrated_raw.push((next_seq, bytes));
        }
        out.push((next_seq, rec));
        next_seq = next_seq.saturating_add(1);
    }
    if let Err(err) = handle.migrate_jobs_to_v2(&migrated_raw) {
        tracing::error!(error = %err, "Failed to migrate legacy V1 job history to V2");
    }
    (out, next_seq)
}

pub(super) fn encode_single_job(job: &JobRecord) -> Option<Vec<u8>> {
    if job.state != JobStatus::Done {
        return None;
    }
    let persisted = PersistedJobRecord::from_job_record(job);
    serde_json::to_vec(&persisted).ok()
}

pub(super) fn evict_job_results_over_budget(
    keep_id: &str,
    order: &VecDeque<String>,
    byte_map: &mut BTreeMap<String, usize>,
    jobs: &mut BTreeMap<String, JobRecord>,
    max_bytes: usize,
) {
    let mut total_bytes: usize = byte_map.values().sum();
    if total_bytes <= max_bytes {
        return;
    }
    for old_id in order {
        if total_bytes <= max_bytes {
            break;
        }
        if old_id == keep_id {
            continue;
        }
        if let Some(removed_bytes) = byte_map.remove(old_id) {
            if let Some(old_job) = jobs.get_mut(old_id) {
                old_job.result = None;
            }
            total_bytes = total_bytes.saturating_sub(removed_bytes);
        }
    }
}
