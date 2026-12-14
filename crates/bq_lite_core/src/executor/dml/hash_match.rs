use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use crate::ast::{Expr, JoinConstraint};
use crate::error::{BqError, BqResult};
use crate::executor::context::{ColSlot, EvalRow, ExecContext, RowRef, RowSchema};
use crate::executor::evaluator::{eval_expr, eval_expr_ref};
use crate::executor::query::{
    extract_equi_plan, fast_values_match, value_to_join_key_for_op, EquiJoinPlan, EquiOp, JoinKey,
    KeySlot,
};
use crate::types::BqValue;

enum OwnedKeyAccessor {
    ColSlot {
        schema: Arc<RowSchema>,
        slot: usize,
        expr: Expr,
    },
    Expr(Expr),
}

impl OwnedKeyAccessor {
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

enum SingleKeyEval<'r> {
    Key(JoinKey, Cow<'r, BqValue>),
    HasNull,
    Unhashable,
}

enum MultiKeyEval<'r> {
    Keys(Vec<JoinKey>, Vec<Cow<'r, BqValue>>),
    HasNull,
    Unhashable,
}

struct SingleHashPlan {
    target_acc: OwnedKeyAccessor,
    source_acc: OwnedKeyAccessor,
    op: EquiOp,
    buckets: HashMap<JoinKey, Vec<usize>>,
    pure_equi: bool,
}

struct MultiHashPlan {
    target_accs: Vec<OwnedKeyAccessor>,
    source_accs: Vec<OwnedKeyAccessor>,
    ops: Vec<EquiOp>,
    buckets: HashMap<Vec<JoinKey>, Vec<usize>>,
    pure_equi: bool,
}

enum MatchPlan {
    NestedLoop,
    SingleHash(SingleHashPlan),
    MultiHash(MultiHashPlan),
}

#[derive(Clone, Copy)]
pub(super) enum MultiMatchKind {
    Update,
    Merge,
}

impl MultiMatchKind {
    fn into_err<T>(self) -> BqResult<T> {
        match self {
            Self::Update => Err(BqError::semantic(
                "UPDATE with join requires that each row of the table being updated correspond with at most one joined row that matches the WHERE clause",
            )),
            Self::Merge => Err(BqError::invalid_argument(
                "UPDATE/MERGE must match at most one source row for each target row",
            )),
        }
    }
}

/// Hash-indexed join matcher for DML statements (`UPDATE ... FROM`,
/// `DELETE ... USING`, `MERGE ... USING`), with automatic fallback to
/// nested-loop evaluation when no hashable equi-join key is present.
pub(super) struct DmlJoinMatcher<'a> {
    source_rows: &'a [EvalRow],
    where_clause: Option<&'a Expr>,
    target_schema: Arc<RowSchema>,
    source_schema: Arc<RowSchema>,
    combined_schema: Arc<RowSchema>,
    plan: MatchPlan,
}

impl<'a> DmlJoinMatcher<'a> {
    pub(super) fn build(
        target_schema_row: &EvalRow,
        source_rows: &'a [EvalRow],
        where_clause: Option<&'a Expr>,
        ctx: &ExecContext<'_>,
    ) -> BqResult<Self> {
        let target_schema = Arc::clone(&target_schema_row.schema);
        let source_schema = source_rows
            .first()
            .map_or_else(|| Arc::new(RowSchema::default()), |r| Arc::clone(&r.schema));
        let combined_schema = RowSchema::concat(&target_schema, &source_schema);

        let plan = match (source_rows.first(), where_clause) {
            (Some(source_sample), Some(pred)) => {
                build_hash_plan(target_schema_row, source_sample, source_rows, pred, ctx)?
            }
            _ => MatchPlan::NestedLoop,
        };

        Ok(Self {
            source_rows,
            where_clause,
            target_schema,
            source_schema,
            combined_schema,
            plan,
        })
    }

    pub(super) fn combine(&self, target: &EvalRow, srow: &EvalRow) -> EvalRow {
        let schema = if Arc::ptr_eq(&target.schema, &self.target_schema)
            && Arc::ptr_eq(&srow.schema, &self.source_schema)
        {
            Arc::clone(&self.combined_schema)
        } else {
            RowSchema::concat(&target.schema, &srow.schema)
        };
        EvalRow::combine_with_schema(target, srow, schema)
    }

    pub(super) fn find_single_match(
        &self,
        target: &EvalRow,
        ctx: &ExecContext<'_>,
        kind: MultiMatchKind,
    ) -> BqResult<Option<(usize, EvalRow)>> {
        let matched_idx = match &self.plan {
            MatchPlan::NestedLoop => self.find_single_nested(target, ctx, kind)?,
            MatchPlan::SingleHash(plan) => self.find_single_hash(target, plan, ctx, kind)?,
            MatchPlan::MultiHash(plan) => self.find_multi_hash(target, plan, ctx, kind)?,
        };
        Ok(matched_idx.and_then(|s_idx| {
            self.source_rows
                .get(s_idx)
                .map(|srow| (s_idx, self.combine(target, srow)))
        }))
    }

    pub(super) fn has_any_match(&self, target: &EvalRow, ctx: &ExecContext<'_>) -> BqResult<bool> {
        match &self.plan {
            MatchPlan::NestedLoop => self.has_any_nested(target, ctx),
            MatchPlan::SingleHash(plan) => self.has_any_single_hash(target, plan, ctx),
            MatchPlan::MultiHash(plan) => self.has_any_multi_hash(target, plan, ctx),
        }
    }

    fn eval_where(
        &self,
        target: &EvalRow,
        srow: &EvalRow,
        ctx: &ExecContext<'_>,
    ) -> BqResult<bool> {
        match self.where_clause {
            Some(pred) => Ok(matches!(
                eval_expr_ref(
                    pred,
                    RowRef::Joined {
                        left: target,
                        right: srow,
                    },
                    ctx,
                )?,
                BqValue::Bool(true)
            )),
            None => Ok(true),
        }
    }

    fn find_single_nested(
        &self,
        target: &EvalRow,
        ctx: &ExecContext<'_>,
        kind: MultiMatchKind,
    ) -> BqResult<Option<usize>> {
        let mut found: Option<usize> = None;
        for (s_idx, srow) in self.source_rows.iter().enumerate() {
            if self.eval_where(target, srow, ctx)? {
                if found.is_some() {
                    return kind.into_err();
                }
                found = Some(s_idx);
            }
        }
        Ok(found)
    }

    fn has_any_nested(&self, target: &EvalRow, ctx: &ExecContext<'_>) -> BqResult<bool> {
        for srow in self.source_rows {
            if self.eval_where(target, srow, ctx)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn find_single_hash(
        &self,
        target: &EvalRow,
        plan: &SingleHashPlan,
        ctx: &ExecContext<'_>,
        kind: MultiMatchKind,
    ) -> BqResult<Option<usize>> {
        let (t_key, t_val) = match eval_single_key(&plan.target_acc, plan.op, target, ctx)? {
            SingleKeyEval::Key(k, v) => (k, v),
            SingleKeyEval::HasNull => return Ok(None),
            SingleKeyEval::Unhashable => return self.find_single_nested(target, ctx, kind),
        };
        let Some(candidates) = plan.buckets.get(&t_key) else {
            return Ok(None);
        };
        let mut found: Option<usize> = None;
        for &s_idx in candidates {
            let Some(srow) = self.source_rows.get(s_idx) else {
                continue;
            };
            let s_val = plan.source_acc.eval_ref(srow, ctx)?;
            if !fast_values_match(&t_val, &s_val, plan.op)? {
                continue;
            }
            if !plan.pure_equi && !self.eval_where(target, srow, ctx)? {
                continue;
            }
            if found.is_some() {
                return kind.into_err();
            }
            found = Some(s_idx);
        }
        Ok(found)
    }

    fn has_any_single_hash(
        &self,
        target: &EvalRow,
        plan: &SingleHashPlan,
        ctx: &ExecContext<'_>,
    ) -> BqResult<bool> {
        let (t_key, t_val) = match eval_single_key(&plan.target_acc, plan.op, target, ctx)? {
            SingleKeyEval::Key(k, v) => (k, v),
            SingleKeyEval::HasNull => return Ok(false),
            SingleKeyEval::Unhashable => return self.has_any_nested(target, ctx),
        };
        let Some(candidates) = plan.buckets.get(&t_key) else {
            return Ok(false);
        };
        for &s_idx in candidates {
            let Some(srow) = self.source_rows.get(s_idx) else {
                continue;
            };
            let s_val = plan.source_acc.eval_ref(srow, ctx)?;
            if !fast_values_match(&t_val, &s_val, plan.op)? {
                continue;
            }
            if plan.pure_equi || self.eval_where(target, srow, ctx)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn find_multi_hash(
        &self,
        target: &EvalRow,
        plan: &MultiHashPlan,
        ctx: &ExecContext<'_>,
        kind: MultiMatchKind,
    ) -> BqResult<Option<usize>> {
        let (t_keys, t_vals) = match eval_multi_keys(&plan.target_accs, &plan.ops, target, ctx)? {
            MultiKeyEval::Keys(ks, vs) => (ks, vs),
            MultiKeyEval::HasNull => return Ok(None),
            MultiKeyEval::Unhashable => return self.find_single_nested(target, ctx, kind),
        };
        let Some(candidates) = plan.buckets.get(&t_keys) else {
            return Ok(None);
        };
        let mut found: Option<usize> = None;
        for &s_idx in candidates {
            let Some(srow) = self.source_rows.get(s_idx) else {
                continue;
            };
            if !multi_keys_equal(&t_vals, &plan.source_accs, &plan.ops, srow, ctx)? {
                continue;
            }
            if !plan.pure_equi && !self.eval_where(target, srow, ctx)? {
                continue;
            }
            if found.is_some() {
                return kind.into_err();
            }
            found = Some(s_idx);
        }
        Ok(found)
    }

    fn has_any_multi_hash(
        &self,
        target: &EvalRow,
        plan: &MultiHashPlan,
        ctx: &ExecContext<'_>,
    ) -> BqResult<bool> {
        let (t_keys, t_vals) = match eval_multi_keys(&plan.target_accs, &plan.ops, target, ctx)? {
            MultiKeyEval::Keys(ks, vs) => (ks, vs),
            MultiKeyEval::HasNull => return Ok(false),
            MultiKeyEval::Unhashable => return self.has_any_nested(target, ctx),
        };
        let Some(candidates) = plan.buckets.get(&t_keys) else {
            return Ok(false);
        };
        for &s_idx in candidates {
            let Some(srow) = self.source_rows.get(s_idx) else {
                continue;
            };
            if !multi_keys_equal(&t_vals, &plan.source_accs, &plan.ops, srow, ctx)? {
                continue;
            }
            if plan.pure_equi || self.eval_where(target, srow, ctx)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn build_hash_plan(
    target_schema_row: &EvalRow,
    source_sample: &EvalRow,
    source_rows: &[EvalRow],
    pred: &Expr,
    ctx: &ExecContext<'_>,
) -> BqResult<MatchPlan> {
    let constraint = JoinConstraint::On(Box::new(pred.clone()));
    let EquiJoinPlan::Conjunctive(branch) =
        extract_equi_plan(&constraint, target_schema_row, source_sample)
    else {
        return Ok(MatchPlan::NestedLoop);
    };
    let pairs = branch.pairs;
    let pure_equi = branch.pure_equi;

    if pairs.len() == 1 {
        let mut iter = pairs.into_iter();
        let Some(pair) = iter.next() else {
            return Ok(MatchPlan::NestedLoop);
        };
        let target_acc = OwnedKeyAccessor::resolve(pair.left, &target_schema_row.schema);
        let source_acc = OwnedKeyAccessor::resolve(pair.right, &source_sample.schema);
        let mut buckets: HashMap<JoinKey, Vec<usize>> = HashMap::with_capacity(source_rows.len());
        for (s_idx, srow) in source_rows.iter().enumerate() {
            match eval_single_key(&source_acc, pair.op, srow, ctx)? {
                SingleKeyEval::Key(k, _) => buckets.entry(k).or_default().push(s_idx),
                SingleKeyEval::HasNull => {}
                SingleKeyEval::Unhashable => return Ok(MatchPlan::NestedLoop),
            }
        }
        return Ok(MatchPlan::SingleHash(SingleHashPlan {
            target_acc,
            source_acc,
            op: pair.op,
            buckets,
            pure_equi,
        }));
    }

    let mut target_accs = Vec::with_capacity(pairs.len());
    let mut source_accs = Vec::with_capacity(pairs.len());
    let mut ops = Vec::with_capacity(pairs.len());
    for pair in pairs {
        target_accs.push(OwnedKeyAccessor::resolve(
            pair.left,
            &target_schema_row.schema,
        ));
        source_accs.push(OwnedKeyAccessor::resolve(pair.right, &source_sample.schema));
        ops.push(pair.op);
    }
    let mut buckets: HashMap<Vec<JoinKey>, Vec<usize>> = HashMap::with_capacity(source_rows.len());
    for (s_idx, srow) in source_rows.iter().enumerate() {
        match eval_multi_keys(&source_accs, &ops, srow, ctx)? {
            MultiKeyEval::Keys(ks, _) => buckets.entry(ks).or_default().push(s_idx),
            MultiKeyEval::HasNull => {}
            MultiKeyEval::Unhashable => return Ok(MatchPlan::NestedLoop),
        }
    }
    Ok(MatchPlan::MultiHash(MultiHashPlan {
        target_accs,
        source_accs,
        ops,
        buckets,
        pure_equi,
    }))
}

fn eval_single_key<'r>(
    acc: &OwnedKeyAccessor,
    op: EquiOp,
    row: &'r EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<SingleKeyEval<'r>> {
    let val = acc.eval_ref(row, ctx)?;
    Ok(match value_to_join_key_for_op(&val, op) {
        KeySlot::Key(k) => SingleKeyEval::Key(k, val),
        KeySlot::Skip => SingleKeyEval::HasNull,
        KeySlot::Unhashable => SingleKeyEval::Unhashable,
    })
}

fn eval_multi_keys<'r>(
    accs: &[OwnedKeyAccessor],
    ops: &[EquiOp],
    row: &'r EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<MultiKeyEval<'r>> {
    let mut keys = Vec::with_capacity(accs.len());
    let mut vals = Vec::with_capacity(accs.len());
    for (acc, &op) in accs.iter().zip(ops) {
        let val = acc.eval_ref(row, ctx)?;
        match value_to_join_key_for_op(&val, op) {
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

fn multi_keys_equal(
    t_vals: &[Cow<'_, BqValue>],
    source_accs: &[OwnedKeyAccessor],
    ops: &[EquiOp],
    srow: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<bool> {
    for ((t_val, s_acc), &op) in t_vals.iter().zip(source_accs).zip(ops) {
        let s_val = s_acc.eval_ref(srow, ctx)?;
        if !fast_values_match(t_val, &s_val, op)? {
            return Ok(false);
        }
    }
    Ok(true)
}
