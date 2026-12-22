use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use crate::ast::{Expr, Join, JoinConstraint, JoinKind, TableFactor, TableWithJoins};
use crate::error::BqResult;
use crate::executor::context::{ColSlot, EvalRow, ExecContext, RowRef, RowSchema};
use crate::executor::evaluator::{eval_expr, eval_expr_ref};
use crate::types::BqValue;

use super::chunk_source::{resolve_chunk_source, ChunkSource};
use super::cross_stream::is_correlated_array_for_schema;
use super::from::eval_table_factor;
use super::join_stream_probe::{
    probe_chain, probe_single_equi_ref, JoinRowScratch, StreamSeenState,
};
use super::joins_hash::{
    extract_equi_plan, value_to_join_key_for_op, EquiBranch, EquiJoinPlan, EquiOp, EquiPair,
    JoinKey, KeySlot,
};
use super::joins_using::JoinOutputPlan;
use super::joins_using_types::validate_using_column_types;
use super::schema::{infer_table_factor_schema, null_out_eval_row};
use super::unnest_independence::unnest_is_independent_of_left;

pub(super) enum OwnedKeyAcc {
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

    #[inline]
    pub(super) fn eval_row_ref<'r>(
        &self,
        row: RowRef<'r>,
        ctx: &ExecContext<'_>,
    ) -> BqResult<Cow<'r, BqValue>> {
        match self {
            Self::ColSlot { schema, slot, expr } => {
                if let RowRef::Borrowed {
                    schema: rs, values, ..
                } = row
                {
                    if Arc::ptr_eq(rs, schema) {
                        if let Some(val) = values.get(*slot) {
                            return Ok(Cow::Borrowed(val));
                        }
                    }
                }
                Ok(Cow::Owned(eval_expr_ref(expr, row, ctx)?))
            }
            Self::Expr(expr) => Ok(Cow::Owned(eval_expr_ref(expr, row, ctx)?)),
        }
    }
}

pub(super) enum StreamBranchIndex {
    Single {
        left_acc: OwnedKeyAcc,
        right_acc: OwnedKeyAcc,
        op: EquiOp,
        pure_equi: bool,
        map: HashMap<JoinKey, Vec<usize>>,
    },
    Multi {
        left_accs: Vec<OwnedKeyAcc>,
        right_accs: Vec<OwnedKeyAcc>,
        ops: Vec<EquiOp>,
        pure_equi: bool,
        map: HashMap<Vec<JoinKey>, Vec<usize>>,
    },
}

pub(super) enum StreamHashIndex {
    Single {
        left_acc: OwnedKeyAcc,
        right_acc: OwnedKeyAcc,
        op: EquiOp,
        map: HashMap<JoinKey, Vec<usize>>,
    },
    Multi {
        left_accs: Vec<OwnedKeyAcc>,
        right_accs: Vec<OwnedKeyAcc>,
        ops: Vec<EquiOp>,
        map: HashMap<Vec<JoinKey>, Vec<usize>>,
    },
    Disjunctive {
        branches: Vec<StreamBranchIndex>,
    },
}

pub(super) struct JoinStreamStep<'a> {
    pub(super) join: &'a Join,
    pub(super) right_rows: Vec<EvalRow>,
    pub(super) right_null: EvalRow,
    pub(super) plan: JoinOutputPlan,
    pub(super) pure_equi: bool,
    pub(super) index: StreamHashIndex,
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
        let mut seen_states: Vec<StreamSeenState> = self
            .steps
            .iter()
            .map(|step| match step.index {
                StreamHashIndex::Disjunctive { .. } => StreamSeenState::new(step.right_rows.len()),
                StreamHashIndex::Single { .. } | StreamHashIndex::Multi { .. } => {
                    StreamSeenState::new(0)
                }
            })
            .collect();
        let mut keep_going = true;
        self.source.for_each_row(ctx.storage, |raw_row| {
            if !keep_going {
                return Ok(false);
            }
            let lrow = EvalRow::from_schema(Arc::clone(&self.left_schema), raw_row.clone());
            keep_going = probe_chain(&self.steps, &mut seen_states, &lrow, ctx, &mut f)?;
            Ok(keep_going)
        })
    }

    pub(super) fn for_each_row_ref(
        &self,
        ctx: &ExecContext<'_>,
        mut f: impl FnMut(RowRef<'_>) -> BqResult<bool>,
    ) -> BqResult<()> {
        if let [step] = self.steps.as_slice() {
            if step.pure_equi && matches!(step.index, StreamHashIndex::Single { .. }) {
                let mut scratch = JoinRowScratch {
                    values: Vec::with_capacity(self.out_schema.cols.len()),
                    pseudo: Vec::with_capacity(self.out_schema.pseudo_cols.len()),
                };
                let mut keep_going = true;
                return self.source.for_each_row(ctx.storage, |raw_row| {
                    if !keep_going {
                        return Ok(false);
                    }
                    keep_going = probe_single_equi_ref(
                        &self.left_schema,
                        raw_row.as_slice(),
                        step,
                        &mut scratch,
                        ctx,
                        &mut f,
                    )?;
                    Ok(keep_going)
                });
            }
        }
        self.for_each_row(ctx, |row| {
            f(RowRef::Borrowed {
                schema: &row.schema,
                values: row.values.as_slice(),
                pseudo_values: row.pseudo_values.as_slice(),
            })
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
    validate_using_column_types(&join.constraint, left_schema, &right_schema.schema)?;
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

    let (index, pure_equi) =
        match extract_equi_plan(&join.constraint, &left_schema_row, &right_schema) {
            EquiJoinPlan::None => return Ok(None),
            EquiJoinPlan::Conjunctive(branch) => {
                let Some(idx) = build_stream_index(
                    branch.pairs,
                    left_schema,
                    &right_schema.schema,
                    &right_rows,
                    ctx,
                )?
                else {
                    return Ok(None);
                };
                (idx, branch.pure_equi)
            }
            EquiJoinPlan::Disjunctive { branches, all_pure } => {
                let Some(idx) = build_disjunctive_stream_index(
                    branches,
                    left_schema,
                    &right_schema.schema,
                    &right_rows,
                    ctx,
                )?
                else {
                    return Ok(None);
                };
                (idx, all_pure)
            }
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
    pairs: Vec<EquiPair>,
    left_schema: &Arc<RowSchema>,
    right_schema: &Arc<RowSchema>,
    right_rows: &[EvalRow],
    ctx: &ExecContext<'_>,
) -> BqResult<Option<StreamHashIndex>> {
    if pairs.len() == 1 {
        let mut iter = pairs.into_iter();
        let Some(pair) = iter.next() else {
            return Ok(None);
        };
        let left_acc = OwnedKeyAcc::resolve(pair.left, left_schema);
        let right_acc = OwnedKeyAcc::resolve(pair.right, right_schema);
        let mut map: HashMap<JoinKey, Vec<usize>> = HashMap::with_capacity(right_rows.len());
        for (r_idx, rrow) in right_rows.iter().enumerate() {
            let val = right_acc.eval_ref(rrow, ctx)?;
            match value_to_join_key_for_op(val.as_ref(), pair.op) {
                KeySlot::Key(k) => map.entry(k).or_default().push(r_idx),
                KeySlot::Skip => {}
                KeySlot::Unhashable => return Ok(None),
            }
        }
        return Ok(Some(StreamHashIndex::Single {
            left_acc,
            right_acc,
            op: pair.op,
            map,
        }));
    }

    let mut left_accs = Vec::with_capacity(pairs.len());
    let mut right_accs = Vec::with_capacity(pairs.len());
    let mut ops = Vec::with_capacity(pairs.len());
    for pair in pairs {
        left_accs.push(OwnedKeyAcc::resolve(pair.left, left_schema));
        right_accs.push(OwnedKeyAcc::resolve(pair.right, right_schema));
        ops.push(pair.op);
    }
    let mut map: HashMap<Vec<JoinKey>, Vec<usize>> = HashMap::with_capacity(right_rows.len());
    for (r_idx, rrow) in right_rows.iter().enumerate() {
        let mut keys = Vec::with_capacity(right_accs.len());
        let mut skip = false;
        for (racc, &op) in right_accs.iter().zip(&ops) {
            let val = racc.eval_ref(rrow, ctx)?;
            match value_to_join_key_for_op(val.as_ref(), op) {
                KeySlot::Key(k) => keys.push(k),
                KeySlot::Skip => {
                    skip = true;
                    break;
                }
                KeySlot::Unhashable => return Ok(None),
            }
        }
        if !skip {
            map.entry(keys).or_default().push(r_idx);
        }
    }
    Ok(Some(StreamHashIndex::Multi {
        left_accs,
        right_accs,
        ops,
        map,
    }))
}

fn build_disjunctive_stream_index(
    branches: Vec<EquiBranch>,
    left_schema: &Arc<RowSchema>,
    right_schema: &Arc<RowSchema>,
    right_rows: &[EvalRow],
    ctx: &ExecContext<'_>,
) -> BqResult<Option<StreamHashIndex>> {
    let mut built = Vec::with_capacity(branches.len());
    for branch in branches {
        let Some(idx) =
            build_stream_index(branch.pairs, left_schema, right_schema, right_rows, ctx)?
        else {
            return Ok(None);
        };
        let b_idx = match idx {
            StreamHashIndex::Single {
                left_acc,
                right_acc,
                op,
                map,
            } => StreamBranchIndex::Single {
                left_acc,
                right_acc,
                op,
                pure_equi: branch.pure_equi,
                map,
            },
            StreamHashIndex::Multi {
                left_accs,
                right_accs,
                ops,
                map,
            } => StreamBranchIndex::Multi {
                left_accs,
                right_accs,
                ops,
                pure_equi: branch.pure_equi,
                map,
            },
            StreamHashIndex::Disjunctive { .. } => return Ok(None),
        };
        built.push(b_idx);
    }
    Ok(Some(StreamHashIndex::Disjunctive { branches: built }))
}
