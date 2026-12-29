use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::mem::discriminant;

use crate::ast::{Expr, Literal, Query, Select, SelectItem, SetExpr};
use crate::error::BqResult;
use crate::executor::context::{EvalRow, ExecContext, RowRef, RowSchema};
use crate::executor::query::{eval_from_clause_with_schema_public, eval_with_clause_public};
use crate::types::BqValue;

use super::exists_scope::{split_where_predicates, unwrap_grouped};
use super::in_index::value_to_in_key;
use super::ops::{self, to_opt_bool};
use super::subquery_cache::InHashKey;
use super::{eval_expr, eval_node};

#[derive(Debug)]
pub(super) struct CorrelatedExistsPlan {
    outer_key_exprs: Vec<Expr>,
    outer_filters: Vec<Expr>,
    residual_filters: Vec<Expr>,
    index: ExistsKeyIndex,
}

type ResidualBucketMap = HashMap<Vec<InHashKey>, Vec<(Vec<BqValue>, EvalRow)>>;

#[derive(Debug)]
enum ExistsKeyIndex {
    Empty,
    SingleInt64(HashSet<i64>),
    SingleString(HashSet<String>),
    SingleHashed {
        buckets: HashMap<InHashKey, Vec<BqValue>>,
        sample: BqValue,
    },
    MultiHashed {
        buckets: HashMap<Vec<InHashKey>, Vec<Vec<BqValue>>>,
        sample: Vec<BqValue>,
    },
    ResidualBuckets {
        buckets: ResidualBucketMap,
        sample: Vec<BqValue>,
    },
}

enum KeyTupleOutcome {
    Ready(Vec<InHashKey>, Vec<BqValue>),
    SkipNull,
    Unhashable,
}

/// Attempts to decorrelate a correlated `EXISTS (SELECT ...)` subquery into a reusable hash
/// semi-join plan. Returns `None` whenever the subquery is uncorrelated, non-equi, impure,
/// or uses constructs that should fall back to standard row-by-row execution.
pub(super) fn try_build_correlated_exists(
    q: &Query,
    outer_schema: &RowSchema,
    ctx: &ExecContext<'_>,
) -> Option<CorrelatedExistsPlan> {
    let sel = eligible_exists_select(q, ctx)?;
    let where_expr = sel.where_clause.as_ref()?;

    let local_impure = Cell::new(false);
    let mut local_ctx = ExecContext {
        catalog: ctx.catalog,
        storage: ctx.storage,
        ctes: ctx.ctes.clone(),
        params: ctx.params.clone(),
        positional_params: ctx.positional_params.clone(),
        vars: ctx.vars.clone(),
        var_types: ctx.var_types.clone(),
        sys_vars: ctx.sys_vars.clone(),
        outer_rows: Vec::new(),
        now: ctx.now,
        governance: ctx.governance.clone(),
        impure: Some(&local_impure),
        subquery_cache: RefCell::default(),
        active_frames: RefCell::new(ctx.active_frames.borrow().clone()),
    };

    if let Some(ref with) = q.with {
        if eval_with_clause_public(with, Some(q), &mut local_ctx).is_err() {
            return None;
        }
    }
    let Ok((inner_rows, schema_row)) = eval_from_clause_with_schema_public(&sel.from, &local_ctx)
    else {
        return None;
    };
    if local_impure.get() {
        ctx.mark_impure();
        return None;
    }

    let split = split_where_predicates(where_expr, &schema_row.schema, outer_schema, &local_ctx)?;
    if split.eq_pairs.is_empty() {
        return None;
    }

    let Ok(filtered_rows) = filter_inner_rows(inner_rows, &split.inner_filters, &local_ctx) else {
        return None;
    };
    if local_impure.get() {
        ctx.mark_impure();
        return None;
    }

    let (inner_key_exprs, outer_key_exprs): (Vec<Expr>, Vec<Expr>) =
        split.eq_pairs.into_iter().unzip();
    let Ok(Some(index)) = build_exists_index(
        filtered_rows,
        &inner_key_exprs,
        !split.residual_filters.is_empty(),
        &local_ctx,
    ) else {
        return None;
    };
    if local_impure.get() {
        ctx.mark_impure();
        return None;
    }

    Some(CorrelatedExistsPlan {
        outer_key_exprs,
        outer_filters: split.outer_filters,
        residual_filters: split.residual_filters,
        index,
    })
}

impl CorrelatedExistsPlan {
    /// `None` when the index cannot answer: it holds exact text and a key has a collation.
    pub(super) fn probe(
        &self,
        outer_row: RowRef<'_>,
        ctx: &ExecContext<'_>,
    ) -> BqResult<Option<bool>> {
        if matches!(self.index, ExistsKeyIndex::Empty) {
            return Ok(Some(false));
        }
        for pred in &self.outer_filters {
            let val = eval_node(pred, outer_row, ctx)?;
            if !matches!(to_opt_bool(&val)?, Some(true)) {
                return Ok(Some(false));
            }
        }
        if let [only_key] = self.outer_key_exprs.as_slice() {
            let val = eval_node(only_key, outer_row, ctx)?;
            if matches!(val, BqValue::StringCi(_)) {
                return Ok(None);
            }
            return probe_single_key(&val, &self.index, &self.residual_filters, outer_row, ctx)
                .map(Some);
        }
        let mut keys = Vec::with_capacity(self.outer_key_exprs.len());
        for expr in &self.outer_key_exprs {
            let val = eval_node(expr, outer_row, ctx)?;
            if val.is_null() {
                return Ok(Some(false));
            }
            if matches!(val, BqValue::StringCi(_)) {
                return Ok(None);
            }
            keys.push(val);
        }
        probe_multi_keys(&keys, &self.index, &self.residual_filters, outer_row, ctx).map(Some)
    }
}

fn eligible_exists_select<'a>(q: &'a Query, ctx: &ExecContext<'_>) -> Option<&'a Select> {
    if !ctx.outer_rows.is_empty() || !q.pipe_ops.is_empty() || q.offset.is_some() {
        return None;
    }
    if let Some(ref lim) = q.limit {
        let Expr::Literal(Literal::Int(n)) = unwrap_grouped(lim) else {
            return None;
        };
        if *n <= 0 {
            return None;
        }
    }
    let SetExpr::Select(ref sel) = q.body else {
        return None;
    };
    if sel.from.is_empty()
        || sel.where_clause.is_none()
        || sel.group_by.is_some()
        || sel.having.is_some()
        || sel.qualify.is_some()
        || !is_safe_exists_projection(&sel.projection)
    {
        return None;
    }
    Some(sel)
}

fn is_safe_exists_projection(items: &[SelectItem]) -> bool {
    items.iter().all(|item| match item {
        SelectItem::Wildcard { replace, .. } => replace.is_empty(),
        SelectItem::Expr { expr, .. } => matches!(
            unwrap_grouped(expr),
            Expr::Literal(_) | Expr::Ident(_) | Expr::CompoundIdent(_)
        ),
    })
}

fn filter_inner_rows(
    inner_rows: Vec<EvalRow>,
    inner_filters: &[Expr],
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<EvalRow>> {
    if inner_filters.is_empty() {
        return Ok(inner_rows);
    }
    let mut out = Vec::with_capacity(inner_rows.len());
    for row in inner_rows {
        let mut keep = true;
        for pred in inner_filters {
            let val = eval_expr(pred, &row, ctx)?;
            if !matches!(to_opt_bool(&val)?, Some(true)) {
                keep = false;
                break;
            }
        }
        if keep {
            out.push(row);
        }
    }
    Ok(out)
}

fn build_exists_index(
    rows: Vec<EvalRow>,
    inner_key_exprs: &[Expr],
    has_residual: bool,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<ExistsKeyIndex>> {
    if rows.is_empty() {
        return Ok(Some(ExistsKeyIndex::Empty));
    }
    if has_residual {
        return build_residual_index(rows, inner_key_exprs, ctx);
    }
    if let [only_expr] = inner_key_exprs {
        return build_single_key_index(&rows, only_expr, ctx);
    }
    build_multi_key_index(&rows, inner_key_exprs, ctx)
}

fn build_single_key_index(
    rows: &[EvalRow],
    key_expr: &Expr,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<ExistsKeyIndex>> {
    let mut vals = Vec::with_capacity(rows.len());
    let mut all_int64 = true;
    let mut all_string = true;
    for row in rows {
        let v = eval_expr(key_expr, row, ctx)?;
        if v.is_null() || matches!(v, BqValue::Float64(f) if f.is_nan()) {
            continue;
        }
        if !matches!(v, BqValue::Int64(_)) {
            all_int64 = false;
        }
        if !matches!(v, BqValue::String(_)) {
            all_string = false;
        }
        if value_to_in_key(&v).is_none() {
            return Ok(None);
        }
        vals.push(v);
    }
    if vals.is_empty() {
        return Ok(Some(ExistsKeyIndex::Empty));
    }
    if all_int64 {
        let mut set = HashSet::with_capacity(vals.len());
        for v in vals {
            if let BqValue::Int64(n) = v {
                set.insert(n);
            }
        }
        return Ok(Some(ExistsKeyIndex::SingleInt64(set)));
    }
    if all_string {
        let mut set = HashSet::with_capacity(vals.len());
        for v in vals {
            if let BqValue::String(s) = v {
                set.insert(s);
            }
        }
        return Ok(Some(ExistsKeyIndex::SingleString(set)));
    }
    let mut buckets: HashMap<InHashKey, Vec<BqValue>> = HashMap::with_capacity(vals.len());
    let sample = vals.first().cloned().unwrap_or(BqValue::Null);
    for v in vals {
        if let Some(k) = value_to_in_key(&v) {
            buckets.entry(k).or_default().push(v);
        }
    }
    Ok(Some(ExistsKeyIndex::SingleHashed { buckets, sample }))
}

fn build_multi_key_index(
    rows: &[EvalRow],
    key_exprs: &[Expr],
    ctx: &ExecContext<'_>,
) -> BqResult<Option<ExistsKeyIndex>> {
    let mut buckets: HashMap<Vec<InHashKey>, Vec<Vec<BqValue>>> =
        HashMap::with_capacity(rows.len());
    let mut sample: Option<Vec<BqValue>> = None;
    for row in rows {
        match eval_row_key_tuple(row, key_exprs, ctx)? {
            KeyTupleOutcome::Ready(hkey, vals) => {
                if sample.is_none() {
                    sample = Some(vals.clone());
                }
                buckets.entry(hkey).or_default().push(vals);
            }
            KeyTupleOutcome::SkipNull => {}
            KeyTupleOutcome::Unhashable => return Ok(None),
        }
    }
    Ok(Some(sample.map_or(ExistsKeyIndex::Empty, |s| {
        ExistsKeyIndex::MultiHashed { buckets, sample: s }
    })))
}

fn build_residual_index(
    rows: Vec<EvalRow>,
    key_exprs: &[Expr],
    ctx: &ExecContext<'_>,
) -> BqResult<Option<ExistsKeyIndex>> {
    let mut buckets: ResidualBucketMap = HashMap::with_capacity(rows.len());
    let mut sample: Option<Vec<BqValue>> = None;
    for row in rows {
        match eval_row_key_tuple(&row, key_exprs, ctx)? {
            KeyTupleOutcome::Ready(hkey, vals) => {
                if sample.is_none() {
                    sample = Some(vals.clone());
                }
                buckets.entry(hkey).or_default().push((vals, row));
            }
            KeyTupleOutcome::SkipNull => {}
            KeyTupleOutcome::Unhashable => return Ok(None),
        }
    }
    Ok(Some(sample.map_or(ExistsKeyIndex::Empty, |s| {
        ExistsKeyIndex::ResidualBuckets { buckets, sample: s }
    })))
}

fn eval_row_key_tuple(
    row: &EvalRow,
    key_exprs: &[Expr],
    ctx: &ExecContext<'_>,
) -> BqResult<KeyTupleOutcome> {
    let mut hkey = Vec::with_capacity(key_exprs.len());
    let mut vals = Vec::with_capacity(key_exprs.len());
    for expr in key_exprs {
        let v = eval_expr(expr, row, ctx)?;
        if v.is_null() || matches!(v, BqValue::Float64(f) if f.is_nan()) {
            return Ok(KeyTupleOutcome::SkipNull);
        }
        let Some(k) = value_to_in_key(&v) else {
            return Ok(KeyTupleOutcome::Unhashable);
        };
        hkey.push(k);
        vals.push(v);
    }
    Ok(KeyTupleOutcome::Ready(hkey, vals))
}

fn probe_single_key(
    val: &BqValue,
    index: &ExistsKeyIndex,
    residual_filters: &[Expr],
    outer_row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<bool> {
    if val.is_null() {
        return Ok(false);
    }
    match index {
        ExistsKeyIndex::Empty => Ok(false),
        ExistsKeyIndex::SingleInt64(set) => probe_single_int64(val, set),
        ExistsKeyIndex::SingleString(set) => probe_single_string(val, set),
        ExistsKeyIndex::SingleHashed { buckets, sample } => {
            probe_single_hashed(val, buckets, sample)
        }
        ExistsKeyIndex::MultiHashed { .. } | ExistsKeyIndex::ResidualBuckets { .. } => {
            probe_multi_keys(
                std::slice::from_ref(val),
                index,
                residual_filters,
                outer_row,
                ctx,
            )
        }
    }
}

fn probe_single_int64(val: &BqValue, set: &HashSet<i64>) -> BqResult<bool> {
    if let BqValue::Int64(n) = val {
        return Ok(set.contains(n));
    }
    if matches!(
        val,
        BqValue::Float64(_) | BqValue::Numeric(_) | BqValue::BigNumeric(_)
    ) {
        for &n in set {
            if matches!(ops::sql_values_equal(val, &BqValue::Int64(n))?, Some(true)) {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if let Some(&first) = set.iter().next() {
        let _ = ops::sql_values_equal(val, &BqValue::Int64(first))?;
    }
    Ok(false)
}

fn probe_single_string(val: &BqValue, set: &HashSet<String>) -> BqResult<bool> {
    if let BqValue::String(s) = val {
        return Ok(set.contains(s.as_str()));
    }
    if let Some(first) = set.iter().next() {
        let _ = ops::sql_values_equal(val, &BqValue::String(first.clone()))?;
    }
    Ok(false)
}

fn probe_single_hashed(
    val: &BqValue,
    buckets: &HashMap<InHashKey, Vec<BqValue>>,
    sample: &BqValue,
) -> BqResult<bool> {
    if matches!(val, BqValue::Float64(f) if f.is_nan()) {
        if discriminant(val) != discriminant(sample) {
            let _ = ops::sql_values_equal(val, sample)?;
        }
        return Ok(false);
    }
    if let Some(k) = value_to_in_key(val) {
        if let Some(cands) = buckets.get(&k) {
            for cand in cands {
                if matches!(ops::sql_values_equal(val, cand)?, Some(true)) {
                    return Ok(true);
                }
            }
        }
        if discriminant(val) != discriminant(sample) {
            let _ = ops::sql_values_equal(val, sample)?;
        }
        return Ok(false);
    }
    let _ = ops::sql_values_equal(val, sample)?;
    Ok(false)
}

fn probe_multi_keys(
    keys: &[BqValue],
    index: &ExistsKeyIndex,
    residual_filters: &[Expr],
    outer_row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<bool> {
    let sample = match index {
        ExistsKeyIndex::MultiHashed { sample, .. }
        | ExistsKeyIndex::ResidualBuckets { sample, .. } => sample,
        ExistsKeyIndex::Empty
        | ExistsKeyIndex::SingleInt64(_)
        | ExistsKeyIndex::SingleString(_)
        | ExistsKeyIndex::SingleHashed { .. } => return Ok(false),
    };
    let mut hkey = Vec::with_capacity(keys.len());
    for (v, s) in keys.iter().zip(sample.iter()) {
        if matches!(v, BqValue::Float64(f) if f.is_nan()) {
            if discriminant(v) != discriminant(s) {
                let _ = ops::sql_values_equal(v, s)?;
            }
            return Ok(false);
        }
        let Some(k) = value_to_in_key(v) else {
            let _ = ops::sql_values_equal(v, s)?;
            return Ok(false);
        };
        hkey.push(k);
    }
    match index {
        ExistsKeyIndex::MultiHashed { buckets, .. } => {
            if let Some(cands) = buckets.get(&hkey) {
                for cand in cands {
                    if tuples_sql_equal(keys, cand)? {
                        return Ok(true);
                    }
                }
            }
            check_tuple_types(keys, sample)?;
            Ok(false)
        }
        ExistsKeyIndex::ResidualBuckets { buckets, .. } => {
            if let Some(cands) = buckets.get(&hkey) {
                let owned_outer = outer_row.as_eval_row();
                let sub_ctx = ctx.with_outer(owned_outer.as_ref());
                for (cand_keys, inner_row) in cands {
                    if tuples_sql_equal(keys, cand_keys)?
                        && eval_all_predicates(residual_filters, inner_row, &sub_ctx)?
                    {
                        return Ok(true);
                    }
                }
            }
            check_tuple_types(keys, sample)?;
            Ok(false)
        }
        ExistsKeyIndex::Empty
        | ExistsKeyIndex::SingleInt64(_)
        | ExistsKeyIndex::SingleString(_)
        | ExistsKeyIndex::SingleHashed { .. } => Ok(false),
    }
}

fn tuples_sql_equal(lhs: &[BqValue], rhs: &[BqValue]) -> BqResult<bool> {
    for (l, r) in lhs.iter().zip(rhs.iter()) {
        if !matches!(ops::sql_values_equal(l, r)?, Some(true)) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn check_tuple_types(lhs: &[BqValue], sample: &[BqValue]) -> BqResult<()> {
    for (l, s) in lhs.iter().zip(sample.iter()) {
        if discriminant(l) != discriminant(s) {
            let _ = ops::sql_values_equal(l, s)?;
        }
    }
    Ok(())
}

fn eval_all_predicates(
    preds: &[Expr],
    inner_row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<bool> {
    for pred in preds {
        let val = eval_expr(pred, inner_row, ctx)?;
        if !matches!(to_opt_bool(&val)?, Some(true)) {
            return Ok(false);
        }
    }
    Ok(true)
}
