use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use crate::ast::{JoinConstraint, JoinKind};
use crate::error::BqResult;
use crate::executor::context::{EvalRow, ExecContext, RowRef, RowSchema};
use crate::types::BqValue;

use super::join_stream::{JoinStreamStep, OwnedKeyAcc, StreamBranchIndex, StreamHashIndex};
use super::joins_hash::{
    fast_values_equal, fast_values_match, value_to_join_key_for_op, verify_on_predicate, EquiOp,
    JoinKey, KeySlot,
};

pub(super) struct JoinRowScratch {
    pub(super) values: Vec<BqValue>,
    pub(super) pseudo: Vec<BqValue>,
}

pub(super) struct StreamSeenState {
    marks: Vec<u32>,
    gen: u32,
}

impl StreamSeenState {
    pub(super) fn new(len: usize) -> Self {
        Self {
            marks: vec![0; len],
            gen: 0,
        }
    }

    fn next_row(&mut self) {
        if self.gen == u32::MAX {
            self.marks.fill(0);
            self.gen = 1;
        } else {
            self.gen += 1;
        }
    }

    #[inline]
    fn is_seen(&self, idx: usize) -> bool {
        self.marks.get(idx).copied() == Some(self.gen)
    }

    #[inline]
    fn mark(&mut self, idx: usize) {
        if let Some(slot) = self.marks.get_mut(idx) {
            *slot = self.gen;
        }
    }
}

pub(super) fn probe_single_equi_ref(
    left_schema: &Arc<RowSchema>,
    raw_row: &[BqValue],
    step: &JoinStreamStep<'_>,
    scratch: &mut JoinRowScratch,
    ctx: &ExecContext<'_>,
    f: &mut impl FnMut(RowRef<'_>) -> BqResult<bool>,
) -> BqResult<bool> {
    let StreamHashIndex::Single {
        left_acc,
        right_acc,
        op,
        map,
    } = &step.index
    else {
        return Ok(true);
    };
    let lref = RowRef::Borrowed {
        schema: left_schema,
        values: raw_row,
        pseudo_values: &[],
    };
    let lval = left_acc.eval_row_ref(lref, ctx)?;
    let mut matched_any = false;
    match value_to_join_key_for_op(lval.as_ref(), *op) {
        KeySlot::Key(key) => {
            if let Some(cands) = map.get(&key) {
                for &r_idx in cands {
                    let Some(rrow) = step.right_rows.get(r_idx) else {
                        continue;
                    };
                    let rval = right_acc.eval_ref(rrow, ctx)?;
                    if fast_values_match(lval.as_ref(), rval.as_ref(), *op)? {
                        matched_any = true;
                        if !emit_combined_ref(step, left_schema, raw_row, rrow, scratch, f)? {
                            return Ok(false);
                        }
                    }
                }
            }
        }
        KeySlot::Skip => {}
        KeySlot::Unhashable => {
            let lrow = EvalRow::from_schema(Arc::clone(left_schema), raw_row.to_vec());
            let mut keep = true;
            keep &= probe_linear_fallback(
                step,
                &[],
                &mut [],
                &lrow,
                None,
                &mut matched_any,
                ctx,
                &mut |row| {
                    f(RowRef::Borrowed {
                        schema: &row.schema,
                        values: row.values.as_slice(),
                        pseudo_values: row.pseudo_values.as_slice(),
                    })
                },
            )?;
            if !keep {
                return Ok(false);
            }
        }
    }
    if !matched_any && step.join.kind == JoinKind::Left {
        return emit_combined_ref(step, left_schema, raw_row, &step.right_null, scratch, f);
    }
    Ok(true)
}

#[inline]
fn emit_combined_ref(
    step: &JoinStreamStep<'_>,
    left_schema: &Arc<RowSchema>,
    raw_row: &[BqValue],
    rrow: &EvalRow,
    scratch: &mut JoinRowScratch,
    f: &mut impl FnMut(RowRef<'_>) -> BqResult<bool>,
) -> BqResult<bool> {
    if let Some(schema) = step.plan.combine_slices_into(
        left_schema,
        raw_row,
        rrow,
        &mut scratch.values,
        &mut scratch.pseudo,
    ) {
        return f(RowRef::Borrowed {
            schema,
            values: scratch.values.as_slice(),
            pseudo_values: scratch.pseudo.as_slice(),
        });
    }
    let lrow = EvalRow::from_schema(Arc::clone(left_schema), raw_row.to_vec());
    let next = step.plan.combine(&lrow, rrow, &step.join.constraint);
    f(RowRef::Borrowed {
        schema: &next.schema,
        values: next.values.as_slice(),
        pseudo_values: next.pseudo_values.as_slice(),
    })
}

pub(super) fn probe_chain(
    steps: &[JoinStreamStep<'_>],
    seen_states: &mut [StreamSeenState],
    cur_row: &EvalRow,
    ctx: &ExecContext<'_>,
    emit: &mut impl FnMut(&EvalRow) -> BqResult<bool>,
) -> BqResult<bool> {
    let Some((step, rest)) = steps.split_first() else {
        return emit(cur_row);
    };
    let (cur_seen, rest_seen) = seen_states
        .split_first_mut()
        .map_or((None, &mut [][..]), |(h, t)| (Some(h), t));
    let mut matched_any = false;
    let keep = match &step.index {
        StreamHashIndex::Single {
            left_acc,
            right_acc,
            op,
            map,
        } => probe_single_step(
            step,
            rest,
            rest_seen,
            (left_acc, right_acc, *op, step.pure_equi, map),
            cur_row,
            None,
            &mut matched_any,
            ctx,
            emit,
        )?,
        StreamHashIndex::Multi {
            left_accs,
            right_accs,
            ops,
            map,
        } => probe_multi_step(
            step,
            rest,
            rest_seen,
            (left_accs, right_accs, ops, step.pure_equi, map),
            cur_row,
            None,
            &mut matched_any,
            ctx,
            emit,
        )?,
        StreamHashIndex::Disjunctive { branches } => {
            let Some(seen) = cur_seen else {
                return Ok(true);
            };
            seen.next_row();
            probe_disjunctive_step(
                step,
                rest,
                rest_seen,
                branches,
                cur_row,
                seen,
                &mut matched_any,
                ctx,
                emit,
            )?
        }
    };
    if !keep {
        return Ok(false);
    }
    if !matched_any && step.join.kind == JoinKind::Left {
        let next = step
            .plan
            .combine(cur_row, &step.right_null, &step.join.constraint);
        return probe_chain(rest, rest_seen, &next, ctx, emit);
    }
    Ok(true)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Disjunctive streaming hash probe carries step, remaining chain, branches, row, dedup state, match flag, context, and sink"
)]
fn probe_disjunctive_step(
    step: &JoinStreamStep<'_>,
    rest: &[JoinStreamStep<'_>],
    rest_seen: &mut [StreamSeenState],
    branches: &[StreamBranchIndex],
    cur_row: &EvalRow,
    seen: &mut StreamSeenState,
    matched_any: &mut bool,
    ctx: &ExecContext<'_>,
    emit: &mut impl FnMut(&EvalRow) -> BqResult<bool>,
) -> BqResult<bool> {
    for branch in branches {
        let keep = match branch {
            StreamBranchIndex::Single {
                left_acc,
                right_acc,
                op,
                pure_equi,
                map,
            } => probe_single_step(
                step,
                rest,
                rest_seen,
                (left_acc, right_acc, *op, *pure_equi, map),
                cur_row,
                Some(seen),
                matched_any,
                ctx,
                emit,
            )?,
            StreamBranchIndex::Multi {
                left_accs,
                right_accs,
                ops,
                pure_equi,
                map,
            } => probe_multi_step(
                step,
                rest,
                rest_seen,
                (left_accs, right_accs, ops, *pure_equi, map),
                cur_row,
                Some(seen),
                matched_any,
                ctx,
                emit,
            )?,
        };
        if !keep {
            return Ok(false);
        }
    }
    Ok(true)
}

type SingleKeyIndexRef<'a> = (
    &'a OwnedKeyAcc,
    &'a OwnedKeyAcc,
    EquiOp,
    bool,
    &'a HashMap<JoinKey, Vec<usize>>,
);

#[expect(
    clippy::too_many_arguments,
    reason = "Single-key streaming hash probe carries step, remaining chain, key accessors/index, row, optional dedup state, match flag, context, and sink"
)]
fn probe_single_step(
    step: &JoinStreamStep<'_>,
    rest: &[JoinStreamStep<'_>],
    rest_seen: &mut [StreamSeenState],
    idx: SingleKeyIndexRef<'_>,
    cur_row: &EvalRow,
    mut seen: Option<&mut StreamSeenState>,
    matched_any: &mut bool,
    ctx: &ExecContext<'_>,
    emit: &mut impl FnMut(&EvalRow) -> BqResult<bool>,
) -> BqResult<bool> {
    let (left_acc, right_acc, op, pure_equi, map) = idx;
    let lval = left_acc.eval_ref(cur_row, ctx)?;
    let key = match value_to_join_key_for_op(lval.as_ref(), op) {
        KeySlot::Key(k) => k,
        KeySlot::Skip => return Ok(true),
        KeySlot::Unhashable => {
            return probe_linear_fallback(
                step,
                rest,
                rest_seen,
                cur_row,
                seen,
                matched_any,
                ctx,
                emit,
            );
        }
    };
    let Some(cands) = map.get(&key) else {
        return Ok(true);
    };
    for &r_idx in cands {
        if seen.as_deref().is_some_and(|s| s.is_seen(r_idx)) {
            continue;
        }
        let Some(rrow) = step.right_rows.get(r_idx) else {
            continue;
        };
        let ok = if pure_equi {
            let rval = right_acc.eval_ref(rrow, ctx)?;
            fast_values_match(lval.as_ref(), rval.as_ref(), op)?
        } else {
            verify_on_predicate(&step.join.constraint, cur_row, rrow, ctx)?
        };
        if ok {
            if let Some(s) = seen.as_deref_mut() {
                s.mark(r_idx);
            }
            *matched_any = true;
            let next = step.plan.combine(cur_row, rrow, &step.join.constraint);
            if !probe_chain(rest, rest_seen, &next, ctx, emit)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

type MultiKeyIndexRef<'a> = (
    &'a [OwnedKeyAcc],
    &'a [OwnedKeyAcc],
    &'a [EquiOp],
    bool,
    &'a HashMap<Vec<JoinKey>, Vec<usize>>,
);

#[expect(
    clippy::too_many_arguments,
    reason = "Multi-key streaming hash probe carries step, remaining chain, key accessors/index, row, optional dedup state, match flag, context, and sink"
)]
fn probe_multi_step(
    step: &JoinStreamStep<'_>,
    rest: &[JoinStreamStep<'_>],
    rest_seen: &mut [StreamSeenState],
    idx: MultiKeyIndexRef<'_>,
    cur_row: &EvalRow,
    mut seen: Option<&mut StreamSeenState>,
    matched_any: &mut bool,
    ctx: &ExecContext<'_>,
    emit: &mut impl FnMut(&EvalRow) -> BqResult<bool>,
) -> BqResult<bool> {
    let (left_accs, right_accs, ops, pure_equi, map) = idx;
    let mut keys = Vec::with_capacity(left_accs.len());
    let mut lvals = Vec::with_capacity(left_accs.len());
    for (lacc, &op) in left_accs.iter().zip(ops) {
        let lv = lacc.eval_ref(cur_row, ctx)?;
        match value_to_join_key_for_op(lv.as_ref(), op) {
            KeySlot::Key(k) => {
                keys.push(k);
                lvals.push(lv);
            }
            KeySlot::Skip => return Ok(true),
            KeySlot::Unhashable => {
                return probe_linear_fallback(
                    step,
                    rest,
                    rest_seen,
                    cur_row,
                    seen,
                    matched_any,
                    ctx,
                    emit,
                );
            }
        }
    }
    let Some(cands) = map.get(&keys) else {
        return Ok(true);
    };
    for &r_idx in cands {
        if seen.as_deref().is_some_and(|s| s.is_seen(r_idx)) {
            continue;
        }
        let Some(rrow) = step.right_rows.get(r_idx) else {
            continue;
        };
        let ok = if pure_equi {
            verify_multi_vals(&lvals, right_accs, ops, rrow, ctx)?
        } else {
            verify_on_predicate(&step.join.constraint, cur_row, rrow, ctx)?
        };
        if ok {
            if let Some(s) = seen.as_deref_mut() {
                s.mark(r_idx);
            }
            *matched_any = true;
            let next = step.plan.combine(cur_row, rrow, &step.join.constraint);
            if !probe_chain(rest, rest_seen, &next, ctx, emit)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn verify_multi_vals(
    lvals: &[Cow<'_, BqValue>],
    right_accs: &[OwnedKeyAcc],
    ops: &[EquiOp],
    rrow: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<bool> {
    for ((lv, racc), &op) in lvals.iter().zip(right_accs).zip(ops) {
        let rv = racc.eval_ref(rrow, ctx)?;
        if !fast_values_match(lv.as_ref(), rv.as_ref(), op)? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Linear fallback mirrors streaming probe signature with optional dedup tracker"
)]
fn probe_linear_fallback(
    step: &JoinStreamStep<'_>,
    rest: &[JoinStreamStep<'_>],
    rest_seen: &mut [StreamSeenState],
    cur_row: &EvalRow,
    mut seen: Option<&mut StreamSeenState>,
    matched_any: &mut bool,
    ctx: &ExecContext<'_>,
    emit: &mut impl FnMut(&EvalRow) -> BqResult<bool>,
) -> BqResult<bool> {
    for (r_idx, rrow) in step.right_rows.iter().enumerate() {
        if seen.as_deref().is_some_and(|s| s.is_seen(r_idx)) {
            continue;
        }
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
            if let Some(s) = seen.as_deref_mut() {
                s.mark(r_idx);
            }
            *matched_any = true;
            let next = step.plan.combine(cur_row, rrow, &step.join.constraint);
            if !probe_chain(rest, rest_seen, &next, ctx, emit)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}
