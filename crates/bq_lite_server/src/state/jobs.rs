use std::collections::{BTreeMap, VecDeque};

use bq_lite_core::storage::persist::PersistHandle;
use bq_lite_core::BqError;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::state::{JobRecord, JobStatus};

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

pub(super) fn load_persisted_jobs(handle: &PersistHandle) -> Vec<JobRecord> {
    let entries = handle
        .load_jobs_blob()
        .ok()
        .flatten()
        .and_then(|bytes| serde_json::from_slice::<Vec<PersistedJobRecord>>(&bytes).ok())
        .unwrap_or_default();
    entries
        .into_iter()
        .map(|pj| JobRecord {
            job_id: pj.job_id,
            project_id: pj.project_id,
            location: pj.location,
            state: JobStatus::Done,
            created_at: pj.created_at,
            started_at: pj.started_at,
            ended_at: pj.ended_at,
            result: None,
            error: pj.error_message.map(|msg| *BqError::query(msg)),
            total_bytes_processed: pj.total_bytes_processed,
            query: pj.query,
            configuration: pj.configuration,
            load_output_rows: pj.load_output_rows,
        })
        .collect()
}

pub(super) fn encode_done_jobs(
    jobs: &BTreeMap<String, JobRecord>,
    order: &VecDeque<String>,
) -> Option<Vec<u8>> {
    let snapshot: Vec<PersistedJobRecord> = order
        .iter()
        .filter_map(|id| jobs.get(id))
        .filter(|j| j.state == JobStatus::Done)
        .map(|j| PersistedJobRecord {
            job_id: j.job_id.clone(),
            project_id: j.project_id.clone(),
            location: j.location.clone(),
            created_at: j.created_at,
            started_at: j.started_at,
            ended_at: j.ended_at,
            error_reason: j.error.as_ref().map(|e| e.api_reason().to_owned()),
            error_message: j.error.as_ref().map(|e| e.message.clone()),
            total_bytes_processed: j.total_bytes_processed,
            query: j.query.clone(),
            configuration: j.configuration.clone(),
            load_output_rows: j.load_output_rows,
        })
        .collect();
    serde_json::to_vec(&snapshot).ok()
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
