use std::collections::BTreeMap;
use std::sync::Arc;

use crate::ast::{
    Expr, Ident, InTarget, ObjectName, Query, Select, SelectItem, SetExpr, Statement, TableFactor,
    TableWithJoins,
};
use crate::catalog::{Catalog, DatasetMeta, ForkMergeStatus, JobInfoProvider, TableMeta, TableRef};
use crate::error::{BqError, BqResult};
use crate::parser::{parse_expr, parse_query, parse_script_with_spans, parse_statement};
use crate::storage::{Row, StorageEngine};
use crate::types::BqValue;

use super::context::{ExecContext, GovernanceConfig, ScriptBindings};
use super::ddl::execute_ddl_with_bindings;
use super::dml::execute_dml_with_bindings;
use super::query::execute_query;
use super::result::QueryResult;
use super::script::{
    execute_script_stmts, execute_spanned_script_with_observer, ScriptStatementObserver,
};

/// Embedded `BigQuery` (`GoogleSQL`) engine with copy-on-write isolation.
#[derive(Debug, Clone)]
pub struct Engine {
    catalog: Catalog,
    storage: StorageEngine,
    governance: GovernanceConfig,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    #[must_use]
    pub fn new() -> Self {
        Self::with_project("local")
    }

    #[must_use]
    pub fn with_project(default_project: impl Into<String>) -> Self {
        Self {
            catalog: Catalog::new(default_project),
            storage: StorageEngine::new(),
            governance: GovernanceConfig::default(),
        }
    }

    #[must_use]
    pub fn with_compressed_memory(
        default_project: impl Into<String>,
        cache_max_bytes: usize,
    ) -> Self {
        Self {
            catalog: Catalog::new(default_project),
            storage: StorageEngine::with_compressed_memory(cache_max_bytes),
            governance: GovernanceConfig::default(),
        }
    }

    #[must_use]
    pub fn with_chunk_store(
        default_project: impl Into<String>,
        store: Arc<dyn crate::storage::ChunkStore>,
    ) -> Self {
        Self {
            catalog: Catalog::new(default_project),
            storage: StorageEngine::with_chunk_store(store),
            governance: GovernanceConfig::default(),
        }
    }

    pub fn set_session_user(&mut self, user: impl Into<String>) {
        self.governance.session_user = user.into();
    }

    pub fn set_session_roles(&mut self, roles: Vec<String>) {
        self.governance.session_roles = roles;
    }

    pub fn set_enforce_column_masking(&mut self, enforce: bool) {
        self.governance.enforce_column_masking = enforce;
    }

    pub fn set_query_progress(&mut self, progress: Option<Arc<super::query_plan::QueryProgress>>) {
        self.governance.progress = progress;
    }

    /// Sets or clears the cooperative cancellation flag checked during query/DML/script execution.
    pub fn set_cancel_flag(&mut self, cancel: Option<Arc<std::sync::atomic::AtomicBool>>) {
        self.governance.cancel = cancel;
    }

    pub fn set_masking_policy(
        &mut self,
        policy_tag: impl Into<String>,
        mask_value: Option<BqValue>,
    ) {
        self.governance
            .masking_policies
            .insert(policy_tag.into(), mask_value);
    }

    pub fn set_job_provider(&mut self, provider: Arc<dyn JobInfoProvider>) {
        self.governance.job_provider = Some(provider);
    }

    /// Controls whether non-`gs://` local file URIs are permitted in `LOAD`/`EXTERNAL`/`EXPORT`.
    pub const fn set_allow_local_file_uris(&mut self, allow: bool) {
        self.governance.allow_local_file_uris = allow;
    }

    /// Returns whether non-`gs://` local file URIs are currently permitted.
    #[must_use]
    pub const fn allow_local_file_uris(&self) -> bool {
        self.governance.allow_local_file_uris
    }

    /// Sets the soft byte cap for materialized join/product buffers (`0` disables).
    pub const fn set_max_materialized_bytes(&mut self, bytes: usize) {
        self.governance.max_materialized_bytes = bytes;
    }

    /// Sets the session default time zone (`@@time_zone`, default `"UTC"`).
    pub fn set_default_time_zone(&mut self, tz: &str) -> BqResult<()> {
        let parsed = crate::types::BqTimezone::parse(tz)?;
        tz.trim().clone_into(&mut self.governance.default_time_zone);
        self.governance.default_tz = parsed;
        Ok(())
    }

    /// Returns the current session default time zone (`@@time_zone`).
    #[must_use]
    pub fn default_time_zone(&self) -> &str {
        &self.governance.default_time_zone
    }

    /// Creates an O(1) copy-on-write isolated fork for parallel tests or ephemeral branching.
    #[must_use]
    pub fn fork_isolated(&self) -> Self {
        self.clone()
    }

    /// Atomically merges `fork` (which diverged from `base`) onto `self` at per-object
    /// granularity. Returns [`ForkMergeStatus::Unchanged`] if `fork` made no catalog or storage
    /// changes, [`ForkMergeStatus::Merged`] if changes merged cleanly, or
    /// [`ForkMergeStatus::Conflict`] if a concurrent writer modified one of the same objects.
    pub fn try_merge_fork(&mut self, base: &Self, fork: &Self) -> ForkMergeStatus {
        let Some((merged_cat, cat_changed)) =
            self.catalog.try_merge_fork(&base.catalog, &fork.catalog)
        else {
            return ForkMergeStatus::Conflict;
        };
        let Some((merged_storage, storage_changed)) =
            self.storage.try_merge_fork(&base.storage, &fork.storage)
        else {
            return ForkMergeStatus::Conflict;
        };
        if !cat_changed && !storage_changed {
            return ForkMergeStatus::Unchanged;
        }
        self.catalog = merged_cat;
        self.storage = merged_storage;
        ForkMergeStatus::Merged
    }

    #[cfg(feature = "persistence")]
    pub fn open_persistent(
        path: &std::path::Path,
        default_project: impl Into<String>,
    ) -> BqResult<Self> {
        let proj = default_project.into();
        match crate::storage::persist::load_snapshot(path)? {
            Some((catalog, storage)) => Ok(Self {
                catalog,
                storage,
                governance: GovernanceConfig::default(),
            }),
            None => Ok(Self::with_project(proj)),
        }
    }

    #[cfg(feature = "persistence")]
    pub fn from_persist_handle(
        handle: &mut crate::storage::persist::PersistHandle,
        default_project: impl Into<String>,
    ) -> BqResult<Self> {
        let proj = default_project.into();
        match handle.load_snapshot()? {
            Some((catalog, storage)) => Ok(Self {
                catalog,
                storage,
                governance: GovernanceConfig::default(),
            }),
            None => Ok(Self::with_chunk_store(proj, handle.make_chunk_store())),
        }
    }

    #[cfg(feature = "persistence")]
    fn catalog_for_persist(&self) -> std::borrow::Cow<'_, Catalog> {
        if self.catalog.has_ephemeral_datasets() {
            std::borrow::Cow::Owned(self.catalog.without_ephemeral())
        } else {
            std::borrow::Cow::Borrowed(&self.catalog)
        }
    }

    #[cfg(feature = "persistence")]
    pub fn save_to_persist_handle(
        &self,
        handle: &mut crate::storage::persist::PersistHandle,
    ) -> BqResult<()> {
        let cat = self.catalog_for_persist();
        handle.save_incremental(&cat, &self.storage)
    }

    #[cfg(feature = "persistence")]
    pub fn save_persistent(&self, path: &std::path::Path) -> BqResult<()> {
        let cat = self.catalog_for_persist();
        crate::storage::persist::save_snapshot(path, &cat, &self.storage)
    }

    #[cfg(feature = "persistence")]
    pub fn save_persistent_incremental(
        &self,
        path: &std::path::Path,
        cache: &mut crate::storage::persist::PersistCache,
    ) -> BqResult<()> {
        let cat = self.catalog_for_persist();
        crate::storage::persist::save_snapshot_incremental(path, &cat, &self.storage, cache)
    }

    /// Loads the pre-bundled `bqutil.fn.*` community UDFs into an ephemeral
    /// `bqutil.fn` dataset. Returns the number of registered UDFs.
    pub fn load_bqutil(&mut self) -> BqResult<usize> {
        crate::bqutil::load_into(self)
    }

    #[must_use]
    pub const fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    pub const fn catalog_mut(&mut self) -> &mut Catalog {
        &mut self.catalog
    }

    #[must_use]
    pub const fn storage(&self) -> &StorageEngine {
        &self.storage
    }

    pub const fn storage_mut(&mut self) -> &mut StorageEngine {
        &mut self.storage
    }

    pub fn create_dataset(&mut self, project: &str, dataset: &str) -> BqResult<()> {
        self.catalog
            .create_dataset(project, DatasetMeta::new(dataset, "US"), false)
    }

    pub fn create_table(&mut self, tref: &TableRef, meta: TableMeta) -> BqResult<()> {
        let canonical = self.catalog.canonical_table_ref(tref);
        self.catalog.put_table(&canonical, meta, false, false)?;
        self.storage.create_table(&canonical);
        Ok(())
    }

    pub fn insert_rows(&mut self, tref: &TableRef, rows: Vec<Row>) -> BqResult<()> {
        let canonical = self.catalog.canonical_table_ref(tref);
        let _ = self.catalog.get_writable_table(&canonical)?;
        self.storage.insert_rows(&canonical, rows)
    }

    pub fn insert_rows_at(
        &mut self,
        tref: &TableRef,
        rows: Vec<Row>,
        at: chrono::DateTime<chrono::Utc>,
    ) -> BqResult<()> {
        let canonical = self.catalog.canonical_table_ref(tref);
        let _ = self.catalog.get_writable_table(&canonical)?;
        self.storage.insert_rows_at(&canonical, rows, at)
    }

    /// Projects and filters an in-memory [`QueryResult`] using `GoogleSQL` column names and `WHERE` predicate.
    pub fn project_and_filter_result(
        &self,
        qr: &QueryResult,
        selected_fields: &[String],
        row_restriction: &str,
    ) -> BqResult<QueryResult> {
        let _tz_guard = crate::types::DefaultTzGuard::enter(self.governance.default_tz);
        let mut ctx = ExecContext::new(&self.catalog, &self.storage);
        ctx.governance = self.governance.clone();
        ctx.ctes.insert(
            "__src".to_owned(),
            crate::executor::context::CteData::in_memory(qr.clone()),
        );
        let table_name = ObjectName {
            parts: vec![Ident::unquoted("__src")],
        };
        let q = build_projected_filtered_query(table_name, selected_fields, row_restriction)?;
        execute_query(&q, &ctx)
    }

    /// Projects and filters a catalog table using `GoogleSQL` column names and `WHERE` predicate
    /// without string-interpolating SQL.
    pub fn project_and_filter_table(
        &self,
        tref: &TableRef,
        selected_fields: &[String],
        row_restriction: &str,
    ) -> BqResult<QueryResult> {
        let _tz_guard = crate::types::DefaultTzGuard::enter(self.governance.default_tz);
        let canonical = self.catalog.canonical_table_ref(tref);
        let _ = self.catalog.get_table(&canonical)?;
        let mut ctx = ExecContext::new(&self.catalog, &self.storage);
        ctx.governance = self.governance.clone();
        let table_name = ObjectName {
            parts: vec![
                Ident::quoted(&canonical.project),
                Ident::quoted(&canonical.dataset),
                Ident::quoted(&canonical.table),
            ],
        };
        let q = build_projected_filtered_query(table_name, selected_fields, row_restriction)?;
        execute_query(&q, &ctx)
    }

    /// Executes a read-only `GoogleSQL` query (`SELECT`, `WITH`, `FROM`).
    pub fn query(&self, sql: &str) -> BqResult<QueryResult> {
        self.query_with_params(sql, &BTreeMap::new(), &[])
    }

    /// Executes a read-only `GoogleSQL` query with named (`@p`) and positional (`?`) parameters.
    pub fn query_with_params(
        &self,
        sql: &str,
        params: &BTreeMap<String, BqValue>,
        positional: &[BqValue],
    ) -> BqResult<QueryResult> {
        let _tz_guard = crate::types::DefaultTzGuard::enter(self.governance.default_tz);
        let q = parse_query(sql)?;
        let mut ctx = ExecContext::new(&self.catalog, &self.storage);
        ctx.params = params.clone();
        ctx.positional_params = positional.to_vec();
        ctx.governance = self.governance.clone();
        execute_query(&q, &ctx)
    }

    /// Executes a single `GoogleSQL` statement.
    /// Prepares a non-temp standard `CREATE [OR REPLACE] TABLE ... AS SELECT ...` statement
    /// lock-free on a read snapshot so callers only hold a write lock during [`Self::commit_prepared_ctas`].
    pub fn prepare_ctas_with_params(
        &self,
        stmt: &crate::ast::CreateTableStmt,
        named_params: &BTreeMap<String, BqValue>,
        positional_params: &[BqValue],
    ) -> BqResult<super::ddl::PreparedCtas> {
        let _tz_guard = crate::types::DefaultTzGuard::enter(self.governance.default_tz);
        let bindings = ScriptBindings {
            vars: None,
            params: Some(named_params),
            positional: positional_params,
            allow_local_file_uris: self.governance.allow_local_file_uris,
            cancel: self.governance.cancel.as_ref(),
        };
        super::ddl::prepare_ctas_table(stmt, &self.catalog, &self.storage, bindings)
    }

    /// Prepares an `EXPORT DATA` statement lock-free on a read snapshot so the server layer can
    /// asynchronously upload the serialized payload through the GCS bridge.
    pub fn prepare_export_data_with_params(
        &self,
        stmt: &crate::ast::ExportDataStmt,
        named_params: &BTreeMap<String, BqValue>,
        positional_params: &[BqValue],
    ) -> BqResult<super::ddl::PreparedExportData> {
        let _tz_guard = crate::types::DefaultTzGuard::enter(self.governance.default_tz);
        let bindings = ScriptBindings {
            vars: None,
            params: Some(named_params),
            positional: positional_params,
            allow_local_file_uris: self.governance.allow_local_file_uris,
            cancel: self.governance.cancel.as_ref(),
        };
        super::ddl::prepare_export_data(stmt, &self.catalog, &self.storage, bindings)
    }

    /// Atomically commits a [`super::ddl::PreparedCtas`] into this engine.
    pub fn commit_prepared_ctas(
        &mut self,
        prepared: super::ddl::PreparedCtas,
    ) -> BqResult<QueryResult> {
        super::ddl::commit_prepared_ctas(prepared, &mut self.catalog, &mut self.storage)
    }

    pub fn exec(&mut self, sql: &str) -> BqResult<QueryResult> {
        let _tz_guard = crate::types::DefaultTzGuard::enter(self.governance.default_tz);
        let stmt = parse_statement(sql)?;
        if let Statement::Query(q) = stmt {
            let mut ctx = ExecContext::new(&self.catalog, &self.storage);
            ctx.governance = self.governance.clone();
            return execute_query(&q, &ctx);
        }
        let bindings = ScriptBindings {
            allow_local_file_uris: self.governance.allow_local_file_uris,
            cancel: self.governance.cancel.as_ref(),
            ..ScriptBindings::default()
        };
        if let Some(res) =
            execute_ddl_with_bindings(&stmt, &mut self.catalog, &mut self.storage, bindings)?
        {
            return Ok(res);
        }
        if let Some(res) =
            execute_dml_with_bindings(&stmt, &self.catalog, &mut self.storage, bindings)?
        {
            return Ok(res);
        }
        if let Statement::Set(ref set_stmt) = stmt {
            if !set_stmt.parenthesized
                && set_stmt.targets.len() == 1
                && set_stmt
                    .targets
                    .first()
                    .is_some_and(|t| t.value.eq_ignore_ascii_case("@@time_zone"))
            {
                let mut ctx = ExecContext::new(&self.catalog, &self.storage);
                ctx.governance = self.governance.clone();
                let val = super::evaluator::eval_expr(
                    &set_stmt.value,
                    &super::context::EvalRow::default(),
                    &ctx,
                )?;
                let BqValue::String(tz_s) = val else {
                    return Err(BqError::query("@@time_zone must be a STRING"));
                };
                self.set_default_time_zone(&tz_s)?;
                return Ok(QueryResult::empty());
            }
        }
        execute_script_stmts(&[stmt], &mut self.catalog, &mut self.storage)
    }

    /// Drops all temporary tables and routines stored in the ephemeral `__temp` dataset.
    pub fn clear_temp_objects(&mut self) {
        let default_proj = self.catalog.default_project().to_owned();
        let _ = self
            .catalog
            .drop_dataset(&default_proj, "__temp", true, true);
        self.storage.drop_dataset(&default_proj, "__temp");
    }

    /// Executes a multi-statement `GoogleSQL` script (`DECLARE`, `IF`, `LOOP`, `BEGIN...EXCEPTION`, etc.).
    pub fn exec_script(&mut self, sql: &str) -> BqResult<QueryResult> {
        self.exec_script_with_params(sql, &BTreeMap::new(), &[])
    }

    /// Executes a multi-statement `GoogleSQL` script with named (`@p`) and positional (`?`) parameters.
    pub fn exec_script_with_params(
        &mut self,
        sql: &str,
        params: &BTreeMap<String, BqValue>,
        positional: &[BqValue],
    ) -> BqResult<QueryResult> {
        self.exec_script_with_params_and_observer(sql, params, positional, None)
    }

    /// Executes a multi-statement `GoogleSQL` script with parameters and an optional statement
    /// lifecycle observer for tracking `BigQuery` script child jobs.
    pub fn exec_script_with_params_and_observer(
        &mut self,
        sql: &str,
        params: &BTreeMap<String, BqValue>,
        positional: &[BqValue],
        observer: Option<&mut dyn ScriptStatementObserver>,
    ) -> BqResult<QueryResult> {
        let _tz_guard = crate::types::DefaultTzGuard::enter(self.governance.default_tz);
        let stmts = parse_script_with_spans(sql)?;
        let res = execute_spanned_script_with_observer(
            &stmts,
            &mut self.catalog,
            &mut self.storage,
            (params, positional),
            &self.governance,
            observer,
        );
        self.clear_temp_objects();
        res
    }
}

fn build_projected_filtered_query(
    table_name: ObjectName,
    selected_fields: &[String],
    row_restriction: &str,
) -> BqResult<Query> {
    let projection = if selected_fields.is_empty() {
        vec![SelectItem::Wildcard {
            qualifier: None,
            except: Vec::new(),
            replace: Vec::new(),
        }]
    } else {
        let mut items = Vec::with_capacity(selected_fields.len());
        for field in selected_fields {
            if field.is_empty() {
                return Err(BqError::invalid_argument(
                    "selected_fields entries must be non-empty",
                ));
            }
            items.push(SelectItem::Expr {
                expr: Box::new(Expr::Ident(Ident::quoted(field))),
                alias: None,
            });
        }
        items
    };
    let where_clause = if row_restriction.trim().is_empty() {
        None
    } else {
        let expr = parse_expr(row_restriction)?;
        validate_row_restriction_expr(&expr)?;
        Some(expr)
    };
    Ok(Query {
        with: None,
        body: SetExpr::Select(Box::new(Select {
            distinct: false,
            as_kind: None,
            projection,
            from: vec![TableWithJoins {
                relation: TableFactor::Table {
                    name: table_name,
                    alias: None,
                    system_time: None,
                    tablesample_percent: None,
                },
                joins: Vec::new(),
            }],
            where_clause,
            group_by: None,
            having: None,
            qualify: None,
            window: Vec::new(),
        })),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        pipe_ops: Vec::new(),
    })
}

fn validate_in_target(target: &InTarget) -> BqResult<()> {
    match target {
        InTarget::List(items) => {
            for item in items {
                validate_row_restriction_expr(item)?;
            }
            Ok(())
        }
        InTarget::Unnest(e) => validate_row_restriction_expr(e),
        InTarget::Subquery(_) => Err(BqError::invalid_argument(
            "Subqueries are not allowed in row_restriction",
        )),
    }
}

fn validate_opt_expr(expr: Option<&Expr>) -> BqResult<()> {
    expr.map_or(Ok(()), validate_row_restriction_expr)
}

fn validate_row_restriction_expr(expr: &Expr) -> BqResult<()> {
    match expr {
        Expr::Subquery(_) | Expr::Exists(_) | Expr::ArraySubquery(_) => Err(
            BqError::invalid_argument("Subqueries are not allowed in row_restriction"),
        ),
        Expr::Literal(_)
        | Expr::Ident(_)
        | Expr::CompoundIdent(_)
        | Expr::Parameter(_)
        | Expr::PositionalParam(_)
        | Expr::SystemVar(_)
        | Expr::Star
        | Expr::QualifiedStar(_) => Ok(()),
        Expr::ExprStar(e)
        | Expr::Unary { expr: e, .. }
        | Expr::Is { expr: e, .. }
        | Expr::FieldAccess { expr: e, .. }
        | Expr::Interval { value: e, .. }
        | Expr::Lambda { body: e, .. }
        | Expr::Grouped(e) => validate_row_restriction_expr(e),
        Expr::Binary { left, right, .. }
        | Expr::Like {
            expr: left,
            pattern: right,
            ..
        }
        | Expr::Subscript {
            expr: left,
            index: right,
            ..
        }
        | Expr::RangeLiteral {
            start: left,
            end: right,
            ..
        } => {
            validate_row_restriction_expr(left)?;
            validate_row_restriction_expr(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            validate_row_restriction_expr(expr)?;
            validate_row_restriction_expr(low)?;
            validate_row_restriction_expr(high)
        }
        Expr::In { expr, target, .. } | Expr::LikeQuantified { expr, target, .. } => {
            validate_row_restriction_expr(expr)?;
            validate_in_target(target)
        }
        Expr::Cast {
            expr,
            format,
            time_zone,
            ..
        } => validate_expr_triple(expr, format.as_deref(), time_zone.as_deref()),
        Expr::Extract {
            expr, time_zone, ..
        } => validate_expr_triple(expr, time_zone.as_deref(), None),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => validate_case_restriction(operand.as_deref(), whens, else_result.as_deref()),
        Expr::Function(fc) => validate_fn_restriction(fc),
        Expr::ArrayLiteral { elements, .. } => {
            elements.iter().try_for_each(validate_row_restriction_expr)
        }
        Expr::StructLiteral { fields, .. } => fields
            .iter()
            .try_for_each(|f| validate_row_restriction_expr(&f.expr)),
        Expr::WithExpr { bindings, body } => validate_with_restriction(bindings, body),
    }
}

fn validate_fn_restriction(fc: &crate::ast::FunctionCall) -> BqResult<()> {
    if fc.over.is_some() {
        return Err(BqError::invalid_argument(
            "Window functions are not allowed in row_restriction",
        ));
    }
    fc.args
        .iter()
        .try_for_each(|a| validate_row_restriction_expr(&a.expr))?;
    fc.order_by
        .iter()
        .try_for_each(|ob| validate_row_restriction_expr(&ob.expr))?;
    if let Some((_, ref having_expr)) = fc.having {
        validate_row_restriction_expr(having_expr)?;
    }
    validate_opt_expr(fc.limit.as_deref())
}

fn validate_expr_triple(a: &Expr, b: Option<&Expr>, c: Option<&Expr>) -> BqResult<()> {
    validate_row_restriction_expr(a)?;
    validate_opt_expr(b)?;
    validate_opt_expr(c)
}

fn validate_with_restriction(bindings: &[(Ident, Expr)], body: &Expr) -> BqResult<()> {
    bindings
        .iter()
        .try_for_each(|(_, e)| validate_row_restriction_expr(e))?;
    validate_row_restriction_expr(body)
}

fn validate_case_restriction(
    operand: Option<&Expr>,
    whens: &[crate::ast::WhenBranch],
    else_result: Option<&Expr>,
) -> BqResult<()> {
    if let Some(op) = operand {
        validate_row_restriction_expr(op)?;
    }
    for w in whens {
        validate_row_restriction_expr(&w.condition)?;
        validate_row_restriction_expr(&w.result)?;
    }
    if let Some(el) = else_result {
        validate_row_restriction_expr(el)?;
    }
    Ok(())
}
