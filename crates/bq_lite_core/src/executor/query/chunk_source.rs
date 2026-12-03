use std::sync::Arc;

use crate::ast::{Expr, TableFactor, TableWithJoins};
use crate::catalog::{TableKind, TableRef};
use crate::error::BqResult;
use crate::executor::context::{ColMeta, CteData, EvalRow, ExecContext, RowRef, RowSchema};
use crate::storage::{Row, StorageEngine};

use super::cross_stream::{is_correlated_array_for_schema, split_trailing_cross};
use super::from::{build_concrete_schema, eval_table_factor};
use super::join_stream::{plan_join_stream, JoinStreamPlan};
use super::schema::{infer_table_factor_schema, null_out_eval_row};
use super::sort::eval_limit_offset_bounds;
use super::stream_sink::{plan_streamable_query, StreamQueryPlan};

pub(super) struct StreamBounds {
    skip: usize,
    take: Option<usize>,
    seen: usize,
    emitted: usize,
}

impl StreamBounds {
    pub(super) fn from_limit_offset(
        limit: Option<&Expr>,
        offset: Option<&Expr>,
        ctx: &ExecContext<'_>,
    ) -> BqResult<Self> {
        let (skip, take) = eval_limit_offset_bounds(limit, offset, ctx)?;
        Ok(Self {
            skip,
            take,
            seen: 0,
            emitted: 0,
        })
    }

    pub(super) const fn done(&self) -> bool {
        match self.take {
            Some(lim) => self.emitted >= lim,
            None => false,
        }
    }

    pub(super) fn accept(&mut self) -> bool {
        let cur = self.seen;
        self.seen = self.seen.saturating_add(1);
        if cur < self.skip || self.done() {
            return false;
        }
        self.emitted = self.emitted.saturating_add(1);
        true
    }
}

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

/// Streaming input adapter for `agg_stream` (`GROUP BY`, `COUNT(*)`, `SELECT DISTINCT`) over a
/// concrete table/CTE, a streamable derived subquery, or a chunked `CROSS JOIN`.
pub(super) enum StreamedFrom<'a, 'ctx> {
    Chunk {
        source: ChunkSource,
        schema: Arc<RowSchema>,
    },
    Derived {
        plan: Box<StreamQueryPlan<'a, 'ctx>>,
        schema: Arc<RowSchema>,
    },
    Cross {
        source: ChunkSource,
        left_schema: Arc<RowSchema>,
        right_rows: Vec<EvalRow>,
    },
    JoinChain(JoinStreamPlan<'a>),
}

impl<'a, 'ctx> StreamedFrom<'a, 'ctx> {
    pub(super) fn resolve(
        from: &'a [TableWithJoins],
        ctx: &ExecContext<'ctx>,
    ) -> BqResult<Option<(Self, Arc<RowSchema>)>> {
        if let [only] = from {
            if only.joins.is_empty() {
                if let Some((source, schema)) = resolve_chunk_source(&only.relation, ctx)? {
                    return Ok(Some((
                        Self::Chunk {
                            source,
                            schema: Arc::clone(&schema),
                        },
                        schema,
                    )));
                }
                if let TableFactor::Derived { query, alias, .. } = &only.relation {
                    if let Some(plan) = plan_streamable_query(query, ctx)? {
                        let qual: Option<Arc<str>> =
                            alias.as_ref().map(|a| Arc::from(a.value.as_str()));
                        let metas: Vec<ColMeta> = plan
                            .columns()
                            .iter()
                            .map(|c| ColMeta {
                                qualifier: qual.clone(),
                                name: Arc::from(c.name.as_str()),
                                ty: c.ty.clone(),
                                is_range_var: false,
                            })
                            .collect();
                        let schema = RowSchema::from_cols(metas);
                        return Ok(Some((
                            Self::Derived {
                                plan: Box::new(plan),
                                schema: Arc::clone(&schema),
                            },
                            schema,
                        )));
                    }
                }
                return Ok(None);
            }
        }

        if let Some(plan) = plan_join_stream(from, ctx)? {
            let schema = Arc::clone(plan.out_schema());
            return Ok(Some((Self::JoinChain(plan), schema)));
        }

        let Some(tail) = split_trailing_cross(from) else {
            return Ok(None);
        };
        let [only_prefix] = tail.prefix_from.as_slice() else {
            return Ok(None);
        };
        if !only_prefix.joins.is_empty() {
            return Ok(None);
        }
        let Some((source, left_schema)) = resolve_chunk_source(&only_prefix.relation, ctx)? else {
            return Ok(None);
        };
        if is_correlated_array_for_schema(tail.right_factor, &left_schema) {
            return Ok(None);
        }
        let right_rows = eval_table_factor(tail.right_factor, None, ctx)?;
        let right_schema = right_rows.first().map(null_out_eval_row).map_or_else(
            || infer_table_factor_schema(tail.right_factor, None, ctx),
            Ok,
        )?;
        let combined = RowSchema::concat(&left_schema, &right_schema.schema);
        Ok(Some((
            Self::Cross {
                source,
                left_schema,
                right_rows,
            },
            combined,
        )))
    }

    pub(super) fn for_each_row_ref(
        self,
        ctx: &ExecContext<'_>,
        mut f: impl FnMut(RowRef<'_>) -> BqResult<bool>,
    ) -> BqResult<()> {
        match self {
            Self::Chunk { source, schema } => source.for_each_row(ctx.storage, |raw_row| {
                f(RowRef::Borrowed {
                    schema: &schema,
                    values: raw_row.as_slice(),
                    pseudo_values: &[],
                })
            }),
            Self::Derived { plan, schema } => {
                let mut stopped = false;
                plan.execute(|row_vals| {
                    if stopped {
                        return Ok(());
                    }
                    let keep = f(RowRef::Borrowed {
                        schema: &schema,
                        values: row_vals.as_slice(),
                        pseudo_values: &[],
                    })?;
                    if !keep {
                        stopped = true;
                    }
                    Ok(())
                })
            }
            Self::Cross {
                source,
                left_schema,
                right_rows,
            } => {
                if right_rows.is_empty() {
                    return Ok(());
                }
                let mut lrow = EvalRow::from_schema(left_schema, Vec::new());
                source.for_each_row(ctx.storage, |raw_row| {
                    lrow.values.clone_from(raw_row);
                    for rrow in &right_rows {
                        if !f(RowRef::Joined {
                            left: &lrow,
                            right: rrow,
                        })? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })
            }
            Self::JoinChain(plan) => plan.for_each_row(ctx, |row| {
                f(RowRef::Borrowed {
                    schema: &row.schema,
                    values: row.values.as_slice(),
                    pseudo_values: row.pseudo_values.as_slice(),
                })
            }),
        }
    }
}
