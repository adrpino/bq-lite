//! `EXPORT DATA` option validation, query evaluation, and serialization.

use crate::ast::ExportDataStmt;
use crate::catalog::{Catalog, ColumnSchema};
use crate::error::{BqError, BqResult};
use crate::executor::context::{ExecContext, ScriptBindings};
use crate::executor::query::execute_query;
use crate::executor::result::QueryResult;
use crate::io::export::{
    parse_field_delimiter, serialize_export, CsvExportOptions, ExportCompression, ExportFormat,
};
use crate::storage::StorageEngine;
use crate::types::BqValue;

use super::table::eval_options;

/// Prepared payload and metadata for an `EXPORT DATA` statement, ready to be written
/// to a Cloud Storage emulator or local filesystem.
#[derive(Debug, Clone)]
pub struct PreparedExportData {
    pub uri: String,
    pub overwrite: bool,
    pub payload: Vec<u8>,
    pub row_count: u64,
    pub file_count: u64,
}

/// Evaluates `EXPORT DATA` options, executes its query, and serializes the output bytes.
pub(in crate::executor) fn prepare_export_data(
    stmt: &ExportDataStmt,
    catalog: &Catalog,
    storage: &StorageEngine,
    bindings: ScriptBindings<'_>,
) -> BqResult<PreparedExportData> {
    let options = eval_options(&stmt.options, catalog, storage, bindings)?;
    let uri = match options.get("uri") {
        Some(BqValue::String(s)) => s.clone(),
        _ => return Err(BqError::invalid_argument("EXPORT DATA requires uri option")),
    };
    if !uri.starts_with("gs://") && !bindings.allow_local_file_uris {
        return Err(BqError::permission_denied(
            "Local file URI access is disabled (enable --allow-local-files to permit non-gs:// URIs)",
        ));
    }
    if uri.starts_with("gs://") && uri.matches('*').count() != 1 {
        return Err(BqError::invalid_argument(format!(
            "EXPORT DATA uri '{uri}' must contain exactly one '*' wildcard"
        )));
    }

    let format_raw = match options.get("format") {
        Some(BqValue::String(s)) => s.clone(),
        _ => {
            return Err(BqError::invalid_argument(
                "EXPORT DATA requires format option",
            ))
        }
    };
    let format = ExportFormat::parse(&format_raw, "EXPORT DATA format")?;

    let overwrite = match options.get("overwrite") {
        Some(BqValue::Bool(b)) => *b,
        Some(_) => {
            return Err(BqError::invalid_argument(
                "EXPORT DATA overwrite option must be a BOOL",
            ))
        }
        None => false,
    };

    let print_header = match options.get("header") {
        Some(BqValue::Bool(b)) => *b,
        Some(_) => {
            return Err(BqError::invalid_argument(
                "EXPORT DATA header option must be a BOOL",
            ))
        }
        None => false,
    };

    let field_delimiter = match options.get("field_delimiter") {
        Some(BqValue::String(s)) => parse_field_delimiter(s)?,
        Some(_) => {
            return Err(BqError::invalid_argument(
                "EXPORT DATA field_delimiter option must be a STRING",
            ))
        }
        None => b',',
    };

    let compression = match options.get("compression") {
        Some(BqValue::String(s)) => ExportCompression::parse(s)?,
        Some(_) => {
            return Err(BqError::invalid_argument(
                "EXPORT DATA compression option must be a STRING",
            ))
        }
        None => ExportCompression::None,
    };

    let ctx = ExecContext::with_bindings(catalog, storage, bindings);
    let qr = execute_query(&stmt.query, &ctx)?;
    let row_count = u64::try_from(qr.rows.len()).unwrap_or(u64::MAX);
    let cols: Vec<ColumnSchema> = qr
        .columns
        .iter()
        .map(|c| ColumnSchema::new(&c.name, c.ty.clone()))
        .collect();
    let csv_opts = CsvExportOptions {
        print_header,
        field_delimiter,
    };
    let payload = serialize_export(&cols, &qr.rows, format, &csv_opts, compression)?;
    Ok(PreparedExportData {
        uri,
        overwrite,
        payload,
        row_count,
        file_count: 1,
    })
}

pub(super) fn exec_export_data(
    stmt: &ExportDataStmt,
    catalog: &Catalog,
    storage: &StorageEngine,
    bindings: ScriptBindings<'_>,
) -> BqResult<QueryResult> {
    let prepared = prepare_export_data(stmt, catalog, storage, bindings)?;
    let dest = crate::io::uri::resolve_safe_uri_path(
        &prepared.uri,
        &crate::io::uri::default_gcs_base_dir(),
        bindings.allow_local_file_uris,
    )?;
    if !prepared.overwrite && dest.exists() {
        return Err(BqError::already_exists(format!(
            "Export destination '{}' already exists and overwrite is false",
            prepared.uri
        )));
    }
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| {
                BqError::internal(format!("Failed to create export directory: {e}"))
            })?;
        }
    }
    std::fs::write(&dest, prepared.payload)
        .map_err(|e| BqError::internal(format!("Failed to write EXPORT DATA file: {e}")))?;
    Ok(QueryResult::exported(
        prepared.file_count,
        prepared.row_count,
    ))
}
