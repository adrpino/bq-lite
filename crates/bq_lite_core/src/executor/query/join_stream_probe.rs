use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use crate::ast::{JoinConstraint, JoinKind};
use crate::error::BqResult;
use crate::executor::context::{EvalRow, ExecContext, RowRef, RowSchema};
use crate::types::BqValue;

use super::join_stream::{is_null_or_nan, JoinStreamStep, OwnedKeyAcc, StreamHashIndex};
use super::joins_hash::{fast_values_equal, value_to_join_key, verify_on_predicate, JoinKey};

pub(super) struct JoinRowScratch {
    pub(super) values: Vec<BqValue>,
    pub(super) pseudo: Vec<BqValue>,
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
    if !is_null_or_nan(lval.as_ref()) {
        if let Some(key) = value_to_join_key(lval.as_ref()) {
            if let Some(cands) = map.get(&key) {
                for &r_idx in cands {
                    let Some(rrow) = step.right_rows.get(r_idx) else {
                        continue;
                    };
                    let rval = right_acc.eval_ref(rrow, ctx)?;
                    if fast_values_equal(lval.as_ref(), rval.as_ref())? {
                        matched_any = true;
                        if !emit_combined_ref(step, left_schema, raw_row, rrow, scratch, f)? {
                            return Ok(false);
                        }
                    }
                }
            }
        } else {
            let lrow = EvalRow::from_schema(Arc::clone(left_schema), raw_row.to_vec());
            let mut keep = true;
            keep &= probe_linear_fallback(step, &[], &lrow, &mut matched_any, ctx, &mut |row| {
                f(RowRef::Borrowed {
                    schema: &row.schema,
                    values: row.values.as_slice(),
                    pseudo_values: row.pseudo_values.as_slice(),
                })
            })?;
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
