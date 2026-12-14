use std::sync::Arc;

use crate::ast::{Expr, Select, SetExpr, TableFactor, TableWithJoins};
use crate::catalog::{TableKind, TableRef};
use crate::error::BqResult;
use crate::executor::context::{ColMeta, CteData, EvalRow, ExecContext, RowRef, RowSchema};
use crate::storage::{Row, StorageEngine};

use super::cross_stream::{is_correlated_array_for_schema, split_trailing_cross};
use super::exec_util::expect_bool_predicate;
use super::from::{build_concrete_schema, eval_table_factor};
use super::join_stream::{plan_join_stream, JoinStreamPlan};
use super::schema::{infer_table_factor_schema, null_out_eval_row};
use super::sort::eval_limit_offset_bounds;
use super::stream_sink::{plan_streamable_query, StreamQueryPlan};
use super::unnest_independence::{unnest_is_independent_of_left, unnest_tail_prefers_hash_join};
use super::unnest_stream::{resolve_null_unnest, split_trailing_unnest, UnnestTail};
use super::window_dedup::{plan_window_dedup, WindowDedupPlan};
use super::window_dedup_match::{
    match_derived_rn_eq_one, match_qualify_row_number_eq_one, outer_is_pure_count_star,
};
use super::window_dedup_prune::collect_select_needed_cols;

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

/// Unified chunked scan source over a concrete table, a (possibly spilled) CTE, or an in-memory
/// row list (such as a standalone `UNNEST(...)`).
pub(super) enum ChunkSource {
    Table(TableRef),
    Cte(CteData),
    Rows(Vec<Row>),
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
            Self::Rows(rows) => {
                for row in rows {
                    if !f(row)? {
                        return Ok(());
                    }
                }
                Ok(())
            }
        }
    }
}

fn resolve_unnest_chunk_source(
    factor: &TableFactor,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<(ChunkSource, Arc<RowSchema>)>> {
    let rows = eval_table_factor(factor, None, ctx)?;
    let schema = match rows.first() {
        Some(first) => Arc::clone(&first.schema),
        None => infer_table_factor_schema(factor, None, ctx)?.schema,
    };
    if rows
        .iter()
        .any(|r| !r.pseudo_values.is_empty() || !Arc::ptr_eq(&r.schema, &schema))
    {
        return Ok(None);
    }
    let raw_rows: Vec<Row> = rows.into_iter().map(|r| r.values).collect();
    Ok(Some((ChunkSource::Rows(raw_rows), schema)))
}

/// Resolves a plain `TableFactor::Table` (either a CTE or a concrete table without policies,
/// column masking, time-travel, tablesample, or wildcard suffix) or a standalone
/// `TableFactor::Unnest` (without pseudo-columns) into a streaming [`ChunkSource`].
pub(super) fn resolve_chunk_source(
    factor: &TableFactor,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<(ChunkSource, Arc<RowSchema>)>> {
    if matches!(factor, TableFactor::Unnest { .. }) {
        return resolve_unnest_chunk_source(factor, ctx);
    }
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
        on_expr: Option<&'a Expr>,
    },
    CorrelatedUnnest {
        source: ChunkSource,
        left_schema: Arc<RowSchema>,
        tail: UnnestTail<'a>,
    },
    JoinChain(JoinStreamPlan<'a>),
    WindowDedup {
        plan: Box<WindowDedupPlan<'a, 'ctx>>,
        schema: Arc<RowSchema>,
    },
}

fn derived_schema(
    columns: &[crate::executor::result::QueryColumn],
    alias: Option<&crate::ast::Ident>,
) -> Arc<RowSchema> {
    let qual: Option<Arc<str>> = alias.map(|a| Arc::from(a.value.as_str()));
    let metas: Vec<ColMeta> = columns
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

impl<'a, 'ctx> StreamedFrom<'a, 'ctx> {
    /// Resolves `select.from`, additionally recognizing derived subqueries that filter a single
    /// `ROW_NUMBER() OVER (...) = 1` via outer `WHERE` or inner `QUALIFY`.
    pub(super) fn resolve_for_select(
        select: &'a Select,
        ctx: &ExecContext<'ctx>,
    ) -> BqResult<Option<(Self, Arc<RowSchema>)>> {
        if let Some(m) = match_derived_rn_eq_one(&select.from, select.where_clause.as_ref()) {
            let count_only = m.only_rn_pred && outer_is_pure_count_star(select);
            let needed = if count_only {
                None
            } else {
                collect_select_needed_cols(select)
            };
            if let Some(plan) = plan_window_dedup(
                m.inner_select,
                m.dedup,
                Some(m.rn_alias),
                count_only,
                needed.as_ref(),
                ctx,
            )? {
                let schema = derived_schema(plan.columns(), m.alias);
                return Ok(Some((
                    Self::WindowDedup {
                        plan: Box::new(plan),
                        schema: Arc::clone(&schema),
                    },
                    schema,
                )));
            }
        }
        if let [only] = select.from.as_slice() {
            if only.joins.is_empty() {
                if let TableFactor::Derived { query, alias } = &only.relation {
                    if query.with.is_none()
                        && query.order_by.is_empty()
                        && query.limit.is_none()
                        && query.offset.is_none()
                        && query.pipe_ops.is_empty()
                    {
                        if let SetExpr::Select(inner_sel) = &query.body {
                            if let Some(dedup) = match_qualify_row_number_eq_one(inner_sel) {
                                let count_only = select.where_clause.is_none()
                                    && outer_is_pure_count_star(select);
                                let needed = if count_only {
                                    None
                                } else {
                                    collect_select_needed_cols(select)
                                };
                                if let Some(plan) = plan_window_dedup(
                                    inner_sel,
                                    dedup,
                                    None,
                                    count_only,
                                    needed.as_ref(),
                                    ctx,
                                )? {
                                    let schema = derived_schema(plan.columns(), alias.as_ref());
                                    return Ok(Some((
                                        Self::WindowDedup {
                                            plan: Box::new(plan),
                                            schema: Arc::clone(&schema),
                                        },
                                        schema,
                                    )));
                                }
                            }
                        }
                    }
                }
            }
        }
        Self::resolve(&select.from, ctx)
    }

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
                        let schema = derived_schema(plan.columns(), alias.as_ref());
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

        if let Some(res) = Self::resolve_trailing_unnest(from, ctx)? {
            return Ok(Some(res));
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
                on_expr: None,
            },
            combined,
        )))
    }

    fn resolve_trailing_unnest(
        from: &'a [TableWithJoins],
        ctx: &ExecContext<'ctx>,
    ) -> BqResult<Option<(Self, Arc<RowSchema>)>> {
        let Some(tail) = split_trailing_unnest(from) else {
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
        let TableFactor::Unnest { expr, .. } = tail.unnest_factor else {
            return Ok(None);
        };
        let left_schema_row = EvalRow::from_schema(
            Arc::clone(&left_schema),
            vec![crate::types::BqValue::Null; left_schema.cols.len()],
        );
        if !tail.is_left_outer && unnest_is_independent_of_left(expr, &left_schema) {
            if tail.on_expr.is_some() {
                let right_schema =
                    infer_table_factor_schema(tail.unnest_factor, Some(&left_schema_row), ctx)?;
                if unnest_tail_prefers_hash_join(&tail, &left_schema_row, &right_schema) {
                    return Ok(None);
                }
            }
            let right_rows = eval_table_factor(tail.unnest_factor, None, ctx)?;
            let right_schema = right_rows.first().map(null_out_eval_row).map_or_else(
                || infer_table_factor_schema(tail.unnest_factor, None, ctx),
                Ok,
            )?;
            let combined = RowSchema::concat(&left_schema, &right_schema.schema);
            return Ok(Some((
                Self::Cross {
                    source,
                    left_schema,
                    right_rows,
                    on_expr: tail.on_expr,
                },
                combined,
            )));
        }
        let right_schema =
            infer_table_factor_schema(tail.unnest_factor, Some(&left_schema_row), ctx)?;
        if unnest_tail_prefers_hash_join(&tail, &left_schema_row, &right_schema) {
            return Ok(None);
        }
        let combined = RowSchema::concat(&left_schema, &right_schema.schema);
        Ok(Some((
            Self::CorrelatedUnnest {
                source,
                left_schema,
                tail,
            },
            combined,
        )))
    }

    pub(super) fn for_each_row_ref(
        self,
        ctx: &ExecContext<'_>,
        mut f: impl FnMut(RowRef<'_>) -> BqResult<bool>,
    ) -> BqResult<()> {
        let mut batch: u64 = 0;
        let mut wrapped = |row: RowRef<'_>| {
            batch += 1;
            if batch == 4_096 {
                ctx.record_rows_scanned(4_096);
                batch = 0;
            }
            f(row)
        };
        let res = self.for_each_row_ref_inner(ctx, &mut wrapped);
        if batch > 0 {
            ctx.record_rows_scanned(batch);
        }
        res
    }

    fn for_each_row_ref_inner(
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
                on_expr,
            } => {
                if right_rows.is_empty() {
                    return Ok(());
                }
                let mut lrow = EvalRow::from_schema(left_schema, Vec::new());
                source.for_each_row(ctx.storage, |raw_row| {
                    ctx.check_cancelled()?;
                    lrow.values.clone_from(raw_row);
                    for rrow in &right_rows {
                        let joined = RowRef::Joined {
                            left: &lrow,
                            right: rrow,
                        };
                        if let Some(on_e) = on_expr {
                            let val = crate::executor::evaluator::eval_expr_ref(on_e, joined, ctx)?;
                            if !expect_bool_predicate(&val, "JOIN ON")? {
                                continue;
                            }
                        }
                        if !f(joined)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })
            }
            Self::CorrelatedUnnest {
                source,
                left_schema,
                tail,
            } => for_each_correlated_unnest(&source, left_schema, &tail, ctx, &mut f),
            Self::JoinChain(plan) => plan.for_each_row_ref(ctx, f),
            Self::WindowDedup { plan, schema } => {
                let mut stopped = false;
                plan.execute(ctx, |row_vals| {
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
        }
    }
}

fn for_each_correlated_unnest(
    source: &ChunkSource,
    left_schema: Arc<RowSchema>,
    tail: &UnnestTail<'_>,
    ctx: &ExecContext<'_>,
    f: &mut impl FnMut(RowRef<'_>) -> BqResult<bool>,
) -> BqResult<()> {
    let mut lrow = EvalRow::from_schema(left_schema, Vec::new());
    let mut null_right: Option<(Arc<RowSchema>, EvalRow)> = None;
    source.for_each_row(ctx.storage, |raw_row| {
        lrow.values.clone_from(raw_row);
        let urows = eval_table_factor(tail.unnest_factor, Some(&lrow), ctx)?;
        let mut matched = false;
        for urow in &urows {
            if let Some(on_e) = tail.on_expr {
                let val = crate::executor::evaluator::eval_expr_ref(
                    on_e,
                    RowRef::Joined {
                        left: &lrow,
                        right: urow,
                    },
                    ctx,
                )?;
                if !expect_bool_predicate(&val, "JOIN ON")? {
                    continue;
                }
            }
            matched = true;
            if !f(RowRef::Joined {
                left: &lrow,
                right: urow,
            })? {
                return Ok(false);
            }
        }
        if !matched && tail.is_left_outer {
            let nr = resolve_null_unnest(&mut null_right, tail.unnest_factor, &lrow, ctx)?;
            if !f(RowRef::Joined {
                left: &lrow,
                right: nr,
            })? {
                return Ok(false);
            }
        }
        Ok(true)
    })
}
