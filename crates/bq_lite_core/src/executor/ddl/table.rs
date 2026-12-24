use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::Utc;

use crate::ast::{
    AlterTableAction, AlterTableStmt, ColumnDef, CreateTableKind, CreateTableStmt, Expr, Literal,
    OptionEntry, UnaryOp,
};
use crate::catalog::{ColumnSchema, TableKind, TableMeta, TableRef};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, ScriptBindings};
use crate::executor::evaluator::eval_expr;
use crate::executor::output::{fit_column, reject_null_elements};
use crate::executor::query::{execute_query, try_stream_query_rows};
use crate::executor::result::{QueryColumn, QueryResult};
use crate::storage::{StorageEngine, TableSnapshot};
use crate::types::coercion::coerce_value;
use crate::types::BqValue;

pub(super) fn exec_create_table(
    stmt: &CreateTableStmt,
    catalog: &mut crate::catalog::Catalog,
    storage: &mut StorageEngine,
    bindings: ScriptBindings<'_>,
) -> BqResult<QueryResult> {
    let tref = if stmt.temp {
        let parts = stmt.name.normalized_parts();
        let tbl = parts
            .last()
            .ok_or_else(|| BqError::invalid_argument("Invalid TEMP TABLE name"))?;
        let default_proj = catalog.default_project().to_owned();
        let _ = catalog.create_dataset(
            &default_proj,
            crate::catalog::DatasetMeta::new("__temp", "US"),
            true,
        );
        TableRef::new(default_proj, "__temp", tbl)
    } else {
        catalog.resolve_table_name(&stmt.name)?
    };

    match stmt.kind {
        CreateTableKind::Like
        | CreateTableKind::Copy
        | CreateTableKind::Clone
        | CreateTableKind::Snapshot => exec_clone_or_like(stmt, &tref, catalog, storage, bindings),
        CreateTableKind::External => super::external_load::exec_create_external_table(
            stmt, &tref, catalog, storage, bindings,
        ),
        CreateTableKind::Table => {
            exec_standard_create_table(stmt, &tref, catalog, storage, bindings)
        }
    }
}

/// Pre-materialized result of a `CREATE [OR REPLACE] TABLE ... AS SELECT ...` statement
/// prepared lock-free on a read snapshot, ready for a fast atomic commit under the write lock.
#[derive(Debug)]
pub struct PreparedCtas {
    pub(crate) tref: TableRef,
    pub(crate) meta: TableMeta,
    pub(crate) snapshot: TableSnapshot,
    pub(crate) or_replace: bool,
    pub(crate) if_not_exists: bool,
    pub(crate) gc_token: Arc<()>,
}

/// Executes the `AS SELECT ...` query and options of a non-temp standard CTAS statement against a
/// read-only catalog/storage snapshot without holding any engine write lock.
pub(in crate::executor) fn prepare_ctas_table(
    stmt: &CreateTableStmt,
    catalog: &crate::catalog::Catalog,
    storage: &StorageEngine,
    bindings: ScriptBindings<'_>,
) -> BqResult<PreparedCtas> {
    if stmt.temp || stmt.kind != CreateTableKind::Table || stmt.as_query.is_none() {
        return Err(BqError::internal(
            "prepare_ctas_table requires non-temp standard CTAS",
        ));
    }
    let tref = catalog.resolve_table_name(&stmt.name)?;
    // Fail fast if dataset does not exist or table already exists without OR REPLACE / IF NOT EXISTS.
    let ds = catalog.get_dataset(&tref.project, &tref.dataset)?;
    if ds.tables.contains_key(&tref.table) && !stmt.or_replace && !stmt.if_not_exists {
        return Err(BqError::already_exists(format!(
            "Already Exists: Table {}:{}.{}",
            tref.project, tref.dataset, tref.table
        )));
    }
    let mut columns = build_columns(&stmt.columns)?;
    let now = Utc::now();
    let Some(ref query) = stmt.as_query else {
        return Err(BqError::internal("CTAS missing query"));
    };
    let snapshot = materialize_ctas_snapshot(query, &mut columns, now, catalog, storage, bindings)?;
    let options = eval_options(&stmt.options, catalog, storage, bindings)?;
    let primary_key = extract_enforced_pk(&stmt.constraints);
    let meta = build_table_meta(tref.table.clone(), columns, now, options, primary_key, stmt);
    Ok(PreparedCtas {
        tref,
        meta,
        snapshot,
        or_replace: stmt.or_replace,
        if_not_exists: stmt.if_not_exists,
        gc_token: storage.clone_gc_token(),
    })
}

/// Atomically installs a [`PreparedCtas`] into the live catalog and storage engine.
pub(in crate::executor) fn commit_prepared_ctas(
    prepared: PreparedCtas,
    catalog: &mut crate::catalog::Catalog,
    storage: &mut StorageEngine,
) -> BqResult<QueryResult> {
    let PreparedCtas {
        tref,
        meta,
        snapshot,
        or_replace,
        if_not_exists,
        gc_token,
    } = prepared;
    let created = match catalog.put_table(&tref, meta, or_replace, if_not_exists) {
        Ok(created) => created,
        Err(err) => {
            drop(gc_token);
            storage.gc_orphaned_chunks();
            return Err(err);
        }
    };
    if created {
        if or_replace {
            storage.reset_table_snapshot(&tref, snapshot);
        } else {
            storage.replace_table_snapshot(&tref, snapshot);
        }
    }
    drop(gc_token);
    storage.gc_orphaned_chunks();
    Ok(QueryResult::empty())
}

fn extract_enforced_pk(constraints: &[crate::ast::TableConstraint]) -> Vec<String> {
    constraints
        .iter()
        .find_map(|c| match c {
            crate::ast::TableConstraint::PrimaryKey {
                columns,
                enforced: true,
            } => Some(columns.iter().map(|id| id.value.clone()).collect()),
            crate::ast::TableConstraint::PrimaryKey {
                enforced: false, ..
            }
            | crate::ast::TableConstraint::ForeignKey { .. } => None,
        })
        .unwrap_or_default()
}

fn build_table_meta(
    name: String,
    columns: Vec<ColumnSchema>,
    now: chrono::DateTime<Utc>,
    options: BTreeMap<String, BqValue>,
    primary_key: Vec<String>,
    stmt: &CreateTableStmt,
) -> TableMeta {
    TableMeta {
        name,
        kind: TableKind::Table,
        columns,
        partition_by: stmt.partition_by.as_ref().map(format_partition_expr),
        cluster_by: stmt.cluster_by.iter().map(|i| i.value.clone()).collect(),
        view_query: None,
        created_at: now,
        updated_at: now,
        options,
        description: None,
        friendly_name: None,
        labels: BTreeMap::new(),
        view_sql: None,
        expiration_ms: None,
        external_uris: Vec::new(),
        external_format: None,
        primary_key,
    }
}

fn exec_standard_create_table(
    stmt: &CreateTableStmt,
    tref: &TableRef,
    catalog: &mut crate::catalog::Catalog,
    storage: &mut StorageEngine,
    bindings: ScriptBindings<'_>,
) -> BqResult<QueryResult> {
    let mut columns = build_columns(&stmt.columns)?;
    let now = Utc::now();
    let initial_snapshot = if let Some(ref query) = stmt.as_query {
        let res = materialize_ctas_snapshot(query, &mut columns, now, catalog, storage, bindings);
        match res {
            Ok(snap) => Some(snap),
            Err(err) => {
                storage.gc_orphaned_chunks();
                return Err(err);
            }
        }
    } else {
        None
    };
    let options = eval_options(&stmt.options, catalog, storage, bindings)?;
    let primary_key = extract_enforced_pk(&stmt.constraints);
    let meta = build_table_meta(tref.table.clone(), columns, now, options, primary_key, stmt);
    let created = catalog.put_table(tref, meta, stmt.or_replace, stmt.if_not_exists)?;
    if created {
        let snap = initial_snapshot.unwrap_or_default();
        if stmt.or_replace {
            storage.reset_table_snapshot(tref, snap);
        } else {
            storage.replace_table_snapshot(tref, snap);
        }
    } else if initial_snapshot.is_some() {
        storage.gc_orphaned_chunks();
    }
    Ok(QueryResult::empty())
}

fn inferred_columns(query_columns: &[QueryColumn]) -> BqResult<Vec<ColumnSchema>> {
    let mut seen = std::collections::HashSet::new();
    query_columns
        .iter()
        .map(|c| {
            if seen.insert(c.name.to_ascii_lowercase()) {
                Ok(ColumnSchema::new(&c.name, c.ty.clone()))
            } else {
                Err(BqError::query(format!(
                    "CREATE TABLE has columns with duplicate name {}",
                    c.name
                )))
            }
        })
        .collect()
}

fn materialize_ctas_snapshot(
    query: &crate::ast::Query,
    columns: &mut Vec<ColumnSchema>,
    now: chrono::DateTime<Utc>,
    catalog: &crate::catalog::Catalog,
    storage: &StorageEngine,
    bindings: ScriptBindings<'_>,
) -> BqResult<TableSnapshot> {
    let ctx = ExecContext::with_bindings(catalog, storage, bindings);
    let mut writer = storage.begin_chunk_writer(now);
    let explicit_cols = columns.clone();
    // The column names are known only after the last row.
    let mut null_element: Option<(usize, BqValue)> = None;
    let streamed_cols = try_stream_query_rows(query, &ctx, |row| {
        if explicit_cols.is_empty() {
            if null_element.is_none() {
                null_element = row
                    .iter()
                    .enumerate()
                    .find(|(_, val)| reject_null_elements(val, "").is_err())
                    .map(|(idx, val)| (idx, val.clone()));
            }
            writer.push_row(row)
        } else {
            if explicit_cols.len() != row.len() {
                return Err(BqError::query("CTAS column count mismatch"));
            }
            let coerced = row
                .into_iter()
                .zip(explicit_cols.iter())
                .map(|(v, col)| fit_column(col, coerce_value(v, &col.ty)?, true))
                .collect::<BqResult<Vec<_>>>()?;
            writer.push_row(coerced)
        }
    })?;
    if let Some(q_cols) = streamed_cols {
        if columns.is_empty() {
            *columns = inferred_columns(&q_cols)?;
            if let Some((idx, val)) = &null_element {
                let name = q_cols.get(*idx).map_or("", |c| c.name.as_str());
                reject_null_elements(val, name)?;
            }
        } else if columns.len() != q_cols.len() {
            return Err(BqError::query("CTAS column count mismatch"));
        }
        return writer.finish();
    }
    let qr = execute_query(query, &ctx)?;
    if columns.is_empty() {
        *columns = inferred_columns(&qr.columns)?;
        for row in qr.rows {
            for (val, col) in row.iter().zip(columns.iter()) {
                reject_null_elements(val, &col.name)?;
            }
            writer.push_row(row)?;
        }
    } else {
        if columns.len() != qr.columns.len() {
            return Err(BqError::query("CTAS column count mismatch"));
        }
        for row in qr.rows {
            let coerced = row
                .into_iter()
                .zip(columns.iter())
                .map(|(v, col)| fit_column(col, coerce_value(v, &col.ty)?, true))
                .collect::<BqResult<Vec<_>>>()?;
            writer.push_row(coerced)?;
        }
    }
    writer.finish()
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Fallback formats arbitrary partition expression cleanly"
)]
fn format_partition_expr(expr: &Expr) -> String {
    match expr {
        Expr::Ident(id) => id.value.clone(),
        Expr::CompoundIdent(parts) => parts
            .iter()
            .map(|p| p.value.as_str())
            .collect::<Vec<_>>()
            .join("."),
        Expr::Function(call) => {
            let fn_name = call.name.normalized_parts().join(".");
            let args: Vec<String> = call
                .args
                .iter()
                .map(|a| format_partition_expr(&a.expr))
                .collect();
            format!("{fn_name}({})", args.join(", "))
        }
        Expr::Literal(Literal::Int(n)) => n.to_string(),
        Expr::Unary {
            op: UnaryOp::Minus,
            expr: inner,
        } => format!("-{}", format_partition_expr(inner)),
        other => format!("{other:?}"),
    }
}

fn exec_clone_or_like(
    stmt: &CreateTableStmt,
    tref: &TableRef,
    catalog: &mut crate::catalog::Catalog,
    storage: &mut StorageEngine,
    bindings: ScriptBindings<'_>,
) -> BqResult<QueryResult> {
    let src_name = stmt
        .source_table
        .as_ref()
        .ok_or_else(|| BqError::invalid_argument("Missing source table"))?;
    let src_ref = catalog.resolve_table_name_with_temp(src_name)?;
    let mut meta = catalog.get_table(&src_ref)?.clone();
    meta.name.clone_from(&tref.table);
    meta.kind = if stmt.kind == CreateTableKind::Snapshot {
        TableKind::Snapshot
    } else {
        TableKind::Table
    };
    meta.updated_at = Utc::now();
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "FOR SYSTEM_TIME AS OF expects TIMESTAMP"
    )]
    let as_of = if let Some(ref st_expr) = stmt.system_time {
        let ctx = ExecContext::with_bindings(catalog, storage, bindings);
        match eval_expr(st_expr, &EvalRow::default(), &ctx)? {
            BqValue::Timestamp(ts) => Some(ts),
            _ => return Err(BqError::query("FOR SYSTEM_TIME AS OF requires a TIMESTAMP")),
        }
    } else {
        None
    };
    if stmt.kind != CreateTableKind::Like {
        if let Some(ts) = as_of {
            storage.ensure_snapshot_at(&src_ref, ts)?;
        }
    }
    let created = catalog.put_table(tref, meta, stmt.or_replace, stmt.if_not_exists)?;
    if created {
        if stmt.kind == CreateTableKind::Like {
            storage.create_table(tref);
        } else {
            storage.clone_table_data(&src_ref, tref, as_of)?;
        }
    }
    Ok(QueryResult::empty())
}

pub(super) fn exec_alter_table(
    stmt: &AlterTableStmt,
    catalog: &mut crate::catalog::Catalog,
    storage: &mut StorageEngine,
) -> BqResult<QueryResult> {
    let tref = match catalog.resolve_table_name_with_temp(&stmt.name) {
        Ok(t) => t,
        Err(err) if stmt.if_exists && err.kind == crate::error::BqErrorKind::NotFound => {
            return Ok(QueryResult::empty());
        }
        Err(err) => return Err(err),
    };
    let Ok(existing) = catalog.get_table(&tref) else {
        if stmt.if_exists {
            return Ok(QueryResult::empty());
        }
        return Err(BqError::not_found(format!(
            "Not found: Table {}:{}.{}",
            tref.project, tref.dataset, tref.table
        )));
    };
    if matches!(existing.kind, TableKind::View | TableKind::MaterializedView) {
        return Err(BqError::query(format!(
            "ALTER TABLE cannot modify view {}:{}.{}",
            tref.project, tref.dataset, tref.table
        )));
    }
    let mut meta = existing.clone();
    if let Some(AlterTableAction::RenameTo(new_name)) = stmt
        .actions
        .iter()
        .find(|a| matches!(a, AlterTableAction::RenameTo(_)))
    {
        if stmt.actions.len() > 1 {
            return Err(BqError::query(
                "ALTER TABLE RENAME TO cannot be combined with other actions",
            ));
        }
        return exec_rename_table(&tref, new_name, meta, catalog, storage);
    }

    let mut rows = storage.read_rows(&tref);
    for action in &stmt.actions {
        apply_alter_action(action, &mut meta, &mut rows, catalog, storage)?;
    }
    meta.updated_at = Utc::now();
    storage.replace_rows(&tref, rows);
    catalog.put_table(&tref, meta, true, false)?;
    Ok(QueryResult::empty())
}

fn exec_rename_table(
    tref: &TableRef,
    new_name: &crate::ast::ObjectName,
    mut meta: TableMeta,
    catalog: &mut crate::catalog::Catalog,
    storage: &mut StorageEngine,
) -> BqResult<QueryResult> {
    let parts = new_name.normalized_parts();
    if parts.len() != 1 {
        return Err(BqError::invalid_argument(
            "ALTER TABLE RENAME TO target must be an unqualified table name",
        ));
    }
    let new_tbl = parts
        .first()
        .ok_or_else(|| BqError::invalid_argument("Invalid RENAME TO name"))?;
    let new_ref = TableRef::new(&tref.project, &tref.dataset, new_tbl);
    meta.name.clone_from(new_tbl);
    meta.updated_at = Utc::now();
    // Register target first with or_replace = false so existing tables are never overwritten
    // and source table is never dropped on failure.
    let _ = catalog.put_table(&new_ref, meta, false, false)?;
    let rows = storage.read_rows(tref);
    storage.replace_rows(&new_ref, rows);
    storage.drop_table(tref);
    catalog.drop_table(tref, false)?;
    Ok(QueryResult::empty())
}

fn apply_alter_action(
    action: &AlterTableAction,
    meta: &mut TableMeta,
    rows: &mut [Vec<BqValue>],
    catalog: &crate::catalog::Catalog,
    storage: &StorageEngine,
) -> BqResult<()> {
    match action {
        AlterTableAction::AddColumn {
            if_not_exists,
            column,
        } => alter_add_column(meta, rows, *if_not_exists, column, catalog, storage)?,
        AlterTableAction::DropColumn { if_exists, name } => {
            alter_drop_column(meta, rows, *if_exists, &name.value)?;
        }
        AlterTableAction::RenameColumn { from, to } => {
            let idx = meta
                .column_index(&from.value)
                .ok_or_else(|| BqError::not_found(format!("Column '{}' not found", from.value)))?;
            if let Some(col) = meta.columns.get_mut(idx) {
                col.name.clone_from(&to.value);
            }
        }
        AlterTableAction::RenameTo(_) => {
            return Err(BqError::query(
                "ALTER TABLE RENAME TO cannot be combined with other actions",
            ));
        }
        AlterTableAction::SetOptions(opts) => {
            let evaluated = eval_options(opts, catalog, storage, ScriptBindings::default())?;
            meta.options.extend(evaluated);
        }
        AlterTableAction::AlterColumnSetDataType { name, ty } => {
            alter_column_data_type(meta, rows, &name.value, ty)?;
        }
        AlterTableAction::AlterColumnSetDefault { name, expr } => {
            let idx = find_col_idx(meta, &name.value)?;
            if let Some(col) = meta.columns.get_mut(idx) {
                col.default_expr = Some(expr.clone());
            }
        }
        AlterTableAction::AlterColumnDropDefault { name } => {
            let idx = find_col_idx(meta, &name.value)?;
            if let Some(col) = meta.columns.get_mut(idx) {
                col.default_expr = None;
            }
        }
        AlterTableAction::AlterColumnDropNotNull { name } => {
            let idx = find_col_idx(meta, &name.value)?;
            if let Some(col) = meta.columns.get_mut(idx) {
                col.nullable = true;
            }
        }
        AlterTableAction::AlterColumnSetOptions { name, options } => {
            let idx = find_col_idx(meta, &name.value)?;
            let evaluated = eval_options(options, catalog, storage, ScriptBindings::default())?;
            if let Some(col) = meta.columns.get_mut(idx) {
                apply_column_options(col, &evaluated);
            }
        }
    }
    Ok(())
}

fn apply_column_options(col: &mut ColumnSchema, evaluated: &BTreeMap<String, BqValue>) {
    if let Some(BqValue::String(desc)) = evaluated.get("description") {
        col.description = Some(desc.clone());
    }
    if let Some(tag) = extract_policy_tag(evaluated) {
        col.policy_tag = Some(tag);
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only STRING or ARRAY<STRING> can set policy_tag"
)]
fn extract_policy_tag(evaluated: &BTreeMap<String, BqValue>) -> Option<String> {
    if let Some(BqValue::String(s)) = evaluated.get("policy_tag") {
        return Some(s.clone());
    }
    match evaluated.get("policy_tags") {
        Some(BqValue::String(s)) => Some(s.clone()),
        Some(BqValue::Array(items)) => items.first().and_then(|v| match v {
            BqValue::String(s) => Some(s.clone()),
            _ => None,
        }),
        _ => None,
    }
}

fn find_col_idx(meta: &TableMeta, name: &str) -> BqResult<usize> {
    meta.column_index(name)
        .ok_or_else(|| BqError::not_found(format!("Column '{name}' not found")))
}

fn alter_add_column(
    meta: &mut TableMeta,
    rows: &mut [Vec<BqValue>],
    if_not_exists: bool,
    column: &ColumnDef,
    catalog: &crate::catalog::Catalog,
    storage: &StorageEngine,
) -> BqResult<()> {
    if meta.column_index(&column.name.value).is_some() {
        if if_not_exists {
            return Ok(());
        }
        return Err(BqError::already_exists(format!(
            "Column '{}' already exists",
            column.name.value
        )));
    }
    let col_schema = column_def_to_schema(column)?;
    let fill = match &col_schema.default_expr {
        Some(e) => eval_expr(e, &EvalRow::default(), &ExecContext::new(catalog, storage))?,
        None => BqValue::Null,
    };
    meta.columns.push(col_schema);
    for row in rows.iter_mut() {
        row.push(fill.clone());
    }
    Ok(())
}

fn alter_drop_column(
    meta: &mut TableMeta,
    rows: &mut [Vec<BqValue>],
    if_exists: bool,
    name: &str,
) -> BqResult<()> {
    let Some(idx) = meta.column_index(name) else {
        if if_exists {
            return Ok(());
        }
        return Err(BqError::not_found(format!("Column '{name}' not found")));
    };
    meta.columns.remove(idx);
    for row in rows.iter_mut() {
        if idx < row.len() {
            row.remove(idx);
        }
    }
    Ok(())
}

fn alter_column_data_type(
    meta: &mut TableMeta,
    rows: &mut [Vec<BqValue>],
    name: &str,
    ty: &crate::ast::DataTypeAst,
) -> BqResult<()> {
    let idx = find_col_idx(meta, name)?;
    let new_ty = ty.to_bq_type()?;
    if let Some(col) = meta.columns.get_mut(idx) {
        col.ty = new_ty.clone();
        col.type_params = ty.has_type_params().then(|| ty.clone());
    }
    for row in rows.iter_mut() {
        if let Some(slot) = row.get_mut(idx) {
            *slot = coerce_value(slot.clone(), &new_ty)?;
        }
    }
    Ok(())
}

pub(super) fn build_columns(defs: &[ColumnDef]) -> BqResult<Vec<ColumnSchema>> {
    defs.iter().map(column_def_to_schema).collect()
}

fn column_def_to_schema(def: &ColumnDef) -> BqResult<ColumnSchema> {
    let ty = def.ty.to_bq_type()?;
    let mut policy_tag = None;
    for opt in &def.options {
        if opt.name.value.eq_ignore_ascii_case("policy_tag")
            || opt.name.value.eq_ignore_ascii_case("policy_tags")
        {
            if let Expr::Literal(Literal::String(s)) = &opt.value {
                policy_tag = Some(s.clone());
            }
        }
    }
    Ok(ColumnSchema {
        name: def.name.value.clone(),
        ty,
        nullable: !def.not_null,
        default_expr: def.default_expr.clone(),
        description: None,
        policy_tag,
        type_params: def.ty.has_type_params().then(|| def.ty.clone()),
    })
}

pub(super) fn eval_options(
    entries: &[OptionEntry],
    catalog: &crate::catalog::Catalog,
    storage: &StorageEngine,
    bindings: ScriptBindings<'_>,
) -> BqResult<BTreeMap<String, BqValue>> {
    let ctx = ExecContext::with_bindings(catalog, storage, bindings);
    let empty = EvalRow::default();
    let mut map = BTreeMap::new();
    for entry in entries {
        let val = eval_expr(&entry.value, &empty, &ctx)?;
        map.insert(entry.name.value.to_ascii_lowercase(), val);
    }
    Ok(map)
}
