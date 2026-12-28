use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use bq_lite_core::catalog::{JobInfoProvider, JobMetadataEntry};
use bq_lite_core::executor::{ScriptStackFrame, ScriptStatementEvent};
use bq_lite_core::storage::persist::PersistHandle;
use bq_lite_core::BqError;
use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::state::{JobRecord, JobStatus, ServerState};

#[derive(Debug)]
pub(super) struct ServerJobProvider {
    pub(super) jobs: Arc<RwLock<BTreeMap<String, JobRecord>>>,
}

impl JobInfoProvider for ServerJobProvider {
    fn list_jobs(&self, project_id: &str) -> Vec<JobMetadataEntry> {
        self.jobs
            .read()
            .values()
            .filter(|j| j.project_id == project_id)
            .map(|j| JobMetadataEntry {
                project_id: j.project_id.clone(),
                job_id: j.job_id.clone(),
                job_type: if j.load_output_rows.is_some() {
                    "LOAD".to_owned()
                } else if j.query.is_some() {
                    "QUERY".to_owned()
                } else {
                    "COPY".to_owned()
                },
                state: j.state.as_str().to_owned(),
                query: j.query.clone(),
                creation_time: j.created_at,
                start_time: j.started_at,
                end_time: j.ended_at,
                total_bytes_processed: i64::try_from(j.total_bytes_processed).unwrap_or(i64::MAX),
                error_message: j.error.as_ref().map(BqError::located_message),
            })
            .collect()
    }
}

#[derive(Debug, Clone)]
pub(super) struct RunningJobControl {
    pub(super) notify: Arc<Notify>,
    pub(super) cancelled: Arc<AtomicBool>,
}

pub(super) const MAX_PERSISTED_QUERY_BYTES: usize = 64 * 1024;
const TRUNCATED_QUERY_SUFFIX: &str = "\n-- [truncated by bq-lite]";

/// Serializable representation of a `BigQuery` `scriptStatistics.stackFrames` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobStackFrame {
    pub start_line: usize,
    pub start_column: usize,
    pub end_line: usize,
    pub end_column: usize,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub procedure_id: Option<String>,
}

impl From<&ScriptStackFrame> for JobStackFrame {
    fn from(f: &ScriptStackFrame) -> Self {
        Self {
            start_line: f.start_line,
            start_column: f.start_column,
            end_line: f.end_line,
            end_column: f.end_column,
            text: f.text.clone(),
            procedure_id: f.procedure_id.clone(),
        }
    }
}

/// Statistics for a completed `BigQuery` extract job (`statistics.extract`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractJobStats {
    pub destination_uri_file_counts: Vec<u64>,
    pub input_bytes: u64,
}

/// `BigQuery` script/statement metadata attached to a [`JobRecord`].
#[derive(Debug, Clone, Default)]
pub struct JobScriptMeta {
    pub parent_job_id: Option<String>,
    pub statement_type: Option<String>,
    pub num_child_jobs: Option<u64>,
    pub stack_frames: Vec<JobStackFrame>,
}

impl ServerState {
    /// Returns `true` if a job with `job_id` is currently tracked.
    #[must_use]
    pub fn has_job(&self, job_id: &str) -> bool {
        self.jobs.read().contains_key(job_id)
    }

    /// Registers a `RUNNING` job and returns its cooperative cancellation flag.
    pub fn start_running_job(&self, rec: JobRecord) -> Arc<AtomicBool> {
        let id = rec.job_id.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let ctrl = RunningJobControl {
            notify: Arc::new(Notify::new()),
            cancelled: Arc::clone(&cancelled),
        };
        self.job_notifiers.lock().insert(id, ctrl);
        self.record_job_without_persist(rec);
        cancelled
    }

    /// Cancels a `RUNNING` job atomically, setting its cooperative cancellation flag, marking it
    /// `DONE` with a `stopped` error, cancelling its query progress, waking waiters, and persisting
    /// the terminal state. Already-`DONE` jobs are returned unchanged.
    pub fn cancel_running_job(&self, job_id: &str) -> Option<JobRecord> {
        let mut cancelled_now = false;
        let mut notify_to_wake: Option<Arc<Notify>> = None;
        let rec = {
            // Acquire write_lock first so cancellation serializes with any worker committing to
            // the engine (preventing a job from reporting stopped while still committing writes).
            let _w = self.write_lock.lock();
            let mut jobs = self.jobs.write();
            let Some(rec) = jobs.get_mut(job_id) else {
                drop(jobs);
                return None;
            };
            if rec.state == JobStatus::Running {
                let now = Utc::now();
                rec.state = JobStatus::Done;
                rec.ended_at = Some(now);
                rec.error = Some(*BqError::stopped(
                    "Job execution was cancelled: User requested cancellation",
                ));
                if let Some(ref p) = rec.query_progress {
                    p.cancel(now.timestamp_millis());
                }
                let ctrl = self.job_notifiers.lock().remove(job_id);
                if let Some(ctrl) = ctrl {
                    ctrl.cancelled.store(true, Ordering::Release);
                    notify_to_wake = Some(ctrl.notify);
                }
                cancelled_now = true;
            }
            let cloned = rec.clone();
            drop(jobs);
            cloned
        };
        if let Some(n) = notify_to_wake {
            n.notify_waiters();
        }
        if cancelled_now {
            self.persist_job_if_enabled(job_id);
        }
        Some(rec)
    }

    /// Creates a `RUNNING` child job for a statement inside a running script and increments the
    /// parent job's `num_child_jobs` counter.
    pub fn create_child_job(
        &self,
        parent_job_id: &str,
        project_id: &str,
        location: &str,
        event: &ScriptStatementEvent,
    ) -> String {
        let seq = {
            let mut jobs = self.jobs.write();
            if let Some(parent) = jobs.get_mut(parent_job_id) {
                let next = parent
                    .script_meta
                    .num_child_jobs
                    .unwrap_or(0)
                    .saturating_add(1);
                parent.script_meta.num_child_jobs = Some(next);
                next
            } else {
                1
            }
        };
        let child_id = format!("{parent_job_id}_child_{seq:04}");
        let now = Utc::now();
        let rec = JobRecord {
            job_id: child_id.clone(),
            project_id: project_id.to_owned(),
            location: location.to_owned(),
            state: JobStatus::Running,
            created_at: now,
            started_at: Some(now),
            ended_at: None,
            result: None,
            error: None,
            total_bytes_processed: 0,
            query: if event.sql.is_empty() {
                None
            } else {
                Some(event.sql.clone())
            },
            configuration: None,
            load_output_rows: None,
            script_meta: JobScriptMeta {
                parent_job_id: Some(parent_job_id.to_owned()),
                statement_type: Some(event.statement_type.to_owned()),
                num_child_jobs: None,
                stack_frames: event.stack_frames.iter().map(JobStackFrame::from).collect(),
            },
            query_progress: if event.sql.is_empty() {
                None
            } else {
                bq_lite_core::executor::QueryProgress::from_sql(&event.sql, now.timestamp_millis())
                    .map(Arc::new)
            },
            extract_stats: None,
        };
        let _ = self.start_running_job(rec);
        child_id
    }

    /// Removes any child jobs recorded for `parent_job_id` and resets its `num_child_jobs` to 0
    /// (used when an optimistic script execution retries after a write-write conflict).
    pub fn clear_child_jobs(&self, parent_job_id: &str) {
        let child_ids: Vec<String> = {
            let mut jobs = self.jobs.write();
            let ids: Vec<String> = jobs
                .iter()
                .filter(|(_, r)| r.script_meta.parent_job_id.as_deref() == Some(parent_job_id))
                .map(|(k, _)| k.clone())
                .collect();
            for id in &ids {
                jobs.remove(id);
            }
            if let Some(parent) = jobs.get_mut(parent_job_id) {
                parent.script_meta.num_child_jobs = Some(0);
            }
            drop(jobs);
            ids
        };
        if !child_ids.is_empty() {
            let mut order = self.job_order.write();
            order.retain(|id| !child_ids.contains(id));
        }
    }
}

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
    #[serde(default)]
    parent_job_id: Option<String>,
    #[serde(default)]
    statement_type: Option<String>,
    #[serde(default)]
    num_child_jobs: Option<u64>,
    #[serde(default)]
    script_stack_frames: Vec<JobStackFrame>,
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
            error_message: j.error.as_ref().map(BqError::located_message),
            total_bytes_processed: j.total_bytes_processed,
            query: j.query.as_deref().map(truncate_persisted_query),
            configuration: cfg,
            load_output_rows: j.load_output_rows,
            parent_job_id: j.script_meta.parent_job_id.clone(),
            statement_type: j.script_meta.statement_type.clone(),
            num_child_jobs: j.script_meta.num_child_jobs,
            script_stack_frames: j.script_meta.stack_frames.clone(),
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
            script_meta: JobScriptMeta {
                parent_job_id: self.parent_job_id,
                statement_type: self.statement_type,
                num_child_jobs: self.num_child_jobs,
                stack_frames: self.script_stack_frames,
            },
            query_progress: None,
            extract_stats: None,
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
