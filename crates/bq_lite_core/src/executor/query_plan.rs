//! Execution plan (`statistics.query.queryPlan`) and live progress timeline
//! (`statistics.query.timeline`) model for `BigQuery` query jobs.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use parking_lot::Mutex;

use crate::parser::parse_script;

use super::query_plan_builder::build_stages_for_statement;

/// Execution status of a single `ExplainQueryStage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanStageStatus {
    Pending,
    Running,
    Complete,
    Failed,
    Cancelled,
}

impl PlanStageStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "PENDING",
            Self::Running => "RUNNING",
            Self::Complete => "COMPLETE",
            Self::Failed => "FAILED",
            Self::Cancelled => "CANCELLED",
        }
    }
}

/// High-level operator category for a query plan stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageKind {
    Input,
    Join,
    Aggregate,
    Window,
    Sort,
    Output,
    Write,
}

/// Single step inside a `BigQuery` `ExplainQueryStage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStep {
    pub kind: String,
    pub substeps: Vec<String>,
}

/// Snapshot of a single `BigQuery` `ExplainQueryStage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStage {
    pub id: u64,
    pub kind: StageKind,
    pub name: String,
    pub input_stages: Vec<u64>,
    pub status: PlanStageStatus,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub parallel_inputs: u64,
    pub completed_parallel_inputs: u64,
    pub records_read: u64,
    pub records_written: u64,
    pub slot_ms: u64,
    pub shuffle_output_bytes: u64,
    pub steps: Vec<PlanStep>,
}

/// Single `BigQuery` `QueryTimelineSample` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineSample {
    pub elapsed_ms: u64,
    pub total_slot_ms: u64,
    pub pending_units: u64,
    pub completed_units: u64,
    pub active_units: u64,
    pub estimated_runnable_units: u64,
}

#[derive(Debug)]
struct ProgressInner {
    stages: Vec<PlanStage>,
    timeline: Vec<TimelineSample>,
    last_sample_elapsed_ms: u64,
}

/// Thread-safe, low-overhead live progress tracker for a running or completed query job.
#[derive(Debug)]
pub struct QueryProgress {
    started_at_ms: i64,
    rows_scanned: AtomicU64,
    active_stage: AtomicUsize,
    finished: AtomicBool,
    inner: Mutex<ProgressInner>,
}

impl QueryProgress {
    /// Builds an initial `QueryProgress` from a single SQL query/DML/CTAS statement.
    /// Returns `None` for multi-statement scripts, non-query DDL, or unparseable SQL.
    #[must_use]
    pub fn from_sql(sql: &str, started_at_ms: i64) -> Option<Self> {
        let stmts = parse_script(sql).ok()?;
        if stmts.len() != 1 {
            return None;
        }
        let stmt = stmts.first()?;
        let mut stages = build_stages_for_statement(stmt)?;
        if stages.is_empty() {
            return None;
        }
        if let Some(first) = stages.first_mut() {
            first.status = PlanStageStatus::Running;
            first.start_ms = Some(started_at_ms);
        }
        let total_units = u64::try_from(stages.len()).unwrap_or(1);
        let initial_sample = TimelineSample {
            elapsed_ms: 0,
            total_slot_ms: 0,
            pending_units: total_units,
            completed_units: 0,
            active_units: 1,
            estimated_runnable_units: 1,
        };
        Some(Self {
            started_at_ms,
            rows_scanned: AtomicU64::new(0),
            active_stage: AtomicUsize::new(0),
            finished: AtomicBool::new(false),
            inner: Mutex::new(ProgressInner {
                stages,
                timeline: vec![initial_sample],
                last_sample_elapsed_ms: 0,
            }),
        })
    }

    /// Reconstructs a finished `QueryProgress` (used when loading persisted jobs).
    #[must_use]
    pub fn from_completed(
        started_at_ms: i64,
        stages: Vec<PlanStage>,
        timeline: Vec<TimelineSample>,
    ) -> Self {
        let last_elapsed = timeline.last().map_or(0, |s| s.elapsed_ms);
        let active = stages.len().saturating_sub(1);
        Self {
            started_at_ms,
            rows_scanned: AtomicU64::new(0),
            active_stage: AtomicUsize::new(active),
            finished: AtomicBool::new(true),
            inner: Mutex::new(ProgressInner {
                stages,
                timeline,
                last_sample_elapsed_ms: last_elapsed,
            }),
        }
    }

    /// Records rows scanned by an input or streaming operator (relaxed atomic, zero lock).
    #[inline]
    pub fn record_rows_scanned(&self, n: u64) {
        if n > 0 {
            self.rows_scanned.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// Advances the active stage to the first stage matching `kind` at or after the current stage.
    pub fn enter_stage_kind(&self, kind: StageKind, now_ms: i64) {
        if self.finished.load(Ordering::Relaxed) {
            return;
        }
        let cur = self.active_stage.load(Ordering::Relaxed);
        let mut inner = self.inner.lock();
        let Some(target) = inner
            .stages
            .iter()
            .enumerate()
            .skip(cur)
            .find(|(_, s)| s.kind == kind)
            .map(|(idx, _)| idx)
        else {
            return;
        };
        if target <= cur {
            return;
        }
        let scanned = self.rows_scanned.load(Ordering::Relaxed);
        for idx in cur..target {
            if let Some(st) = inner.stages.get_mut(idx) {
                st.status = PlanStageStatus::Complete;
                st.end_ms = Some(now_ms);
                st.completed_parallel_inputs = st.parallel_inputs;
                if idx == 0 && st.records_read < scanned {
                    st.records_read = scanned;
                }
                if let Some(start) = st.start_ms {
                    st.slot_ms = u64::try_from(now_ms.saturating_sub(start).max(1)).unwrap_or(1);
                }
            }
        }
        if let Some(st) = inner.stages.get_mut(target) {
            st.status = PlanStageStatus::Running;
            st.start_ms.get_or_insert(now_ms);
        }
        drop(inner);
        self.active_stage.store(target, Ordering::Relaxed);
    }

    /// Returns a consistent snapshot of `(queryPlan, timeline)` at `now_ms`.
    /// While the job is running, appends 1-second cumulative timeline samples up to `now_ms`.
    #[must_use]
    pub fn snapshot(&self, now_ms: i64) -> (Vec<PlanStage>, Vec<TimelineSample>) {
        let mut inner = self.inner.lock();
        if !self.finished.load(Ordering::Acquire) {
            let elapsed_ms =
                u64::try_from(now_ms.saturating_sub(self.started_at_ms).max(0)).unwrap_or(0);
            let scanned = self.rows_scanned.load(Ordering::Relaxed);
            let active = self.active_stage.load(Ordering::Relaxed);
            let total_stages = u64::try_from(inner.stages.len()).unwrap_or(1);
            let completed_stages = u64::try_from(active).unwrap_or(0).min(total_stages);
            let scanned_units = scanned / 100_000;
            let completed_units = completed_stages.saturating_add(scanned_units);
            let pending_units = total_stages.saturating_sub(completed_stages).max(1);

            if let Some(st) = inner.stages.get_mut(active) {
                if st.records_read < scanned {
                    st.records_read = scanned;
                }
                if let Some(start) = st.start_ms {
                    st.slot_ms = u64::try_from(now_ms.saturating_sub(start).max(0)).unwrap_or(0);
                }
            }

            // Append 1-second cumulative samples matching BigQuery's timeline cadence.
            let mut next_tick = inner.last_sample_elapsed_ms.saturating_add(1_000);
            while next_tick <= elapsed_ms {
                let sample_units = completed_units
                    .saturating_mul(next_tick)
                    .checked_div(elapsed_ms)
                    .unwrap_or(completed_units);
                inner.timeline.push(TimelineSample {
                    elapsed_ms: next_tick,
                    total_slot_ms: next_tick,
                    pending_units,
                    completed_units: sample_units,
                    active_units: 1,
                    estimated_runnable_units: 1,
                });
                inner.last_sample_elapsed_ms = next_tick;
                next_tick = next_tick.saturating_add(1_000);
            }
            // Cap timeline length to prevent unbounded growth on multi-hour queries.
            if inner.timeline.len() > 3_600 {
                let drain = inner.timeline.len() - 3_600;
                inner.timeline.drain(1..=drain);
            }
        }
        (inner.stages.clone(), inner.timeline.clone())
    }

    /// Finalizes all stages and appends the terminal timeline sample.
    pub fn finish(&self, ended_at_ms: i64, rows_written: u64, failed: bool) {
        if self.finished.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut inner = self.inner.lock();
        let elapsed_ms =
            u64::try_from(ended_at_ms.saturating_sub(self.started_at_ms).max(0)).unwrap_or(0);
        let scanned = self.rows_scanned.load(Ordering::Relaxed);
        let active = self.active_stage.load(Ordering::Relaxed);
        let stage_count = inner.stages.len().max(1);
        let per_stage_slot = elapsed_ms / u64::try_from(stage_count).unwrap_or(1);

        if failed {
            if let Some(st) = inner.stages.get_mut(active) {
                st.status = PlanStageStatus::Failed;
                st.end_ms = Some(ended_at_ms);
                st.slot_ms = st.slot_ms.max(per_stage_slot);
            }
        } else {
            let last_idx = stage_count - 1;
            for (idx, st) in inner.stages.iter_mut().enumerate() {
                st.status = PlanStageStatus::Complete;
                st.start_ms.get_or_insert(self.started_at_ms);
                st.end_ms = Some(ended_at_ms);
                st.completed_parallel_inputs = st.parallel_inputs;
                if st.slot_ms == 0 {
                    st.slot_ms = per_stage_slot;
                }
                if idx == 0 && st.records_read < scanned {
                    st.records_read = scanned.max(rows_written);
                }
                if idx == last_idx {
                    st.records_written = rows_written;
                    if st.records_read == 0 {
                        st.records_read = rows_written;
                    }
                }
            }
        }

        let total_units = u64::try_from(stage_count)
            .unwrap_or(1)
            .saturating_add(scanned / 100_000);
        let (completed_units, pending_units) = if failed {
            let done = u64::try_from(active).unwrap_or(0);
            (done, total_units.saturating_sub(done))
        } else {
            (total_units, 0)
        };
        inner.timeline.push(TimelineSample {
            elapsed_ms,
            total_slot_ms: elapsed_ms,
            pending_units,
            completed_units,
            active_units: 0,
            estimated_runnable_units: 0,
        });
        inner.last_sample_elapsed_ms = elapsed_ms;
    }

    /// Marks active and pending stages as `CANCELLED` and appends the terminal timeline sample.
    pub fn cancel(&self, ended_at_ms: i64) {
        if self.finished.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut inner = self.inner.lock();
        let elapsed_ms =
            u64::try_from(ended_at_ms.saturating_sub(self.started_at_ms).max(0)).unwrap_or(0);
        let scanned = self.rows_scanned.load(Ordering::Relaxed);
        let active = self.active_stage.load(Ordering::Relaxed);
        let stage_count = inner.stages.len().max(1);
        let per_stage_slot = elapsed_ms / u64::try_from(stage_count).unwrap_or(1);

        for (idx, st) in inner.stages.iter_mut().enumerate() {
            if idx >= active {
                st.status = PlanStageStatus::Cancelled;
                st.end_ms = Some(ended_at_ms);
                if idx == active {
                    st.slot_ms = st.slot_ms.max(per_stage_slot);
                }
            }
        }
        let total_units = u64::try_from(stage_count)
            .unwrap_or(1)
            .saturating_add(scanned / 100_000);
        let done = u64::try_from(active).unwrap_or(0);
        inner.timeline.push(TimelineSample {
            elapsed_ms,
            total_slot_ms: elapsed_ms,
            pending_units: total_units.saturating_sub(done),
            completed_units: done,
            active_units: 0,
            estimated_runnable_units: 0,
        });
        inner.last_sample_elapsed_ms = elapsed_ms;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_plan_for_cross_join_aggregate_query() {
        let sql = "SELECT COUNT(*) AS n \
                   FROM UNNEST(GENERATE_ARRAY(1, 100)) a \
                   CROSS JOIN UNNEST(GENERATE_ARRAY(1, 100)) b \
                   WHERE MOD(a * b, 7) = 3";
        let progress = QueryProgress::from_sql(sql, 1_000).expect("plan");
        let (stages, timeline) = progress.snapshot(1_000);
        assert_eq!(stages.len(), 4);
        assert_eq!(stages[0].name, "S00: Input");
        assert_eq!(stages[0].status, PlanStageStatus::Running);
        assert_eq!(stages[1].name, "S01: Join+");
        assert_eq!(stages[2].name, "S02: Aggregate");
        assert_eq!(stages[3].name, "S03: Output");
        assert_eq!(timeline.len(), 1);
    }

    #[test]
    fn tracks_live_snapshots_and_finish() {
        let sql = "SELECT COUNT(*) AS n \
                   FROM UNNEST(GENERATE_ARRAY(1, 100)) a \
                   CROSS JOIN UNNEST(GENERATE_ARRAY(1, 100)) b";
        let progress = QueryProgress::from_sql(sql, 1_000).expect("plan");
        progress.record_rows_scanned(250_000);
        progress.enter_stage_kind(StageKind::Aggregate, 2_500);
        let (mid_stages, mid_tl) = progress.snapshot(4_500);
        assert_eq!(mid_stages[0].status, PlanStageStatus::Complete);
        assert_eq!(mid_stages[2].status, PlanStageStatus::Running);
        assert_eq!(mid_tl.len(), 4);

        progress.finish(5_000, 1, false);
        let (done_stages, done_tl) = progress.snapshot(6_000);
        assert!(done_stages
            .iter()
            .all(|s| s.status == PlanStageStatus::Complete));
        assert_eq!(done_stages[3].records_written, 1);
        let last = done_tl.last().expect("final sample");
        assert_eq!(last.pending_units, 0);
        assert_eq!(last.active_units, 0);
    }

    #[test]
    fn skips_non_query_ddl_and_scripts() {
        assert!(QueryProgress::from_sql("CREATE SCHEMA ds", 0).is_none());
        assert!(QueryProgress::from_sql("SELECT 1; SELECT 2", 0).is_none());
    }
}
