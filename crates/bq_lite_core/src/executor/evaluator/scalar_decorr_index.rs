use std::collections::HashMap;
use std::mem::discriminant;

use crate::ast::Expr;
use crate::error::BqResult;
use crate::executor::context::{EvalRow, ExecContext, RowRef};
use crate::types::BqValue;

use super::eval_expr;
use super::in_index::value_to_in_key;
use super::ops::{self, to_opt_bool};
use super::scalar_decorr::{BucketEvalSpec, BucketVal};
use super::subquery_cache::InHashKey;

type SingleHashedMap = HashMap<InHashKey, Vec<(BqValue, BucketVal)>>;
type MultiHashedMap = HashMap<Vec<InHashKey>, Vec<(Vec<BqValue>, BucketVal)>>;
type SingleGroupedMap = HashMap<InHashKey, Vec<(BqValue, Vec<usize>)>>;
type MultiGroupedMap = HashMap<Vec<InHashKey>, Vec<(Vec<BqValue>, Vec<usize>)>>;
type ResidualBucketMap = HashMap<Vec<InHashKey>, Vec<(Vec<BqValue>, EvalRow)>>;

#[derive(Debug)]
pub(super) enum ScalarKeyIndex {
    Empty,
    SingleInt64(HashMap<i64, BucketVal>),
    SingleString(HashMap<String, BucketVal>),
    SingleHashed {
        buckets: SingleHashedMap,
        sample: BqValue,
    },
    MultiHashed {
        buckets: MultiHashedMap,
        sample: Vec<BqValue>,
    },
    ResidualBuckets {
        buckets: ResidualBucketMap,
        sample: Vec<BqValue>,
        spec: Box<BucketEvalSpec>,
    },
}

enum KeyTupleOutcome {
    Ready(Vec<InHashKey>, Vec<BqValue>),
    SkipNull,
    Unhashable,
}

pub(super) fn build_scalar_index(
    rows: Vec<EvalRow>,
    inner_key_exprs: &[Expr],
    has_residual: bool,
    spec: BucketEvalSpec,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<ScalarKeyIndex>> {
    if rows.is_empty() {
        return Ok(Some(ScalarKeyIndex::Empty));
    }
    if has_residual {
        return build_residual_index(rows, inner_key_exprs, spec, ctx);
    }
    if let [only_expr] = inner_key_exprs {
        return build_single_key_index(&rows, only_expr, &spec, ctx);
    }
    build_multi_key_index(&rows, inner_key_exprs, &spec, ctx)
}

fn build_single_key_index(
    rows: &[EvalRow],
    key_expr: &Expr,
    spec: &BucketEvalSpec,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<ScalarKeyIndex>> {
    let mut keyed: Vec<(BqValue, usize)> = Vec::with_capacity(rows.len());
    let mut all_int64 = true;
    let mut all_string = true;
    for (idx, row) in rows.iter().enumerate() {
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
        keyed.push((v, idx));
    }
    if keyed.is_empty() {
        return Ok(Some(ScalarKeyIndex::Empty));
    }
    if all_int64 {
        return build_single_int64_index(rows, keyed, spec, ctx);
    }
    if all_string {
        return build_single_string_index(rows, keyed, spec, ctx);
    }
    build_single_hashed_index(rows, keyed, spec, ctx)
}

fn build_single_int64_index(
    rows: &[EvalRow],
    keyed: Vec<(BqValue, usize)>,
    spec: &BucketEvalSpec,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<ScalarKeyIndex>> {
    let mut groups: HashMap<i64, Vec<usize>> = HashMap::new();
    for (v, idx) in keyed {
        if let BqValue::Int64(n) = v {
            groups.entry(n).or_default().push(idx);
        }
    }
    let mut map = HashMap::with_capacity(groups.len());
    for (k, indices) in groups {
        let val = spec.eval_bucket(rows, Some(&indices), ctx)?;
        map.insert(k, val);
    }
    Ok(Some(ScalarKeyIndex::SingleInt64(map)))
}

fn build_single_string_index(
    rows: &[EvalRow],
    keyed: Vec<(BqValue, usize)>,
    spec: &BucketEvalSpec,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<ScalarKeyIndex>> {
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (v, idx) in keyed {
        if let BqValue::String(s) = v {
            groups.entry(s).or_default().push(idx);
        }
    }
    let mut map = HashMap::with_capacity(groups.len());
    for (k, indices) in groups {
        let val = spec.eval_bucket(rows, Some(&indices), ctx)?;
        map.insert(k, val);
    }
    Ok(Some(ScalarKeyIndex::SingleString(map)))
}

fn build_single_hashed_index(
    rows: &[EvalRow],
    keyed: Vec<(BqValue, usize)>,
    spec: &BucketEvalSpec,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<ScalarKeyIndex>> {
    let sample = keyed.first().map_or(BqValue::Null, |(v, _)| v.clone());
    let mut grouped: SingleGroupedMap = HashMap::new();
    for (v, idx) in keyed {
        let Some(hk) = value_to_in_key(&v) else {
            return Ok(None);
        };
        let entries = grouped.entry(hk).or_default();
        let mut matched = false;
        for (ek, indices) in entries.iter_mut() {
            if matches!(ops::sql_values_equal(ek, &v)?, Some(true)) {
                indices.push(idx);
                matched = true;
                break;
            }
        }
        if !matched {
            entries.push((v, vec![idx]));
        }
    }
    let mut buckets: SingleHashedMap = HashMap::with_capacity(grouped.len());
    for (hk, entries) in grouped {
        let mut built = Vec::with_capacity(entries.len());
        for (key_val, indices) in entries {
            let bv = spec.eval_bucket(rows, Some(&indices), ctx)?;
            built.push((key_val, bv));
        }
        buckets.insert(hk, built);
    }
    Ok(Some(ScalarKeyIndex::SingleHashed { buckets, sample }))
}

fn build_multi_key_index(
    rows: &[EvalRow],
    key_exprs: &[Expr],
    spec: &BucketEvalSpec,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<ScalarKeyIndex>> {
    let mut grouped: MultiGroupedMap = HashMap::new();
    let mut sample: Option<Vec<BqValue>> = None;
    for (idx, row) in rows.iter().enumerate() {
        match eval_row_key_tuple(row, key_exprs, ctx)? {
            KeyTupleOutcome::Ready(hkey, vals) => {
                if sample.is_none() {
                    sample = Some(vals.clone());
                }
                let entries = grouped.entry(hkey).or_default();
                let mut matched = false;
                for (ek, indices) in entries.iter_mut() {
                    if tuples_sql_equal(ek, &vals)? {
                        indices.push(idx);
                        matched = true;
                        break;
                    }
                }
                if !matched {
                    entries.push((vals, vec![idx]));
                }
            }
            KeyTupleOutcome::SkipNull => {}
            KeyTupleOutcome::Unhashable => return Ok(None),
        }
    }
    let Some(sample_vals) = sample else {
        return Ok(Some(ScalarKeyIndex::Empty));
    };
    let mut buckets: MultiHashedMap = HashMap::with_capacity(grouped.len());
    for (hk, entries) in grouped {
        let mut built = Vec::with_capacity(entries.len());
        for (key_vals, indices) in entries {
            let bv = spec.eval_bucket(rows, Some(&indices), ctx)?;
            built.push((key_vals, bv));
        }
        buckets.insert(hk, built);
    }
    Ok(Some(ScalarKeyIndex::MultiHashed {
        buckets,
        sample: sample_vals,
    }))
}

fn build_residual_index(
    rows: Vec<EvalRow>,
    key_exprs: &[Expr],
    spec: BucketEvalSpec,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<ScalarKeyIndex>> {
    let mut buckets: ResidualBucketMap = HashMap::new();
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
    Ok(Some(sample.map_or(ScalarKeyIndex::Empty, |s| {
        ScalarKeyIndex::ResidualBuckets {
            buckets,
            sample: s,
            spec: Box::new(spec),
        }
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

pub(super) fn probe_single_key(
    val: &BqValue,
    index: &ScalarKeyIndex,
    empty_result: &BqValue,
    residual_filters: &[Expr],
    outer_row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    if val.is_null() {
        return Ok(empty_result.clone());
    }
    match index {
        ScalarKeyIndex::Empty => Ok(empty_result.clone()),
        ScalarKeyIndex::SingleInt64(map) => probe_single_int64(val, map, empty_result),
        ScalarKeyIndex::SingleString(map) => probe_single_string(val, map, empty_result),
        ScalarKeyIndex::SingleHashed { buckets, sample } => {
            probe_single_hashed(val, buckets, sample, empty_result)
        }
        ScalarKeyIndex::MultiHashed { .. } | ScalarKeyIndex::ResidualBuckets { .. } => {
            probe_multi_keys(
                std::slice::from_ref(val),
                index,
                empty_result,
                residual_filters,
                outer_row,
                ctx,
            )
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "Range-checked finite integral f64 cast verified with sql_values_equal"
)]
fn probe_single_int64(
    val: &BqValue,
    map: &HashMap<i64, BucketVal>,
    empty_result: &BqValue,
) -> BqResult<BqValue> {
    if let BqValue::Int64(n) = val {
        return map
            .get(n)
            .map_or_else(|| Ok(empty_result.clone()), BucketVal::resolve);
    }
    if let BqValue::Float64(f) = val {
        let min_i64 = i64::MIN as f64;
        if f.is_finite() && f.fract() == 0.0 && *f >= min_i64 && *f < -min_i64 {
            let cand = *f as i64;
            if let Some(bv) = map.get(&cand) {
                if matches!(
                    ops::sql_values_equal(val, &BqValue::Int64(cand))?,
                    Some(true)
                ) {
                    return bv.resolve();
                }
            }
        }
        return Ok(empty_result.clone());
    }
    if matches!(val, BqValue::Numeric(_) | BqValue::BigNumeric(_)) {
        for (&n, bv) in map {
            if matches!(ops::sql_values_equal(val, &BqValue::Int64(n))?, Some(true)) {
                return bv.resolve();
            }
        }
        return Ok(empty_result.clone());
    }
    if let Some(&first) = map.keys().next() {
        let _ = ops::sql_values_equal(val, &BqValue::Int64(first))?;
    }
    Ok(empty_result.clone())
}

fn probe_single_string(
    val: &BqValue,
    map: &HashMap<String, BucketVal>,
    empty_result: &BqValue,
) -> BqResult<BqValue> {
    if let BqValue::String(s) = val {
        return map
            .get(s.as_str())
            .map_or_else(|| Ok(empty_result.clone()), BucketVal::resolve);
    }
    if let Some(first) = map.keys().next() {
        let _ = ops::sql_values_equal(val, &BqValue::String(first.clone()))?;
    }
    Ok(empty_result.clone())
}

fn probe_single_hashed(
    val: &BqValue,
    buckets: &SingleHashedMap,
    sample: &BqValue,
    empty_result: &BqValue,
) -> BqResult<BqValue> {
    if matches!(val, BqValue::Float64(f) if f.is_nan()) {
        if discriminant(val) != discriminant(sample) {
            let _ = ops::sql_values_equal(val, sample)?;
        }
        return Ok(empty_result.clone());
    }
    if let Some(k) = value_to_in_key(val) {
        if let Some(cands) = buckets.get(&k) {
            for (cand_key, bv) in cands {
                if matches!(ops::sql_values_equal(val, cand_key)?, Some(true)) {
                    return bv.resolve();
                }
            }
        }
        if discriminant(val) != discriminant(sample) {
            let _ = ops::sql_values_equal(val, sample)?;
        }
        return Ok(empty_result.clone());
    }
    let _ = ops::sql_values_equal(val, sample)?;
    Ok(empty_result.clone())
}

pub(super) fn probe_multi_keys(
    keys: &[BqValue],
    index: &ScalarKeyIndex,
    empty_result: &BqValue,
    residual_filters: &[Expr],
    outer_row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let sample = match index {
        ScalarKeyIndex::MultiHashed { sample, .. }
        | ScalarKeyIndex::ResidualBuckets { sample, .. } => sample,
        ScalarKeyIndex::Empty
        | ScalarKeyIndex::SingleInt64(_)
        | ScalarKeyIndex::SingleString(_)
        | ScalarKeyIndex::SingleHashed { .. } => return Ok(empty_result.clone()),
    };
    let mut hkey = Vec::with_capacity(keys.len());
    for (v, s) in keys.iter().zip(sample.iter()) {
        if matches!(v, BqValue::Float64(f) if f.is_nan()) {
            if discriminant(v) != discriminant(s) {
                let _ = ops::sql_values_equal(v, s)?;
            }
            return Ok(empty_result.clone());
        }
        let Some(k) = value_to_in_key(v) else {
            let _ = ops::sql_values_equal(v, s)?;
            return Ok(empty_result.clone());
        };
        hkey.push(k);
    }
    match index {
        ScalarKeyIndex::MultiHashed { buckets, .. } => {
            if let Some(cands) = buckets.get(&hkey) {
                for (cand_keys, bv) in cands {
                    if tuples_sql_equal(keys, cand_keys)? {
                        return bv.resolve();
                    }
                }
            }
            check_tuple_types(keys, sample)?;
            Ok(empty_result.clone())
        }
        ScalarKeyIndex::ResidualBuckets { buckets, spec, .. } => {
            if let Some(cands) = buckets.get(&hkey) {
                let owned_outer = outer_row.as_eval_row();
                let sub_ctx = ctx.with_outer(owned_outer.as_ref());
                let mut matched = Vec::new();
                for (cand_keys, inner_row) in cands {
                    if tuples_sql_equal(keys, cand_keys)?
                        && eval_all_predicates(residual_filters, inner_row, &sub_ctx)?
                    {
                        matched.push(inner_row.clone());
                    }
                }
                if !matched.is_empty() {
                    return spec.eval_bucket(&matched, None, &sub_ctx)?.resolve();
                }
            }
            check_tuple_types(keys, sample)?;
            Ok(empty_result.clone())
        }
        ScalarKeyIndex::Empty
        | ScalarKeyIndex::SingleInt64(_)
        | ScalarKeyIndex::SingleString(_)
        | ScalarKeyIndex::SingleHashed { .. } => Ok(empty_result.clone()),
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
