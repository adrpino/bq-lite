use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use crate::ast::{Expr, Join, JoinConstraint, JoinKind, TableFactor, TableWithJoins};
use crate::error::BqResult;
use crate::executor::context::{ColSlot, EvalRow, ExecContext, RowSchema};
use crate::executor::evaluator::eval_expr;
use crate::types::BqValue;

use super::chunk_source::{resolve_chunk_source, ChunkSource};
use super::cross_stream::is_correlated_array_for_schema;
use super::from::eval_table_factor;
use super::joins_hash::{
    extract_equi_pairs, fast_values_equal, value_to_join_key, verify_on_predicate, JoinKey,
};
use super::joins_using::JoinOutputPlan;
use super::schema::{infer_table_factor_schema, null_out_eval_row};
use super::unnest_independence::unnest_is_independent_of_left;

enum OwnedKeyAcc {
    ColSlot {
        schema: Arc<RowSchema>,
        slot: usize,
        expr: Expr,
    },
    Expr(Expr),
}

impl OwnedKeyAcc {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "Only plain column idents and table.col paths resolve to direct column slots"
    )]
    fn resolve(expr: Expr, schema: &Arc<RowSchema>) -> Self {
        match &expr {
            Expr::Ident(id) => {
                if let Ok(Some(ColSlot::Col(slot))) = schema.lookup_ident_slot(&id.value) {
                    return Self::ColSlot {
                        schema: Arc::clone(schema),
                        slot,
                        expr,
                    };
                }
            }
            Expr::CompoundIdent(parts) => {
                if let [first, second] = parts.as_slice() {
                    if let Some(ColSlot::Col(slot)) =
                        schema.lookup_qualified_slot(&first.value, &second.value)
                    {
                        return Self::ColSlot {
                            schema: Arc::clone(schema),
                            slot,
                            expr,
                        };
                    }
                }
            }
            _ => {}
        }
        Self::Expr(expr)
    }

    #[inline]
    fn eval_ref<'r>(&self, row: &'r EvalRow, ctx: &ExecContext<'_>) -> BqResult<Cow<'r, BqValue>> {
        match self {
            Self::ColSlot { schema, slot, expr } => {
                if Arc::ptr_eq(&row.schema, schema) {
                    if let Some(val) = row.values.get(*slot) {
                        return Ok(Cow::Borrowed(val));
                    }
                }
                Ok(Cow::Owned(eval_expr(expr, row, ctx)?))
            }
            Self::Expr(expr) => Ok(Cow::Owned(eval_expr(expr, row, ctx)?)),
        }
    }
}

enum StreamHashIndex {
    Single {
        left_acc: OwnedKeyAcc,
        right_acc: OwnedKeyAcc,
        map: HashMap<JoinKey, Vec<usize>>,
    },
    Multi {
        left_accs: Vec<OwnedKeyAcc>,
        right_accs: Vec<OwnedKeyAcc>,
        map: HashMap<Vec<JoinKey>, Vec<usize>>,
    },
}

struct JoinStreamStep<'a> {
    join: &'a Join,
    right_rows: Vec<EvalRow>,
    right_null: EvalRow,
    plan: JoinOutputPlan,
    pure_equi: bool,
    index: StreamHashIndex,
}

/// Streaming lookup hash-join chain over a chunked left source (`INNER` / `LEFT` joins).
///
/// Materializes only the right-side build tables and their hash indexes; streams the left
/// side one row at a time so memory stays `O(right_tables)` instead of `O(left_rows * joins)`.
pub(super) struct JoinStreamPlan<'a> {
    source: ChunkSource,
    left_schema: Arc<RowSchema>,
    steps: Vec<JoinStreamStep<'a>>,
    out_schema: Arc<RowSchema>,
}

impl JoinStreamPlan<'_> {
    pub(super) const fn out_schema(&self) -> &Arc<RowSchema> {
        &self.out_schema
    }

    pub(super) fn for_each_row(
        &self,
        ctx: &ExecContext<'_>,
        mut f: impl FnMut(&EvalRow) -> BqResult<bool>,
    ) -> BqResult<()> {
        let mut keep_going = true;
        self.source.for_each_row(ctx.storage, |raw_row| {
            if !keep_going {
                return Ok(false);
            }
            let lrow = EvalRow::from_schema(Arc::clone(&self.left_schema), raw_row.clone());
            keep_going = probe_chain(&self.steps, &lrow, ctx, &mut f)?;
            Ok(keep_going)
        })
    }
}

pub(super) fn plan_join_stream<'a>(
    from: &'a [TableWithJoins],
    ctx: &ExecContext<'_>,
) -> BqResult<Option<JoinStreamPlan<'a>>> {
    let [only] = from else {
        return Ok(None);
    };
    if only.joins.is_empty() {
        return Ok(None);
    }
    let Some((source, left_schema)) = resolve_chunk_source(&only.relation, ctx)? else {
        return Ok(None);
    };

    let mut cur_schema = Arc::clone(&left_schema);
    let mut steps = Vec::with_capacity(only.joins.len());

    for join in &only.joins {
        let Some(step) = build_join_step(join, &cur_schema, ctx)? else {
            return Ok(None);
        };
        cur_schema = step.plan.out_schema();
        steps.push(step);
    }

    Ok(Some(JoinStreamPlan {
        source,
        left_schema,
        steps,
        out_schema: cur_schema,
    }))
}

fn build_join_step<'a>(
    join: &'a Join,
    left_schema: &Arc<RowSchema>,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<JoinStreamStep<'a>>> {
    if !matches!(join.kind, JoinKind::Inner | JoinKind::Left)
        || matches!(join.constraint, JoinConstraint::None)
    {
        return Ok(None);
    }
    if let TableFactor::Unnest { expr, .. } = &join.relation {
        if !unnest_is_independent_of_left(expr, left_schema) {
            return Ok(None);
        }
    }
    if is_correlated_array_for_schema(&join.relation, left_schema) {
        return Ok(None);
    }

    let right_rows = eval_table_factor(&join.relation, None, ctx)?;
    let right_schema = right_rows
        .first()
        .map(null_out_eval_row)
        .map_or_else(|| infer_table_factor_schema(&join.relation, None, ctx), Ok)?;
    let left_schema_row = EvalRow::from_schema(
        Arc::clone(left_schema),
        vec![BqValue::Null; left_schema.cols.len()],
    );
    if let JoinConstraint::Using(cols) = &join.constraint {
        for col in cols {
            if left_schema_row.resolve_ident(&col.value)?.is_none()
                || right_schema.resolve_ident(&col.value)?.is_none()
            {
                return Ok(None);
            }
        }
    }

    let (pairs, pure_equi) = extract_equi_pairs(&join.constraint, &left_schema_row, &right_schema);
    if pairs.is_empty() {
        return Ok(None);
    }

    let Some(index) =
        build_stream_index(pairs, left_schema, &right_schema.schema, &right_rows, ctx)?
    else {
        return Ok(None);
    };

    let right_null = null_out_eval_row(&right_schema);
    let plan = JoinOutputPlan::new(left_schema, &right_schema.schema, &join.constraint);
    Ok(Some(JoinStreamStep {
        join,
        right_rows,
        right_null,
        plan,
        pure_equi,
        index,
    }))
}

fn build_stream_index(
    pairs: Vec<(Expr, Expr)>,
    left_schema: &Arc<RowSchema>,
    right_schema: &Arc<RowSchema>,
    right_rows: &[EvalRow],
    ctx: &ExecContext<'_>,
) -> BqResult<Option<StreamHashIndex>> {
    if pairs.len() == 1 {
        let mut iter = pairs.into_iter();
        let Some((le, re)) = iter.next() else {
            return Ok(None);
        };
        let left_acc = OwnedKeyAcc::resolve(le, left_schema);
        let right_acc = OwnedKeyAcc::resolve(re, right_schema);
        let mut map: HashMap<JoinKey, Vec<usize>> = HashMap::with_capacity(right_rows.len());
        for (r_idx, rrow) in right_rows.iter().enumerate() {
            let val = right_acc.eval_ref(rrow, ctx)?;
            if is_null_or_nan(val.as_ref()) {
                continue;
            }
            let Some(k) = value_to_join_key(val.as_ref()) else {
                return Ok(None);
            };
            map.entry(k).or_default().push(r_idx);
        }
        return Ok(Some(StreamHashIndex::Single {
            left_acc,
            right_acc,
            map,
        }));
    }

    let mut left_accs = Vec::with_capacity(pairs.len());
    let mut right_accs = Vec::with_capacity(pairs.len());
    for (le, re) in pairs {
        left_accs.push(OwnedKeyAcc::resolve(le, left_schema));
        right_accs.push(OwnedKeyAcc::resolve(re, right_schema));
    }
    let mut map: HashMap<Vec<JoinKey>, Vec<usize>> = HashMap::with_capacity(right_rows.len());
    for (r_idx, rrow) in right_rows.iter().enumerate() {
        let mut keys = Vec::with_capacity(right_accs.len());
        let mut skip = false;
        for racc in &right_accs {
            let val = racc.eval_ref(rrow, ctx)?;
            if is_null_or_nan(val.as_ref()) {
                skip = true;
                break;
            }
            let Some(k) = value_to_join_key(val.as_ref()) else {
                return Ok(None);
            };
            keys.push(k);
        }
        if !skip {
            map.entry(keys).or_default().push(r_idx);
        }
    }
    Ok(Some(StreamHashIndex::Multi {
        left_accs,
        right_accs,
        map,
    }))
}

#[inline]
fn is_null_or_nan(val: &BqValue) -> bool {
    val.is_null() || matches!(val, BqValue::Float64(f) if f.is_nan())
}

fn probe_chain(
    steps: &[JoinStreamStep<'_>],
    cur_row: &EvalRow,
    ctx: &ExecContext<'_>,
    emit: &mut impl FnMut(&EvalRow) -> BqResult<bool>,
) -> BqResult<bool> {
    let Some((step, rest)) = steps.split_first() else {
        return emit(cur_row);
    };
    let mut matched_any = false;
    let keep = match &step.index {
        StreamHashIndex::Single {
            left_acc,
            right_acc,
            map,
        } => probe_single_step(
            step,
            rest,
            (left_acc, right_acc, map),
            cur_row,
            &mut matched_any,
            ctx,
            emit,
        )?,
        StreamHashIndex::Multi {
            left_accs,
            right_accs,
            map,
        } => probe_multi_step(
            step,
            rest,
            (left_accs, right_accs, map),
            cur_row,
            &mut matched_any,
            ctx,
            emit,
        )?,
    };
    if !keep {
        return Ok(false);
    }
    if !matched_any && step.join.kind == JoinKind::Left {
        let next = step
            .plan
            .combine(cur_row, &step.right_null, &step.join.constraint);
        return probe_chain(rest, &next, ctx, emit);
    }
    Ok(true)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Single-key streaming hash probe carries step, remaining chain, key accessors/index, row, match flag, context, and sink"
)]
fn probe_single_step(
    step: &JoinStreamStep<'_>,
    rest: &[JoinStreamStep<'_>],
    idx: (&OwnedKeyAcc, &OwnedKeyAcc, &HashMap<JoinKey, Vec<usize>>),
    cur_row: &EvalRow,
    matched_any: &mut bool,
    ctx: &ExecContext<'_>,
    emit: &mut impl FnMut(&EvalRow) -> BqResult<bool>,
) -> BqResult<bool> {
    let (left_acc, right_acc, map) = idx;
    let lval = left_acc.eval_ref(cur_row, ctx)?;
    if is_null_or_nan(lval.as_ref()) {
        return Ok(true);
    }
    let Some(key) = value_to_join_key(lval.as_ref()) else {
        return probe_linear_fallback(step, rest, cur_row, matched_any, ctx, emit);
    };
    let Some(cands) = map.get(&key) else {
        return Ok(true);
    };
    for &r_idx in cands {
        let Some(rrow) = step.right_rows.get(r_idx) else {
            continue;
        };
        let ok = if step.pure_equi {
            let rval = right_acc.eval_ref(rrow, ctx)?;
            fast_values_equal(lval.as_ref(), rval.as_ref())?
        } else {
            verify_on_predicate(&step.join.constraint, cur_row, rrow, ctx)?
        };
        if ok {
            *matched_any = true;
            let next = step.plan.combine(cur_row, rrow, &step.join.constraint);
            if !probe_chain(rest, &next, ctx, emit)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

type MultiKeyIndexRef<'a> = (
    &'a [OwnedKeyAcc],
    &'a [OwnedKeyAcc],
    &'a HashMap<Vec<JoinKey>, Vec<usize>>,
);

#[expect(
    clippy::too_many_arguments,
    reason = "Multi-key streaming hash probe carries step, remaining chain, key accessors/index, row, match flag, context, and sink"
)]
fn probe_multi_step(
    step: &JoinStreamStep<'_>,
    rest: &[JoinStreamStep<'_>],
    idx: MultiKeyIndexRef<'_>,
    cur_row: &EvalRow,
    matched_any: &mut bool,
    ctx: &ExecContext<'_>,
    emit: &mut impl FnMut(&EvalRow) -> BqResult<bool>,
) -> BqResult<bool> {
    let (left_accs, right_accs, map) = idx;
    let mut keys = Vec::with_capacity(left_accs.len());
    let mut lvals = Vec::with_capacity(left_accs.len());
    for lacc in left_accs {
        let lv = lacc.eval_ref(cur_row, ctx)?;
        if is_null_or_nan(lv.as_ref()) {
            return Ok(true);
        }
        let Some(k) = value_to_join_key(lv.as_ref()) else {
            return probe_linear_fallback(step, rest, cur_row, matched_any, ctx, emit);
        };
        keys.push(k);
        lvals.push(lv);
    }
    let Some(cands) = map.get(&keys) else {
        return Ok(true);
    };
    for &r_idx in cands {
        let Some(rrow) = step.right_rows.get(r_idx) else {
            continue;
        };
        let ok = if step.pure_equi {
            verify_multi_vals(&lvals, right_accs, rrow, ctx)?
        } else {
            verify_on_predicate(&step.join.constraint, cur_row, rrow, ctx)?
        };
        if ok {
            *matched_any = true;
            let next = step.plan.combine(cur_row, rrow, &step.join.constraint);
            if !probe_chain(rest, &next, ctx, emit)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn verify_multi_vals(
    lvals: &[Cow<'_, BqValue>],
    right_accs: &[OwnedKeyAcc],
    rrow: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<bool> {
    for (lv, racc) in lvals.iter().zip(right_accs) {
        let rv = racc.eval_ref(rrow, ctx)?;
        if !fast_values_equal(lv.as_ref(), rv.as_ref())? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn probe_linear_fallback(
    step: &JoinStreamStep<'_>,
    rest: &[JoinStreamStep<'_>],
    cur_row: &EvalRow,
    matched_any: &mut bool,
    ctx: &ExecContext<'_>,
    emit: &mut impl FnMut(&EvalRow) -> BqResult<bool>,
) -> BqResult<bool> {
    for rrow in &step.right_rows {
        let ok = match &step.join.constraint {
            JoinConstraint::On(_) => {
                verify_on_predicate(&step.join.constraint, cur_row, rrow, ctx)?
            }
            JoinConstraint::Using(cols) => {
                let mut eq = true;
                for col in cols {
                    let lv = cur_row
                        .resolve_ident(&col.value)?
                        .map_or(&BqValue::Null, |b| b.value);
                    let rv = rrow
                        .resolve_ident(&col.value)?
                        .map_or(&BqValue::Null, |b| b.value);
                    if lv.is_null() || rv.is_null() || !fast_values_equal(lv, rv)? {
                        eq = false;
                        break;
                    }
                }
                eq
            }
            JoinConstraint::None => true,
        };
        if ok {
            *matched_any = true;
            let next = step.plan.combine(cur_row, rrow, &step.join.constraint);
            if !probe_chain(rest, &next, ctx, emit)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}
