use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use crate::ast::{Expr, Literal, Select, SelectItem, WindowSpec};
use crate::error::BqResult;
use crate::executor::context::{ColMeta, EvalRow, ExecContext, RowRef, RowSchema};
use crate::executor::evaluator::{eval_expr_ref, values_distinct_eq};
use crate::executor::result::QueryColumn;
use crate::storage::Row;
use crate::types::BqValue;

use super::chunk_source::StreamedFrom;
use super::exec_util::{expect_bool_predicate, hash_value_slice};
use super::from_unnest::validate_unique_from_aliases;
use super::join_stream_exec::{compile_fast_projection, FastProjSlot};
use super::project::{has_untyped_null, project_eval_rows};
use super::schema::infer_select_columns;
use super::sort::compare_key_slices;
use super::window_dedup_match::inner_proj_is_infallible;
pub(super) use super::window_dedup_match::{
    expr_idents_in_schema, match_derived_rn_eq_one, match_qualify_row_number_eq_one, DedupSpec,
};
use super::window_dedup_prune::{compute_column_pruning, ColumnPruning, PrunedOutSlot};

struct WinnerSlot {
    pkeys: Vec<BqValue>,
    okeys: Vec<BqValue>,
    row: Row,
}

pub(super) struct WindowDedupPlan<'a, 'ctx> {
    select: &'a Select,
    projected_select: Select,
    spec: &'a WindowSpec,
    rn_col_idx: Option<usize>,
    source: StreamedFrom<'a, 'ctx>,
    schema: Arc<RowSchema>,
    columns: Vec<QueryColumn>,
    count_only: bool,
    pruning: Option<ColumnPruning>,
}

impl WindowDedupPlan<'_, '_> {
    pub(super) fn columns(&self) -> &[QueryColumn] {
        &self.columns
    }

    pub(super) fn execute(
        self,
        ctx: &ExecContext<'_>,
        mut emit: impl FnMut(Vec<BqValue>) -> BqResult<()>,
    ) -> BqResult<()> {
        let needed_src = self
            .pruning
            .as_ref()
            .map(|p| p.needed_src_indices.as_slice());
        let winners = collect_partition_winners(
            self.select,
            self.spec,
            self.source,
            self.count_only,
            needed_src,
            ctx,
        )?;
        if self.count_only {
            let mut template = vec![BqValue::Null; self.columns.len()];
            if let Some(rn_idx) = self.rn_col_idx {
                if let Some(slot) = template.get_mut(rn_idx) {
                    *slot = BqValue::Int64(1);
                }
            }
            for _ in 0..winners.len() {
                emit(template.clone())?;
            }
            return Ok(());
        }
        if let Some(ref pruning) = self.pruning {
            for slot in winners {
                let mut vals = Vec::with_capacity(pruning.out_slots.len());
                for out_slot in &pruning.out_slots {
                    match out_slot {
                        Some(PrunedOutSlot::Compact(ci)) => {
                            vals.push(slot.row.get(*ci).cloned().unwrap_or(BqValue::Null));
                        }
                        Some(PrunedOutSlot::ConstOne) => vals.push(BqValue::Int64(1)),
                        None => vals.push(BqValue::Null),
                    }
                }
                emit(vals)?;
            }
            return Ok(());
        }
        emit_dedup_winners(
            &self.projected_select,
            winners,
            &self.schema,
            ctx,
            &mut emit,
        )
    }
}

/// Plans a streaming `ROW_NUMBER() = 1` deduplicator over any [`StreamedFrom`] source.
pub(super) fn plan_window_dedup<'a, 'ctx>(
    select: &'a Select,
    dedup: DedupSpec<'a>,
    rn_alias: Option<&str>,
    count_only: bool,
    outer_needed_cols: Option<&BTreeSet<String>>,
    ctx: &ExecContext<'ctx>,
) -> BqResult<Option<WindowDedupPlan<'a, 'ctx>>> {
    validate_unique_from_aliases(&select.from)?;
    let Some((source, schema)) = StreamedFrom::resolve(&select.from, ctx)? else {
        return Ok(None);
    };
    if !schema.pseudo_cols.is_empty() {
        return Ok(None);
    }
    let keys_in_src = dedup
        .spec
        .partition_by
        .iter()
        .all(|e| expr_idents_in_schema(e, &schema))
        && dedup
            .spec
            .order_by
            .iter()
            .all(|o| expr_idents_in_schema(&o.expr, &schema));
    if !keys_in_src {
        return Ok(None);
    }
    if let Some(alias) = rn_alias {
        if schema
            .cols
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(alias))
        {
            return Ok(None);
        }
    }

    let projected_select = build_projected_select(select, dedup.rn_proj_idx);
    let schema_row =
        EvalRow::from_schema(Arc::clone(&schema), vec![BqValue::Null; schema.cols.len()]);
    let columns = infer_select_columns(&projected_select, &schema_row, ctx);
    if columns.is_empty() || columns.iter().any(|c| has_untyped_null(&c.ty)) {
        return Ok(None);
    }
    let rn_col_idx = if let Some(alias) = rn_alias {
        let mut found_idx = None;
        for (i, c) in columns.iter().enumerate() {
            if c.name.eq_ignore_ascii_case(alias) {
                if found_idx.is_some() {
                    return Ok(None);
                }
                found_idx = Some(i);
            }
        }
        let Some(idx) = found_idx else {
            return Ok(None);
        };
        Some(idx)
    } else {
        None
    };
    let effective_count_only = count_only && inner_proj_is_infallible(select, dedup.rn_proj_idx);
    let pruning = if effective_count_only {
        None
    } else {
        outer_needed_cols
            .and_then(|needed| compute_column_pruning(&projected_select, &schema, &columns, needed))
    };
    Ok(Some(WindowDedupPlan {
        select,
        projected_select,
        spec: dedup.spec,
        rn_col_idx,
        source,
        schema,
        columns,
        count_only: effective_count_only,
        pruning,
    }))
}

fn build_projected_select(select: &Select, rn_proj_idx: Option<usize>) -> Select {
    let mut cloned = select.clone();
    cloned.qualify = None;
    if let Some(idx) = rn_proj_idx {
        if let Some(SelectItem::Expr { expr, .. }) = cloned.projection.get_mut(idx) {
            **expr = Expr::Literal(Literal::Int(1));
        }
    }
    cloned
}

/// Streams a `StreamedFrom` source through a `QUALIFY ROW_NUMBER() = 1` (or `QUALIFY rn = 1`)
/// deduplicator, retaining at most one winning row per partition key in RAM and streaming the
/// projected winners directly to `emit`.
pub(super) fn try_stream_qualify_dedup(
    select: &Select,
    ctx: &ExecContext<'_>,
    emit: impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<Option<Vec<QueryColumn>>> {
    let Some(dedup) = match_qualify_row_number_eq_one(select) else {
        return Ok(None);
    };
    let rn_alias = dedup.rn_proj_idx.and_then(|idx| {
        select.projection.get(idx).and_then(|item| match item {
            SelectItem::Expr { alias, .. } => alias.as_ref().map(|a| a.value.as_str()),
            SelectItem::Wildcard { .. } => None,
        })
    });
    let Some(plan) = plan_window_dedup(select, dedup, rn_alias, false, None, ctx)? else {
        return Ok(None);
    };
    let columns = plan.columns.clone();
    plan.execute(ctx, emit)?;
    Ok(Some(columns))
}

pub(super) type DedupFromOut<'a> = (Vec<EvalRow>, EvalRow, Vec<&'a Expr>);

/// Evaluates `FROM (SELECT ..., ROW_NUMBER() OVER (...) AS rn FROM ...) [AS sub] WHERE [sub.]rn = 1 [AND ...]`
/// by streaming the inner query through [`WindowDedupPlan`] so only one winning row per partition is
/// ever materialized before the outer `WHERE`, projection, and `ORDER BY` run.
pub(super) fn try_eval_derived_dedup_from<'a>(
    select: &'a Select,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<DedupFromOut<'a>>> {
    let Some(m) = match_derived_rn_eq_one(&select.from, select.where_clause.as_ref()) else {
        return Ok(None);
    };
    let Some(plan) =
        plan_window_dedup(m.inner_select, m.dedup, Some(m.rn_alias), false, None, ctx)?
    else {
        return Ok(None);
    };
    let qual: Option<Arc<str>> = m.alias.map(|a| Arc::from(a.value.as_str()));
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
    let schema_row =
        EvalRow::from_schema(Arc::clone(&schema), vec![BqValue::Null; schema.cols.len()]);
    let outer_where = if m.only_rn_pred {
        None
    } else {
        select.where_clause.as_ref()
    };
    let mut rows = Vec::new();
    plan.execute(ctx, |vals| {
        if let Some(pred) = outer_where {
            let borrowed = RowRef::Borrowed {
                schema: &schema,
                values: vals.as_slice(),
                pseudo_values: &[],
            };
            if !expect_bool_predicate(&eval_expr_ref(pred, borrowed, ctx)?, "WHERE")? {
                return Ok(());
            }
        }
        rows.push(EvalRow::from_schema(Arc::clone(&schema), vals));
        Ok(())
    })?;
    Ok(Some((rows, schema_row, Vec::new())))
}

fn copy_row_ref_into(row_ref: RowRef<'_>, needed_src: Option<&[usize]>, dst: &mut Row) {
    dst.clear();
    if let Some(indices) = needed_src {
        dst.reserve(indices.len());
        match row_ref {
            RowRef::Single(er) => {
                for &idx in indices {
                    dst.push(er.values.get(idx).cloned().unwrap_or(BqValue::Null));
                }
            }
            RowRef::Borrowed { values, .. } => {
                for &idx in indices {
                    dst.push(values.get(idx).cloned().unwrap_or(BqValue::Null));
                }
            }
            RowRef::Joined { left, right } => {
                let l_len = left.values.len();
                for &idx in indices {
                    let v = if idx < l_len {
                        left.values.get(idx)
                    } else {
                        right.values.get(idx - l_len)
                    };
                    dst.push(v.cloned().unwrap_or(BqValue::Null));
                }
            }
        }
        return;
    }
    match row_ref {
        RowRef::Single(er) => dst.extend_from_slice(&er.values),
        RowRef::Borrowed { values, .. } => dst.extend_from_slice(values),
        RowRef::Joined { left, right } => {
            dst.reserve(left.values.len() + right.values.len());
            dst.extend_from_slice(&left.values);
            dst.extend_from_slice(&right.values);
        }
    }
}

fn collect_partition_winners(
    select: &Select,
    spec: &WindowSpec,
    source: StreamedFrom<'_, '_>,
    count_only: bool,
    needed_src: Option<&[usize]>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<WinnerSlot>> {
    let mut winners: Vec<WinnerSlot> = Vec::new();
    let mut buckets: HashMap<u64, Vec<usize>> = HashMap::new();

    source.for_each_row_ref(ctx, |borrowed| {
        if let Some(ref pred) = select.where_clause {
            if !expect_bool_predicate(&eval_expr_ref(pred, borrowed, ctx)?, "WHERE")? {
                return Ok(true);
            }
        }
        let mut pkeys = Vec::with_capacity(spec.partition_by.len());
        for pe in &spec.partition_by {
            pkeys.push(eval_expr_ref(pe, borrowed, ctx)?);
        }
        let mut okeys = Vec::with_capacity(spec.order_by.len());
        for oe in &spec.order_by {
            okeys.push(eval_expr_ref(&oe.expr, borrowed, ctx)?);
        }
        let hash = hash_value_slice(&pkeys);
        let cands = buckets.entry(hash).or_default();
        let mut matched_idx = None;
        for &idx in cands.iter() {
            if let Some(existing) = winners.get(idx) {
                if pkeys_equal(&existing.pkeys, &pkeys) {
                    matched_idx = Some(idx);
                    break;
                }
            }
        }
        if let Some(idx) = matched_idx {
            if !count_only {
                if let Some(existing) = winners.get_mut(idx) {
                    if compare_key_slices(&okeys, &existing.okeys, &spec.order_by)?
                        == Ordering::Less
                    {
                        existing.okeys = okeys;
                        copy_row_ref_into(borrowed, needed_src, &mut existing.row);
                    }
                }
            }
        } else {
            let new_idx = winners.len();
            let mut row = Vec::new();
            if !count_only {
                copy_row_ref_into(borrowed, needed_src, &mut row);
            }
            let stored_okeys = if count_only { Vec::new() } else { okeys };
            winners.push(WinnerSlot {
                pkeys,
                okeys: stored_okeys,
                row,
            });
            cands.push(new_idx);
        }
        Ok(true)
    })?;
    Ok(winners)
}

fn pkeys_equal(a: &[BqValue], b: &[BqValue]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| values_distinct_eq(x, y).unwrap_or(false))
}

fn emit_dedup_winners(
    select: &Select,
    winners: Vec<WinnerSlot>,
    schema: &Arc<RowSchema>,
    ctx: &ExecContext<'_>,
    emit: &mut impl FnMut(Vec<BqValue>) -> BqResult<()>,
) -> BqResult<()> {
    let is_plain_star = matches!(
        select.projection.as_slice(),
        [SelectItem::Wildcard {
            qualifier: None,
            except,
            replace,
        }] if except.is_empty() && replace.is_empty()
    );
    if is_plain_star {
        for slot in winners {
            emit(slot.row)?;
        }
        return Ok(());
    }
    if let Some(fast_slots) = compile_fast_projection(select, schema) {
        for slot in winners {
            let borrowed = RowRef::Borrowed {
                schema,
                values: slot.row.as_slice(),
                pseudo_values: &[],
            };
            let mut vals = Vec::with_capacity(fast_slots.len());
            for fs in &fast_slots {
                match fs {
                    FastProjSlot::Col(idx) => {
                        vals.push(slot.row.get(*idx).cloned().unwrap_or(BqValue::Null));
                    }
                    FastProjSlot::Expr(expr) => {
                        vals.push(eval_expr_ref(expr, borrowed, ctx)?);
                    }
                }
            }
            emit(vals)?;
        }
        return Ok(());
    }
    for slot in winners {
        let eval_row = EvalRow::from_schema(Arc::clone(schema), slot.row);
        let mut proj = project_eval_rows(select, &[eval_row], ctx)?;
        if let Some(r) = proj.pop() {
            emit(r.values)?;
        }
    }
    Ok(())
}
