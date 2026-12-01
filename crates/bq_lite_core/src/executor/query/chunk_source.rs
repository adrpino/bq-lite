use std::sync::Arc;

use crate::ast::TableFactor;
use crate::catalog::{TableKind, TableRef};
use crate::error::BqResult;
use crate::executor::context::{CteData, ExecContext, RowSchema};
use crate::storage::{Row, StorageEngine};

use super::from::build_concrete_schema;

/// Unified chunked scan source over either a concrete table or a (possibly spilled) CTE.
pub(super) enum ChunkSource {
    Table(TableRef),
    Cte(CteData),
}

impl ChunkSource {
    pub(super) fn for_each_row(
        &self,
        storage: &StorageEngine,
        mut f: impl FnMut(&Row) -> BqResult<bool>,
    ) -> BqResult<()> {
        match self {
            Self::Table(tref) => {
                let (_, chunks_iter) = storage.scan_chunks(tref);
                for chunk_res in chunks_iter {
                    let chunk = chunk_res?;
                    for row in &chunk.rows {
                        if !f(row)? {
                            return Ok(());
                        }
                    }
                }
                Ok(())
            }
            Self::Cte(cte) => cte.for_each_row_slice(f),
        }
    }
}

/// Resolves a plain `TableFactor::Table` (either a CTE or a concrete table without policies,
/// column masking, time-travel, tablesample, or wildcard suffix) into a streaming [`ChunkSource`].
pub(super) fn resolve_chunk_source(
    factor: &TableFactor,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<(ChunkSource, Arc<RowSchema>)>> {
    let TableFactor::Table {
        name,
        alias,
        system_time: None,
        tablesample_percent: None,
    } = factor
    else {
        return Ok(None);
    };
    if let [single_part] = name.parts.as_slice() {
        if let Some(cte_data) = ctx.ctes.get(&single_part.value.to_ascii_lowercase()) {
            let qual = alias
                .as_ref()
                .map_or(single_part.value.as_str(), |a| a.value.as_str());
            let schema = cte_data.build_schema(Some(qual));
            return Ok(Some((ChunkSource::Cte(cte_data.clone()), schema)));
        }
    }
    let parts = name.normalized_parts();
    let is_meta = parts.iter().any(|p| {
        p.eq_ignore_ascii_case("INFORMATION_SCHEMA") || p.eq_ignore_ascii_case("__TABLES__")
    });
    if is_meta || (parts.len() >= 2 && !ctx.outer_rows.is_empty()) {
        return Ok(None);
    }
    let tref = if let [single] = parts.as_slice() {
        if let Some(cte_data) = ctx.ctes.get(&single.to_ascii_lowercase()) {
            let qual = alias.as_ref().map_or(single.as_str(), |a| a.value.as_str());
            let schema = cte_data.build_schema(Some(qual));
            return Ok(Some((ChunkSource::Cte(cte_data.clone()), schema)));
        }
        let temp_ref = TableRef::new(ctx.catalog.default_project(), "__temp", single);
        if ctx.catalog.get_table(&temp_ref).is_ok() {
            temp_ref
        } else {
            ctx.catalog.resolve_table_name(name)?
        }
    } else {
        ctx.catalog.resolve_table_name(name)?
    };
    if tref.table.ends_with('*') {
        return Ok(None);
    }
    let meta = ctx.catalog.get_table(&tref)?;
    if meta.kind != TableKind::Table
        || meta.partition_by.is_some()
        || ctx.governance.enforce_column_masking
    {
        return Ok(None);
    }
    let has_policies = ctx
        .catalog
        .get_dataset(&tref.project, &tref.dataset)
        .ok()
        .and_then(|ds| ds.policies.get(&meta.name))
        .is_some_and(|list| !list.is_empty());
    if has_policies {
        return Ok(None);
    }
    let qual = alias
        .as_ref()
        .map_or(meta.name.as_str(), |a| a.value.as_str());
    Ok(Some((
        ChunkSource::Table(tref),
        build_concrete_schema(meta, qual),
    )))
}
