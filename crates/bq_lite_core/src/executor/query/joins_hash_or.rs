use std::collections::HashMap;

use crate::ast::{Join, JoinKind};
use crate::error::BqResult;
use crate::executor::context::{EvalRow, ExecContext};

use super::joins_equi::{EquiBranch, EquiOp};
use super::joins_hash::{
    append_unmatched_right, eval_multi_key, eval_single_key, fast_values_match, verify_multi_equi,
    verify_on_predicate, JoinKey, KeyAccessor, MultiKeyEval, SingleKeyEval,
};
use super::joins_using::JoinOutputPlan;

enum BranchHashIndex<'a> {
    Single {
        left_acc: KeyAccessor<'a>,
        right_acc: KeyAccessor<'a>,
        op: EquiOp,
        pure_equi: bool,
        map: HashMap<JoinKey, Vec<usize>>,
    },
    Multi {
        left_accs: Vec<KeyAccessor<'a>>,
        right_accs: Vec<KeyAccessor<'a>>,
        ops: Vec<EquiOp>,
        pure_equi: bool,
        map: HashMap<Vec<JoinKey>, Vec<usize>>,
    },
}

struct SeenTracker {
    marks: Vec<u32>,
    gen: u32,
}

impl SeenTracker {
    fn new(len: usize) -> Self {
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

#[expect(
    clippy::too_many_arguments,
    reason = "Disjunctive hash join needs left/right rows, schemas, join spec, branches, output plan, and context"
)]
pub(super) fn run_disjunctive_hash_join(
    left_rows: &[EvalRow],
    left_schema: &EvalRow,
    right_rows: &[EvalRow],
    right_schema: &EvalRow,
    join: &Join,
    branches: &[EquiBranch],
    plan: &JoinOutputPlan,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<Vec<EvalRow>>> {
    let mut indexes = Vec::with_capacity(branches.len());
    for branch in branches {
        let Some(idx) = build_branch_index(branch, left_schema, right_schema, right_rows, ctx)?
        else {
            return Ok(None);
        };
        indexes.push(idx);
    }

    let left_null = super::schema::null_out_eval_row(left_schema);
    let right_null = super::schema::null_out_eval_row(right_schema);
    let mut right_matched = vec![false; right_rows.len()];
    let mut seen = SeenTracker::new(right_rows.len());
    let cap = if right_rows.is_empty() {
        0
    } else {
        left_rows.len().min(65_536)
    };
    let mut out = Vec::with_capacity(cap);

    for lrow in left_rows {
        ctx.check_cancelled()?;
        seen.next_row();
        let mut l_matched = false;
        for index in &indexes {
            let ok = probe_branch_index(
                index,
                lrow,
                right_rows,
                join,
                plan,
                &mut seen,
                &mut right_matched,
                &mut l_matched,
                &mut out,
                ctx,
            )?;
            if !ok {
                return Ok(None);
            }
        }
        if !l_matched && matches!(join.kind, JoinKind::Left | JoinKind::Full) {
            out.push(plan.combine(lrow, &right_null, &join.constraint));
        }
    }

    append_unmatched_right(right_rows, &right_matched, &left_null, join, plan, &mut out);
    Ok(Some(out))
}

fn build_branch_index<'a>(
    branch: &'a EquiBranch,
    left_schema: &'a EvalRow,
    right_schema: &'a EvalRow,
    right_rows: &[EvalRow],
    ctx: &ExecContext<'_>,
) -> BqResult<Option<BranchHashIndex<'a>>> {
    if let [pair] = branch.pairs.as_slice() {
        let left_acc = KeyAccessor::resolve(&pair.left, &left_schema.schema);
        let right_acc = KeyAccessor::resolve(&pair.right, &right_schema.schema);
        let mut map: HashMap<JoinKey, Vec<usize>> = HashMap::with_capacity(right_rows.len());
        for (r_idx, rrow) in right_rows.iter().enumerate() {
            match eval_single_key(&right_acc, pair.op, rrow, ctx)? {
                SingleKeyEval::Key(k, _) => map.entry(k).or_default().push(r_idx),
                SingleKeyEval::HasNull => {}
                SingleKeyEval::Unhashable => return Ok(None),
            }
        }
        return Ok(Some(BranchHashIndex::Single {
            left_acc,
            right_acc,
            op: pair.op,
            pure_equi: branch.pure_equi,
            map,
        }));
    }

    let left_accs: Vec<KeyAccessor<'a>> = branch
        .pairs
        .iter()
        .map(|p| KeyAccessor::resolve(&p.left, &left_schema.schema))
        .collect();
    let right_accs: Vec<KeyAccessor<'a>> = branch
        .pairs
        .iter()
        .map(|p| KeyAccessor::resolve(&p.right, &right_schema.schema))
        .collect();
    let ops: Vec<EquiOp> = branch.pairs.iter().map(|p| p.op).collect();
    let mut map: HashMap<Vec<JoinKey>, Vec<usize>> = HashMap::with_capacity(right_rows.len());
    for (r_idx, rrow) in right_rows.iter().enumerate() {
        match eval_multi_key(&right_accs, &ops, rrow, ctx)? {
            MultiKeyEval::Keys(keys, _) => map.entry(keys).or_default().push(r_idx),
            MultiKeyEval::HasNull => {}
            MultiKeyEval::Unhashable => return Ok(None),
        }
    }
    Ok(Some(BranchHashIndex::Multi {
        left_accs,
        right_accs,
        ops,
        pure_equi: branch.pure_equi,
        map,
    }))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Branch probe takes index, left/right rows, join spec, plan, dedup tracker, match flags, output buffer, and context"
)]
fn probe_branch_index(
    index: &BranchHashIndex<'_>,
    lrow: &EvalRow,
    right_rows: &[EvalRow],
    join: &Join,
    plan: &JoinOutputPlan,
    seen: &mut SeenTracker,
    right_matched: &mut [bool],
    l_matched: &mut bool,
    out: &mut Vec<EvalRow>,
    ctx: &ExecContext<'_>,
) -> BqResult<bool> {
    match index {
        BranchHashIndex::Single {
            left_acc,
            right_acc,
            op,
            pure_equi,
            map,
        } => {
            let (key, lval) = match eval_single_key(left_acc, *op, lrow, ctx)? {
                SingleKeyEval::Key(k, v) => (k, v),
                SingleKeyEval::HasNull => return Ok(true),
                SingleKeyEval::Unhashable => return Ok(false),
            };
            let Some(cands) = map.get(&key) else {
                return Ok(true);
            };
            for &r_idx in cands {
                if seen.is_seen(r_idx) {
                    continue;
                }
                let Some(rrow) = right_rows.get(r_idx) else {
                    continue;
                };
                let matched = if *pure_equi {
                    let rval = right_acc.eval_ref(rrow, ctx)?;
                    fast_values_match(lval.as_ref(), rval.as_ref(), *op)?
                } else {
                    verify_on_predicate(&join.constraint, lrow, rrow, ctx)?
                };
                if matched {
                    seen.mark(r_idx);
                    *l_matched = true;
                    if let Some(slot) = right_matched.get_mut(r_idx) {
                        *slot = true;
                    }
                    out.push(plan.combine(lrow, rrow, &join.constraint));
                }
            }
        }
        BranchHashIndex::Multi {
            left_accs,
            right_accs,
            ops,
            pure_equi,
            map,
        } => {
            let (keys, lvals) = match eval_multi_key(left_accs, ops, lrow, ctx)? {
                MultiKeyEval::Keys(ks, vs) => (ks, vs),
                MultiKeyEval::HasNull => return Ok(true),
                MultiKeyEval::Unhashable => return Ok(false),
            };
            let Some(cands) = map.get(&keys) else {
                return Ok(true);
            };
            for &r_idx in cands {
                if seen.is_seen(r_idx) {
                    continue;
                }
                let Some(rrow) = right_rows.get(r_idx) else {
                    continue;
                };
                let matched = if *pure_equi {
                    verify_multi_equi(&lvals, right_accs, ops, rrow, ctx)?
                } else {
                    verify_on_predicate(&join.constraint, lrow, rrow, ctx)?
                };
                if matched {
                    seen.mark(r_idx);
                    *l_matched = true;
                    if let Some(slot) = right_matched.get_mut(r_idx) {
                        *slot = true;
                    }
                    out.push(plan.combine(lrow, rrow, &join.constraint));
                }
            }
        }
    }
    Ok(true)
}
