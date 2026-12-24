use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::catalog::{Catalog, JobInfoProvider};
use crate::storage::{Row, StorageEngine, TableSnapshot, TempChunkArena};
use crate::types::BqValue;

use super::evaluator::SubqueryCache;
use super::result::{QueryColumn, QueryResult};

pub(super) use super::row::{ColMeta, ColSlot, EvalRow, RowBinding, RowRef, RowSchema};

/// Borrowed outer row entry with optional access tracking for uncorrelated subquery caching.
#[derive(Debug, Clone, Copy)]
pub(super) struct OuterRow<'a> {
    pub row: &'a EvalRow,
    pub touched: Option<&'a Cell<bool>>,
}

impl OuterRow<'_> {
    #[inline]
    pub(super) fn mark_touched(&self) {
        if let Some(flag) = self.touched {
            flag.set(true);
        }
    }
}

/// Borrowed script variables and query parameters passed into DDL/DML execution.
#[derive(Debug, Clone, Copy)]
pub(in crate::executor) struct ScriptBindings<'a> {
    pub vars: Option<&'a BTreeMap<String, BqValue>>,
    pub params: Option<&'a BTreeMap<String, BqValue>>,
    pub positional: &'a [BqValue],
    pub allow_local_file_uris: bool,
    pub cancel: Option<&'a Arc<AtomicBool>>,
}

impl Default for ScriptBindings<'_> {
    fn default() -> Self {
        Self {
            vars: None,
            params: None,
            positional: &[],
            allow_local_file_uris: true,
            cancel: None,
        }
    }
}

/// Default soft cap (512 MiB) on materialized join / cross-product buffers before failing
/// cleanly with a resource-exceeded error instead of letting the process be OOM-killed.
const DEFAULT_MAX_MATERIALIZED_BYTES: usize = 512 * 1024 * 1024;

/// Session governance and metadata provider configuration shared between [`crate::Engine`] and [`ExecContext`].
#[derive(Debug, Clone)]
pub(in crate::executor) struct GovernanceConfig {
    pub session_user: String,
    pub session_roles: Vec<String>,
    pub enforce_column_masking: bool,
    pub masking_policies: BTreeMap<String, Option<BqValue>>,
    pub job_provider: Option<Arc<dyn JobInfoProvider>>,
    pub default_time_zone: String,
    pub default_tz: crate::types::BqTimezone,
    pub allow_local_file_uris: bool,
    pub max_materialized_bytes: usize,
    pub progress: Option<Arc<super::query_plan::QueryProgress>>,
    pub cancel: Option<Arc<AtomicBool>>,
}

impl Default for GovernanceConfig {
    fn default() -> Self {
        Self {
            session_user: "local@bq-lite.invalid".to_owned(),
            session_roles: Vec::new(),
            enforce_column_masking: false,
            masking_policies: BTreeMap::new(),
            job_provider: None,
            default_time_zone: "UTC".to_owned(),
            default_tz: crate::types::BqTimezone::Utc,
            allow_local_file_uris: true,
            max_materialized_bytes: DEFAULT_MAX_MATERIALIZED_BYTES,
            progress: None,
            cancel: None,
        }
    }
}

pub(super) const MAX_SQL_NESTING_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FrameKind {
    Udf,
    Tvf,
    View,
}

impl FrameKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Udf => "SQL UDF",
            Self::Tvf => "table function",
            Self::View => "view",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FrameKey {
    kind: FrameKind,
    name: String,
}

impl FrameKey {
    pub(super) fn udf(tref: &crate::catalog::TableRef) -> Self {
        Self {
            kind: FrameKind::Udf,
            name: format!("{}.{}.{}", tref.project, tref.dataset, tref.table),
        }
    }

    pub(super) fn tvf(tref: &crate::catalog::TableRef) -> Self {
        Self {
            kind: FrameKind::Tvf,
            name: format!("{}.{}.{}", tref.project, tref.dataset, tref.table),
        }
    }

    pub(super) fn view(tref: &crate::catalog::TableRef) -> Self {
        Self {
            kind: FrameKind::View,
            name: format!("{}.{}.{}", tref.project, tref.dataset, tref.table),
        }
    }
}

#[derive(Debug)]
pub(super) struct FrameGuard<'a> {
    frames: &'a RefCell<Vec<FrameKey>>,
}

impl Drop for FrameGuard<'_> {
    fn drop(&mut self) {
        self.frames.borrow_mut().pop();
    }
}

/// CTE storage representation: small CTEs stay directly in RAM while large CTEs spill
/// chunk-by-chunk into a query-scoped [`TempChunkArena`] that cleans up automatically on drop.
#[derive(Debug, Clone)]
pub(in crate::executor) enum CteData {
    InMemory(Arc<QueryResult>),
    Chunked {
        columns: Arc<[QueryColumn]>,
        snapshot: Arc<TableSnapshot>,
        arena: Arc<TempChunkArena>,
    },
}

impl CteData {
    #[must_use]
    pub(in crate::executor) fn in_memory(qr: QueryResult) -> Self {
        Self::InMemory(Arc::new(qr))
    }

    #[must_use]
    pub(in crate::executor) fn columns(&self) -> &[QueryColumn] {
        match self {
            Self::InMemory(qr) => &qr.columns,
            Self::Chunked { columns, .. } => columns,
        }
    }

    #[must_use]
    pub(in crate::executor) fn build_schema(&self, alias: Option<&str>) -> Arc<RowSchema> {
        let qual: Option<Arc<str>> = alias.map(Arc::from);
        let metas: Vec<ColMeta> = self
            .columns()
            .iter()
            .map(|c| ColMeta {
                qualifier: qual.clone(),
                name: Arc::from(c.name.as_str()),
                ty: c.ty.clone(),
                is_range_var: false,
            })
            .collect();
        RowSchema::from_cols(metas)
    }

    #[must_use]
    pub(in crate::executor) fn to_eval_rows(&self, alias: Option<&str>) -> Vec<EvalRow> {
        match self {
            Self::InMemory(qr) => EvalRow::from_query_result(alias, qr),
            Self::Chunked {
                snapshot, arena, ..
            } => {
                let schema = self.build_schema(alias);
                let mut out = Vec::with_capacity(snapshot.len());
                for chunk in snapshot.scan_chunks(arena.as_ref()).flatten() {
                    for row in &chunk.rows {
                        out.push(EvalRow::from_schema(Arc::clone(&schema), row.clone()));
                    }
                }
                out
            }
        }
    }

    pub(in crate::executor) fn for_each_row_slice(
        &self,
        mut f: impl FnMut(&Row) -> crate::error::BqResult<bool>,
    ) -> crate::error::BqResult<()> {
        match self {
            Self::InMemory(qr) => {
                for row in &qr.rows {
                    if !f(row)? {
                        break;
                    }
                }
            }
            Self::Chunked {
                snapshot, arena, ..
            } => {
                for chunk_res in snapshot.scan_chunks(arena.as_ref()) {
                    let chunk = chunk_res?;
                    for row in &chunk.rows {
                        if !f(row)? {
                            return Ok(());
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// Execution context passed down through queries and expressions.
#[derive(Debug)]
pub(super) struct ExecContext<'a> {
    pub catalog: &'a Catalog,
    pub storage: &'a StorageEngine,
    pub ctes: BTreeMap<String, CteData>,
    pub params: BTreeMap<String, BqValue>,
    pub positional_params: Vec<BqValue>,
    pub vars: BTreeMap<String, BqValue>,
    /// Declared types of script variables, used when the value is NULL.
    pub var_types: BTreeMap<String, crate::types::BqType>,
    pub sys_vars: BTreeMap<String, BqValue>,
    pub outer_rows: Vec<OuterRow<'a>>,
    pub now: DateTime<Utc>,
    pub governance: GovernanceConfig,
    pub impure: Option<&'a Cell<bool>>,
    pub subquery_cache: RefCell<SubqueryCache>,
    pub active_frames: RefCell<Vec<FrameKey>>,
}

impl<'a> ExecContext<'a> {
    #[must_use]
    pub(super) fn new(catalog: &'a Catalog, storage: &'a StorageEngine) -> Self {
        Self {
            catalog,
            storage,
            ctes: BTreeMap::new(),
            params: BTreeMap::new(),
            positional_params: Vec::new(),
            vars: BTreeMap::new(),
            var_types: BTreeMap::new(),
            sys_vars: BTreeMap::new(),
            outer_rows: Vec::new(),
            now: Utc::now(),
            governance: GovernanceConfig::default(),
            impure: None,
            subquery_cache: RefCell::new(SubqueryCache::default()),
            active_frames: RefCell::new(Vec::new()),
        }
    }

    pub(super) fn enter_frame(&self, key: FrameKey) -> crate::error::BqResult<FrameGuard<'_>> {
        let mut frames = self.active_frames.borrow_mut();
        if frames.contains(&key) {
            return Err(crate::error::BqError::query(format!(
                "Recursive {} reference detected: '{}'",
                key.kind.label(),
                key.name
            )));
        }
        if frames.len() >= MAX_SQL_NESTING_DEPTH {
            return Err(crate::error::BqError::query(format!(
                "Exceeded maximum {} nesting depth ({MAX_SQL_NESTING_DEPTH}) while evaluating '{}'",
                key.kind.label(),
                key.name
            )));
        }
        frames.push(key);
        Ok(FrameGuard {
            frames: &self.active_frames,
        })
    }

    #[inline]
    pub(super) fn mark_impure(&self) {
        if let Some(flag) = self.impure {
            flag.set(true);
        }
    }

    #[inline]
    pub(super) fn record_rows_scanned(&self, n: u64) {
        if let Some(ref p) = self.governance.progress {
            p.record_rows_scanned(n);
        }
    }

    #[inline]
    pub(super) fn enter_stage_kind(&self, kind: super::query_plan::StageKind) {
        if let Some(ref p) = self.governance.progress {
            p.enter_stage_kind(kind, Utc::now().timestamp_millis());
        }
    }

    #[inline]
    pub(super) fn check_cancelled(&self) -> crate::error::BqResult<()> {
        if self
            .governance
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
        {
            return Err(crate::error::BqError::stopped(
                "Job execution was cancelled: User requested cancellation",
            ));
        }
        Ok(())
    }

    #[must_use]
    pub(super) fn with_bindings(
        catalog: &'a Catalog,
        storage: &'a StorageEngine,
        bindings: ScriptBindings<'_>,
    ) -> Self {
        let mut ctx = Self::new(catalog, storage);
        if let Some(v) = bindings.vars {
            ctx.vars.clone_from(v);
        }
        if let Some(p) = bindings.params {
            ctx.params.clone_from(p);
        }
        ctx.positional_params = bindings.positional.to_vec();
        ctx.governance.allow_local_file_uris = bindings.allow_local_file_uris;
        ctx.governance.cancel = bindings.cancel.cloned();
        ctx
    }

    #[must_use]
    pub(super) fn resolve_param(&self, name: &str) -> Option<&BqValue> {
        self.params.get(name).or_else(|| {
            self.params
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v)
        })
    }

    #[must_use]
    pub(super) fn without_outer(&self) -> ExecContext<'_> {
        ExecContext {
            catalog: self.catalog,
            storage: self.storage,
            ctes: self.ctes.clone(),
            params: self.params.clone(),
            positional_params: self.positional_params.clone(),
            vars: self.vars.clone(),
            var_types: self.var_types.clone(),
            sys_vars: self.sys_vars.clone(),
            outer_rows: Vec::new(),
            now: self.now,
            governance: self.governance.clone(),
            impure: self.impure,
            subquery_cache: RefCell::new(SubqueryCache::default()),
            active_frames: RefCell::new(self.active_frames.borrow().clone()),
        }
    }

    #[must_use]
    pub(super) fn with_outer<'b>(&'b self, outer: &'b EvalRow) -> ExecContext<'b> {
        let mut outer_rows = self.outer_rows.clone();
        outer_rows.push(OuterRow {
            row: outer,
            touched: None,
        });
        ExecContext {
            catalog: self.catalog,
            storage: self.storage,
            ctes: self.ctes.clone(),
            params: self.params.clone(),
            positional_params: self.positional_params.clone(),
            vars: self.vars.clone(),
            var_types: self.var_types.clone(),
            sys_vars: self.sys_vars.clone(),
            outer_rows,
            now: self.now,
            governance: self.governance.clone(),
            impure: self.impure,
            subquery_cache: RefCell::new(SubqueryCache::default()),
            active_frames: RefCell::new(self.active_frames.borrow().clone()),
        }
    }

    #[must_use]
    pub(super) fn with_impure_tracker<'b>(&'b self, impure: &'b Cell<bool>) -> ExecContext<'b> {
        ExecContext {
            catalog: self.catalog,
            storage: self.storage,
            ctes: self.ctes.clone(),
            params: self.params.clone(),
            positional_params: self.positional_params.clone(),
            vars: self.vars.clone(),
            var_types: self.var_types.clone(),
            sys_vars: self.sys_vars.clone(),
            outer_rows: self.outer_rows.clone(),
            now: self.now,
            governance: self.governance.clone(),
            impure: Some(impure),
            subquery_cache: RefCell::new(SubqueryCache::default()),
            active_frames: RefCell::new(self.active_frames.borrow().clone()),
        }
    }

    /// Checks whether materializing `row_count` rows of `ncols` columns would exceed the
    /// configured materialization memory cap, returning a resource-exceeded error instead of OOM.
    pub(crate) fn check_materialized_rows(
        &self,
        row_count: usize,
        ncols: usize,
        op: &str,
    ) -> crate::error::BqResult<()> {
        let limit = self.governance.max_materialized_bytes;
        if limit == 0 || row_count == 0 {
            return Ok(());
        }
        let per_row =
            size_of::<EvalRow>().saturating_add(ncols.saturating_mul(size_of::<BqValue>()));
        let est_bytes = row_count.saturating_mul(per_row);
        if est_bytes > limit {
            return Err(crate::error::BqError::query(format!(
                "Resources exceeded during query execution: {op} requires ~{} ({row_count} rows), \
                 exceeding the {} materialization limit",
                format_byte_budget(est_bytes),
                format_byte_budget(limit),
            )));
        }
        Ok(())
    }

    #[must_use]
    pub(super) fn with_outer_tracked<'b>(
        &'b self,
        outer: &'b EvalRow,
        touched: &'b Cell<bool>,
        impure: &'b Cell<bool>,
    ) -> ExecContext<'b> {
        let mut outer_rows = self.outer_rows.clone();
        outer_rows.push(OuterRow {
            row: outer,
            touched: Some(touched),
        });
        ExecContext {
            catalog: self.catalog,
            storage: self.storage,
            ctes: self.ctes.clone(),
            params: self.params.clone(),
            positional_params: self.positional_params.clone(),
            vars: self.vars.clone(),
            var_types: self.var_types.clone(),
            sys_vars: self.sys_vars.clone(),
            outer_rows,
            now: self.now,
            governance: self.governance.clone(),
            impure: Some(impure),
            subquery_cache: RefCell::new(SubqueryCache::default()),
            active_frames: RefCell::new(self.active_frames.borrow().clone()),
        }
    }
}

fn format_byte_budget(bytes: usize) -> String {
    const MIB: usize = 1024 * 1024;
    const KIB: usize = 1024;
    if bytes >= MIB {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod memory_guard_tests {
    use super::*;
    use crate::catalog::{ColumnSchema, DatasetMeta, TableKind, TableMeta, TableRef};
    use crate::executor::query::{eval_from_clause_public, project_eval_rows_public};
    use crate::executor::result::QueryColumn;
    use crate::parser::parse_query;
    use crate::types::BqType;

    #[test]
    fn hot_row_types_stay_within_size_budgets() {
        assert!(
            size_of::<BqValue>() <= 40,
            "BqValue bloated to {} bytes (budget <= 40)",
            size_of::<BqValue>()
        );
        assert!(
            size_of::<EvalRow>() <= 64,
            "EvalRow bloated to {} bytes (budget <= 64)",
            size_of::<EvalRow>()
        );
        assert!(
            size_of::<RowBinding>() <= 112,
            "RowBinding bloated to {} bytes (budget <= 112)",
            size_of::<RowBinding>()
        );
    }

    #[test]
    fn row_bindings_share_arc_str_metadata_and_ctes_share_arc() {
        let mut catalog = Catalog::new("local");
        catalog
            .create_dataset("local", DatasetMeta::new("ds", "US"), true)
            .unwrap();
        let tref = TableRef::new("local", "ds", "t");
        let now = Utc::now();
        let meta = TableMeta {
            name: "t".to_owned(),
            kind: TableKind::Table,
            columns: vec![
                ColumnSchema::new("id", BqType::Int64),
                ColumnSchema::new("label", BqType::String),
            ],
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
        };
        catalog.put_table(&tref, meta, true, false).unwrap();
        let mut storage = StorageEngine::new();
        storage.create_table(&tref);
        storage
            .insert_rows(
                &tref,
                vec![
                    vec![BqValue::Int64(1), BqValue::String("a".to_owned())],
                    vec![BqValue::Int64(2), BqValue::String("b".to_owned())],
                ],
            )
            .unwrap();

        let mut ctx = ExecContext::new(&catalog, &storage);
        let qr = QueryResult::new(
            vec![QueryColumn::new("id", BqType::Int64)],
            vec![vec![BqValue::Int64(1)], vec![BqValue::Int64(2)]],
        );

        // 1. EvalRow::from_query_result shares Arc<RowSchema> across rows.
        let from_qr = EvalRow::from_query_result(Some("q"), &qr);
        assert!(Arc::ptr_eq(&from_qr[0].schema, &from_qr[1].schema));

        // 2. Concrete table scan & projection share Arc<RowSchema> across rows.
        let parsed = parse_query("SELECT id, label AS lbl FROM ds.t").unwrap();
        let crate::ast::SetExpr::Select(sel) = &parsed.body else {
            panic!("expected SELECT");
        };
        let scanned = eval_from_clause_public(&sel.from, &ctx).unwrap();
        assert!(Arc::ptr_eq(&scanned[0].schema, &scanned[1].schema));
        let projected = project_eval_rows_public(sel, &scanned, &ctx).unwrap();
        assert!(Arc::ptr_eq(&projected[0].schema, &projected[1].schema));

        // 3. ExecContext::with_outer shares Arc<QueryResult> CTEs without deep-cloning.
        ctx.ctes.insert("big".to_owned(), CteData::in_memory(qr));
        let sub = ctx.with_outer(&projected[0]);
        match (ctx.ctes.get("big").unwrap(), sub.ctes.get("big").unwrap()) {
            (CteData::InMemory(a), CteData::InMemory(b)) => assert!(Arc::ptr_eq(a, b)),
            _ => panic!("expected in-memory CTE"),
        }
    }
}
