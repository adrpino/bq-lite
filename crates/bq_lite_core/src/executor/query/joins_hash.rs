use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, NaiveDateTime, NaiveTime, Utc};

use crate::ast::{Expr, Join, JoinConstraint, JoinKind};
use crate::error::BqResult;
use crate::executor::context::{ColSlot, EvalRow, ExecContext, RowRef, RowSchema};
use crate::executor::evaluator::{eval_expr, eval_expr_ref, values_distinct_eq, values_equal};
use crate::types::BqValue;

pub(super) use super::joins_equi::on_has_equi_join;
pub(in crate::executor) use super::joins_equi::{
    extract_equi_plan, EquiBranch, EquiJoinPlan, EquiOp, EquiPair,
};
use super::joins_hash_or::run_disjunctive_hash_join;
use super::joins_using::JoinOutputPlan;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(in crate::executor) enum JoinKey {
    Null,
    NaN,
    Bool(bool),
    Num(u64),
    String(String),
    Bytes(Vec<u8>),
    Datetime(NaiveDateTime),
    Time(NaiveTime),
    Timestamp(DateTime<Utc>),
}

pub(in crate::executor) enum KeySlot {
    Key(JoinKey),
    Skip,
    Unhashable,
}

pub(super) enum KeyAccessor<'a> {
    ColSlot {
        schema: &'a Arc<RowSchema>,
        slot: usize,
        expr: &'a Expr,
    },
    Expr(&'a Expr),
}

impl<'a> KeyAccessor<'a> {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "Only plain column idents and table.col paths resolve to direct column slots"
    )]
    pub(super) fn resolve(expr: &'a Expr, schema: &'a Arc<RowSchema>) -> Self {
        match expr {
            Expr::Ident(id) => {
                if let Ok(Some(ColSlot::Col(slot))) = schema.lookup_ident_slot(&id.value) {
                    return Self::ColSlot { schema, slot, expr };
                }
            }
            Expr::CompoundIdent(parts) => {
                if let [first, second] = parts.as_slice() {
                    if let Some(ColSlot::Col(slot)) =
                        schema.lookup_qualified_slot(&first.value, &second.value)
                    {
                        return Self::ColSlot { schema, slot, expr };
                    }
                }
            }
            _ => {}
        }
        Self::Expr(expr)
    }

    #[inline]
    pub(super) fn eval_ref<'r>(
        &self,
        row: &'r EvalRow,
        ctx: &ExecContext<'_>,
    ) -> BqResult<Cow<'r, BqValue>> {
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

pub(super) enum SingleKeyEval<'r> {
    Key(JoinKey, Cow<'r, BqValue>),
    HasNull,
    Unhashable,
}

pub(super) enum MultiKeyEval<'r> {
    Keys(Vec<JoinKey>, Vec<Cow<'r, BqValue>>),
    HasNull,
    Unhashable,
}

pub(super) fn try_hash_join(
    left_rows: &[EvalRow],
    left_schema: &EvalRow,
    right_rows: &[EvalRow],
    right_schema: &EvalRow,
    join: &Join,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<Vec<EvalRow>>> {
    if left_rows.len().saturating_mul(right_rows.len()) <= 64 {
        return Ok(None);
    }
    if let JoinConstraint::Using(cols) = &join.constraint {
        for col in cols {
            if left_schema.resolve_ident(&col.value)?.is_none()
                || right_schema.resolve_ident(&col.value)?.is_none()
            {
                return Ok(None);
            }
        }
    }
    let equi_plan = extract_equi_plan(&join.constraint, left_schema, right_schema);
    let plan = JoinOutputPlan::new(&left_schema.schema, &right_schema.schema, &join.constraint);
    match equi_plan {
        EquiJoinPlan::None => Ok(None),
        EquiJoinPlan::Conjunctive(branch) => {
            let left_accs: Vec<KeyAccessor<'_>> = branch
                .pairs
                .iter()
                .map(|p| KeyAccessor::resolve(&p.left, &left_schema.schema))
                .collect();
            let right_accs: Vec<KeyAccessor<'_>> = branch
                .pairs
                .iter()
                .map(|p| KeyAccessor::resolve(&p.right, &right_schema.schema))
                .collect();
            let ops: Vec<EquiOp> = branch.pairs.iter().map(|p| p.op).collect();
            if let ([left_acc], [right_acc], [op]) =
                (left_accs.as_slice(), right_accs.as_slice(), ops.as_slice())
            {
                run_single_key_hash_join(
                    left_rows,
                    left_schema,
                    right_rows,
                    right_schema,
                    join,
                    branch.pure_equi,
                    *op,
                    (left_acc, right_acc),
                    &plan,
                    ctx,
                )
            } else {
                run_multi_key_hash_join(
                    left_rows,
                    left_schema,
                    right_rows,
                    right_schema,
                    join,
                    branch.pure_equi,
                    &ops,
                    (&left_accs, &right_accs),
                    &plan,
                    ctx,
                )
            }
        }
        EquiJoinPlan::Disjunctive { branches, .. } => run_disjunctive_hash_join(
            left_rows,
            left_schema,
            right_rows,
            right_schema,
            join,
            &branches,
            &plan,
            ctx,
        ),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Hash join probe needs left/right rows, schemas, join spec, op, accessors, output plan, and context"
)]
fn run_single_key_hash_join(
    left_rows: &[EvalRow],
    left_schema: &EvalRow,
    right_rows: &[EvalRow],
    right_schema: &EvalRow,
    join: &Join,
    pure_equi: bool,
    op: EquiOp,
    accs: (&KeyAccessor<'_>, &KeyAccessor<'_>),
    plan: &JoinOutputPlan,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<Vec<EvalRow>>> {
    let (left_acc, right_acc) = accs;
    let mut index: HashMap<JoinKey, Vec<usize>> = HashMap::with_capacity(right_rows.len());
    for (r_idx, rrow) in right_rows.iter().enumerate() {
        match eval_single_key(right_acc, op, rrow, ctx)? {
            SingleKeyEval::Key(k, _) => index.entry(k).or_default().push(r_idx),
            SingleKeyEval::HasNull => {}
            SingleKeyEval::Unhashable => return Ok(None),
        }
    }

    let left_null = super::schema::null_out_eval_row(left_schema);
    let right_null = super::schema::null_out_eval_row(right_schema);
    let mut right_matched = vec![false; right_rows.len()];
    let cap = if right_rows.is_empty() {
        0
    } else {
        left_rows.len().min(65_536)
    };
    let mut out = Vec::with_capacity(cap);

    for lrow in left_rows {
        let mut l_matched = false;
        match eval_single_key(left_acc, op, lrow, ctx)? {
            SingleKeyEval::Key(key, lval) => {
                if let Some(cands) = index.get(&key) {
                    for &r_idx in cands {
                        let Some(rrow) = right_rows.get(r_idx) else {
                            continue;
                        };
                        let matched = if pure_equi {
                            let rval = right_acc.eval_ref(rrow, ctx)?;
                            fast_values_match(lval.as_ref(), rval.as_ref(), op)?
                        } else {
                            verify_on_predicate(&join.constraint, lrow, rrow, ctx)?
                        };
                        if matched {
                            l_matched = true;
                            if let Some(slot) = right_matched.get_mut(r_idx) {
                                *slot = true;
                            }
                            out.push(plan.combine(lrow, rrow, &join.constraint));
                        }
                    }
                }
            }
            SingleKeyEval::HasNull => {}
            SingleKeyEval::Unhashable => return Ok(None),
        }
        if !l_matched && matches!(join.kind, JoinKind::Left | JoinKind::Full) {
            out.push(plan.combine(lrow, &right_null, &join.constraint));
        }
    }

    append_unmatched_right(right_rows, &right_matched, &left_null, join, plan, &mut out);
    Ok(Some(out))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Multi-key hash join probe needs left/right rows, schemas, join spec, ops, accessors, output plan, and context"
)]
fn run_multi_key_hash_join(
    left_rows: &[EvalRow],
    left_schema: &EvalRow,
    right_rows: &[EvalRow],
    right_schema: &EvalRow,
    join: &Join,
    pure_equi: bool,
    ops: &[EquiOp],
    accs: (&[KeyAccessor<'_>], &[KeyAccessor<'_>]),
    plan: &JoinOutputPlan,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<Vec<EvalRow>>> {
    let (left_accs, right_accs) = accs;
    let mut index: HashMap<Vec<JoinKey>, Vec<usize>> = HashMap::with_capacity(right_rows.len());
    for (r_idx, rrow) in right_rows.iter().enumerate() {
        match eval_multi_key(right_accs, ops, rrow, ctx)? {
            MultiKeyEval::Keys(keys, _) => index.entry(keys).or_default().push(r_idx),
            MultiKeyEval::HasNull => {}
            MultiKeyEval::Unhashable => return Ok(None),
        }
    }

    let left_null = super::schema::null_out_eval_row(left_schema);
    let right_null = super::schema::null_out_eval_row(right_schema);
    let mut right_matched = vec![false; right_rows.len()];
    let mut out = Vec::with_capacity(if right_rows.is_empty() {
        0
    } else {
        left_rows.len().min(65_536)
    });

    for lrow in left_rows {
        let mut l_matched = false;
        match eval_multi_key(left_accs, ops, lrow, ctx)? {
            MultiKeyEval::Keys(keys, lvals) => {
                if let Some(cands) = index.get(&keys) {
                    for &r_idx in cands {
                        let Some(rrow) = right_rows.get(r_idx) else {
                            continue;
                        };
                        let matched = if pure_equi {
                            verify_multi_equi(&lvals, right_accs, ops, rrow, ctx)?
                        } else {
                            verify_on_predicate(&join.constraint, lrow, rrow, ctx)?
                        };
                        if matched {
                            l_matched = true;
                            if let Some(slot) = right_matched.get_mut(r_idx) {
                                *slot = true;
                            }
                            out.push(plan.combine(lrow, rrow, &join.constraint));
                        }
                    }
                }
            }
            MultiKeyEval::HasNull => {}
            MultiKeyEval::Unhashable => return Ok(None),
        }
        if !l_matched && matches!(join.kind, JoinKind::Left | JoinKind::Full) {
            out.push(plan.combine(lrow, &right_null, &join.constraint));
        }
    }

    append_unmatched_right(right_rows, &right_matched, &left_null, join, plan, &mut out);
    Ok(Some(out))
}

pub(super) fn append_unmatched_right(
    right_rows: &[EvalRow],
    right_matched: &[bool],
    left_null: &EvalRow,
    join: &Join,
    plan: &JoinOutputPlan,
    out: &mut Vec<EvalRow>,
) {
    if matches!(join.kind, JoinKind::Right | JoinKind::Full) {
        for (r_idx, rrow) in right_rows.iter().enumerate() {
            if !right_matched.get(r_idx).copied().unwrap_or(false) {
                out.push(plan.combine(left_null, rrow, &join.constraint));
            }
        }
    }
}

pub(super) fn verify_multi_equi(
    lvals: &[Cow<'_, BqValue>],
    right_accs: &[KeyAccessor<'_>],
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

pub(super) fn verify_on_predicate(
    constraint: &JoinConstraint,
    lrow: &EvalRow,
    rrow: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<bool> {
    let JoinConstraint::On(expr) = constraint else {
        return Ok(true);
    };
    let pred = eval_expr_ref(
        expr,
        RowRef::Joined {
            left: lrow,
            right: rrow,
        },
        ctx,
    )?;
    super::exec_util::expect_bool_predicate(&pred, "JOIN ON")
}

#[inline]
pub(in crate::executor) fn fast_values_equal(a: &BqValue, b: &BqValue) -> BqResult<bool> {
    match (a, b) {
        (BqValue::Int64(x), BqValue::Int64(y)) => Ok(x == y),
        (BqValue::String(x), BqValue::String(y)) => Ok(x == y),
        (BqValue::Bool(x), BqValue::Bool(y)) => Ok(x == y),
        (BqValue::Date(x), BqValue::Date(y)) => Ok(x == y),
        (BqValue::Timestamp(x), BqValue::Timestamp(y)) => Ok(x == y),
        _ => values_equal(a, b),
    }
}

#[inline]
pub(in crate::executor) fn fast_values_match(
    a: &BqValue,
    b: &BqValue,
    op: EquiOp,
) -> BqResult<bool> {
    match op {
        EquiOp::Eq => fast_values_equal(a, b),
        EquiOp::NullSafeEq => {
            if a.is_null() && b.is_null() {
                Ok(true)
            } else if a.is_null() || b.is_null() {
                Ok(false)
            } else {
                fast_values_equal(a, b)
            }
        }
        EquiOp::NotDistinct => match (a, b) {
            (BqValue::Null, BqValue::Null) => Ok(true),
            (BqValue::Null, _) | (_, BqValue::Null) => Ok(false),
            (BqValue::Int64(x), BqValue::Int64(y)) => Ok(x == y),
            (BqValue::String(x), BqValue::String(y)) => Ok(x == y),
            (BqValue::Bool(x), BqValue::Bool(y)) => Ok(x == y),
            (BqValue::Date(x), BqValue::Date(y)) => Ok(x == y),
            (BqValue::Timestamp(x), BqValue::Timestamp(y)) => Ok(x == y),
            (BqValue::Float64(x), BqValue::Float64(y)) if x.is_nan() && y.is_nan() => Ok(true),
            _ => values_distinct_eq(a, b),
        },
    }
}

#[inline]
pub(in crate::executor) fn value_to_join_key_for_op(val: &BqValue, op: EquiOp) -> KeySlot {
    if val.is_null() {
        return match op {
            EquiOp::Eq => KeySlot::Skip,
            EquiOp::NullSafeEq | EquiOp::NotDistinct => KeySlot::Key(JoinKey::Null),
        };
    }
    if let BqValue::Float64(f) = val {
        if f.is_nan() {
            return match op {
                EquiOp::NotDistinct => KeySlot::Key(JoinKey::NaN),
                EquiOp::Eq | EquiOp::NullSafeEq => KeySlot::Skip,
            };
        }
    }
    value_to_join_key(val).map_or(KeySlot::Unhashable, KeySlot::Key)
}

#[inline]
pub(super) fn eval_single_key<'r>(
    acc: &KeyAccessor<'_>,
    op: EquiOp,
    row: &'r EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<SingleKeyEval<'r>> {
    let val = acc.eval_ref(row, ctx)?;
    Ok(match value_to_join_key_for_op(val.as_ref(), op) {
        KeySlot::Key(k) => SingleKeyEval::Key(k, val),
        KeySlot::Skip => SingleKeyEval::HasNull,
        KeySlot::Unhashable => SingleKeyEval::Unhashable,
    })
}

pub(super) fn eval_multi_key<'r>(
    accs: &[KeyAccessor<'_>],
    ops: &[EquiOp],
    row: &'r EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<MultiKeyEval<'r>> {
    let mut keys = Vec::with_capacity(accs.len());
    let mut vals = Vec::with_capacity(accs.len());
    for (acc, &op) in accs.iter().zip(ops) {
        let val = acc.eval_ref(row, ctx)?;
        match value_to_join_key_for_op(val.as_ref(), op) {
            KeySlot::Key(k) => {
                keys.push(k);
                vals.push(val);
            }
            KeySlot::Skip => return Ok(MultiKeyEval::HasNull),
            KeySlot::Unhashable => return Ok(MultiKeyEval::Unhashable),
        }
    }
    Ok(MultiKeyEval::Keys(keys, vals))
}

#[expect(
    clippy::cast_precision_loss,
    clippy::wildcard_enum_match_arm,
    reason = "Int64/Numeric hash buckets normalize to canonical IEEE-754 bits and verify exact equality on probe"
)]
pub(in crate::executor) fn value_to_join_key(val: &BqValue) -> Option<JoinKey> {
    match val {
        BqValue::Bool(b) => Some(JoinKey::Bool(*b)),
        BqValue::Int64(n) => Some(JoinKey::Num(canonical_f64_bits(*n as f64))),
        BqValue::Float64(f) => Some(JoinKey::Num(canonical_f64_bits(*f))),
        BqValue::Numeric(n) => Some(JoinKey::Num(canonical_f64_bits(n.to_f64()))),
        BqValue::BigNumeric(n) => Some(JoinKey::Num(canonical_f64_bits(n.to_f64()))),
        BqValue::String(s) => Some(JoinKey::String(s.clone())),
        BqValue::Bytes(b) => Some(JoinKey::Bytes(b.clone())),
        BqValue::Date(d) => d.and_hms_opt(0, 0, 0).map(JoinKey::Datetime),
        BqValue::Datetime(dt) => Some(JoinKey::Datetime(*dt)),
        BqValue::Time(t) => Some(JoinKey::Time(*t)),
        BqValue::Timestamp(ts) => Some(JoinKey::Timestamp(*ts)),
        _ => None,
    }
}

fn canonical_f64_bits(f: f64) -> u64 {
    let bits = f.to_bits();
    if bits == (-0.0_f64).to_bits() {
        0.0_f64.to_bits()
    } else {
        bits
    }
}
