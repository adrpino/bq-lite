use std::cmp::Ordering;

use crate::ast::{Expr, FunctionCall, NullHandling, OrderByExpr};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowRef};
use crate::executor::evaluator::{eval_expr, eval_expr_ref};
use crate::types::{BqType, BqValue};

use super::agg_builtins::dedup_values;
use super::sort::{compare_key_slices, compare_single_order_key, sort_with_order_keys};
use super::type_infer::infer_expr_type;

const TOP_K_HEAP_MAX_CAP: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArrayAggOutput {
    Array,
    ScalarDeferred,
}

#[derive(Clone)]
pub(super) struct ArrayAggSpec<'a> {
    pub arg_expr: &'a Expr,
    pub cond_guard: Option<&'a Expr>,
    pub output: ArrayAggOutput,
    pub order_by: &'a [OrderByExpr],
    pub ignore_nulls: bool,
    pub distinct: bool,
    pub limit: Option<usize>,
}

pub(super) fn build_array_agg_spec<'a>(
    call: &'a FunctionCall,
    sample: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<ArrayAggSpec<'a>> {
    let arg = call
        .args
        .first()
        .ok_or_else(|| BqError::query("ARRAY_AGG requires 1 argument"))?;
    if let BqType::Array(inner) = infer_expr_type(&arg.expr, sample, ctx) {
        return Err(BqError::query(format!(
            "The argument to ARRAY_AGG must not be an array type but was ARRAY<{inner}>"
        )));
    }
    let limit = match call.limit {
        Some(ref lim_expr) => {
            if let BqValue::Int64(n) = eval_expr(lim_expr, &EvalRow::default(), ctx)? {
                Some(usize::try_from(n.max(0)).unwrap_or(0))
            } else {
                None
            }
        }
        None => None,
    };
    Ok(ArrayAggSpec {
        arg_expr: &arg.expr,
        cond_guard: None,
        output: ArrayAggOutput::Array,
        order_by: &call.order_by,
        ignore_nulls: call.null_handling == Some(NullHandling::IgnoreNulls),
        distinct: call.distinct,
        limit,
    })
}

pub(super) struct SingleBestEntry {
    val: BqValue,
    key0: BqValue,
    rest_keys: Vec<BqValue>,
}

pub(super) struct TopKEntry {
    val: BqValue,
    keys: Vec<BqValue>,
    seq: usize,
}

pub(super) struct TopKState {
    cap: usize,
    seq: usize,
    heap: Vec<TopKEntry>,
}

pub(super) enum ArrayAggAcc {
    SingleBest(Option<Box<SingleBestEntry>>),
    TopK(Box<TopKState>),
    FirstN { cap: usize, vals: Vec<BqValue> },
    Collect(Vec<(BqValue, Vec<BqValue>)>),
}

impl ArrayAggAcc {
    pub(super) fn new(spec: &ArrayAggSpec<'_>) -> Self {
        match (spec.limit, spec.distinct, spec.order_by.is_empty()) {
            (Some(1), false, false) => Self::SingleBest(None),
            (Some(cap), false, false) if (2..=TOP_K_HEAP_MAX_CAP).contains(&cap) => {
                Self::TopK(Box::new(TopKState {
                    cap,
                    seq: 0,
                    heap: Vec::new(),
                }))
            }
            (Some(cap), false, true) => Self::FirstN {
                cap,
                vals: Vec::new(),
            },
            _ => Self::Collect(Vec::new()),
        }
    }

    pub(super) fn push_row(
        &mut self,
        spec: &ArrayAggSpec<'_>,
        row: RowRef<'_>,
        ctx: &ExecContext<'_>,
    ) -> BqResult<()> {
        if let Self::SingleBest(best) = self {
            if spec.output == ArrayAggOutput::ScalarDeferred && spec.order_by.len() == 1 {
                return push_single_best_deferred(best, spec, row, ctx);
            }
        }
        let val = eval_guarded_arg(spec, row, ctx)?;
        if spec.ignore_nulls && val.is_null() {
            return Ok(());
        }
        match self {
            Self::SingleBest(best) => push_single_best(best, spec.order_by, val, row, ctx),
            Self::TopK(tk) => push_top_k(tk, spec.order_by, val, row, ctx),
            Self::FirstN { cap, vals } => {
                if vals.len() < *cap {
                    vals.push(val);
                }
                Ok(())
            }
            Self::Collect(items) => {
                let mut keys = Vec::with_capacity(spec.order_by.len());
                for ob in spec.order_by {
                    keys.push(eval_sort_key(ob, row, ctx)?);
                }
                items.push((val, keys));
                Ok(())
            }
        }
    }

    pub(super) fn finalize(self, spec: &ArrayAggSpec<'_>) -> BqResult<BqValue> {
        if spec.output == ArrayAggOutput::ScalarDeferred {
            if let Self::SingleBest(best) = self {
                return Ok(best.map_or(BqValue::Null, |entry| entry.val));
            }
        }
        let mut vals = match self {
            Self::SingleBest(best) => best.map_or_else(Vec::new, |entry| vec![entry.val]),
            Self::TopK(mut tk) => finalize_top_k(&mut tk.heap, spec.order_by)?,
            Self::FirstN { vals, .. } => vals,
            Self::Collect(mut items) => {
                if !spec.order_by.is_empty() {
                    sort_with_order_keys(&mut items, spec.order_by)?;
                }
                let mut out: Vec<BqValue> = items.into_iter().map(|(v, _)| v).collect();
                if spec.distinct {
                    dedup_values(&mut out)?;
                }
                if let Some(cap) = spec.limit {
                    out.truncate(cap);
                }
                out
            }
        };
        if let Some(cap) = spec.limit {
            vals.truncate(cap);
        }
        if vals.is_empty() {
            Ok(BqValue::Null)
        } else {
            Ok(BqValue::Array(vals))
        }
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "IF condition only accepts BOOL or NULL"
)]
fn eval_guarded_arg(
    spec: &ArrayAggSpec<'_>,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    if let Some(cond) = spec.cond_guard {
        match eval_expr_ref(cond, row, ctx)? {
            BqValue::Bool(true) => eval_expr_ref(spec.arg_expr, row, ctx),
            BqValue::Bool(false) | BqValue::Null => Ok(BqValue::Null),
            other => Err(BqError::query(format!(
                "IF condition must be BOOL, got {}",
                other.infer_type()?
            ))),
        }
    } else {
        eval_expr_ref(spec.arg_expr, row, ctx)
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "IF condition only accepts BOOL or NULL"
)]
fn push_single_best_deferred(
    best: &mut Option<Box<SingleBestEntry>>,
    spec: &ArrayAggSpec<'_>,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<()> {
    let cond_true = if let Some(cond) = spec.cond_guard {
        match eval_expr_ref(cond, row, ctx)? {
            BqValue::Bool(true) => true,
            BqValue::Bool(false) | BqValue::Null => {
                if spec.ignore_nulls {
                    return Ok(());
                }
                false
            }
            other => {
                return Err(BqError::query(format!(
                    "IF condition must be BOOL, got {}",
                    other.infer_type()?
                )))
            }
        }
    } else {
        true
    };
    let Some(ob0) = spec.order_by.first() else {
        return Ok(());
    };
    let k0 = eval_sort_key(ob0, row, ctx)?;
    let take = match best {
        None => true,
        Some(cur) => compare_single_order_key(&k0, &cur.key0, ob0)? == Ordering::Less,
    };
    if take {
        let val = if cond_true {
            eval_expr_ref(spec.arg_expr, row, ctx)?
        } else {
            BqValue::Null
        };
        *best = Some(Box::new(SingleBestEntry {
            val,
            key0: k0,
            rest_keys: Vec::new(),
        }));
    }
    Ok(())
}

fn eval_sort_key(ob: &OrderByExpr, row: RowRef<'_>, ctx: &ExecContext<'_>) -> BqResult<BqValue> {
    let key = eval_expr_ref(&ob.expr, row, ctx)?;
    super::key_types::check_order_key(&key)?;
    Ok(key)
}

fn push_single_best(
    best: &mut Option<Box<SingleBestEntry>>,
    order_by: &[OrderByExpr],
    val: BqValue,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<()> {
    let Some(ob0) = order_by.first() else {
        return Ok(());
    };
    let k0 = eval_sort_key(ob0, row, ctx)?;
    if order_by.len() == 1 {
        let take = match best {
            None => true,
            Some(cur) => compare_single_order_key(&k0, &cur.key0, ob0)? == Ordering::Less,
        };
        if take {
            *best = Some(Box::new(SingleBestEntry {
                val,
                key0: k0,
                rest_keys: Vec::new(),
            }));
        }
        return Ok(());
    }
    let mut rest_keys = Vec::with_capacity(order_by.len().saturating_sub(1));
    for ob in order_by.iter().skip(1) {
        rest_keys.push(eval_sort_key(ob, row, ctx)?);
    }
    let take = match best {
        None => true,
        Some(cur) => {
            let mut ord = compare_single_order_key(&k0, &cur.key0, ob0)?;
            if ord == Ordering::Equal {
                ord = compare_key_slices(
                    &rest_keys,
                    &cur.rest_keys,
                    order_by.get(1..).unwrap_or(&[]),
                )?;
            }
            ord == Ordering::Less
        }
    };
    if take {
        *best = Some(Box::new(SingleBestEntry {
            val,
            key0: k0,
            rest_keys,
        }));
    }
    Ok(())
}

fn compare_top_k(a: &TopKEntry, b: &TopKEntry, order_by: &[OrderByExpr]) -> BqResult<Ordering> {
    let ord = compare_key_slices(&a.keys, &b.keys, order_by)?;
    Ok(if ord == Ordering::Equal {
        a.seq.cmp(&b.seq)
    } else {
        ord
    })
}

fn push_top_k(
    tk: &mut TopKState,
    order_by: &[OrderByExpr],
    val: BqValue,
    row: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<()> {
    let mut keys = Vec::with_capacity(order_by.len());
    for ob in order_by {
        keys.push(eval_sort_key(ob, row, ctx)?);
    }
    let seq = tk.seq;
    tk.seq = seq.saturating_add(1);
    let cand = TopKEntry { val, keys, seq };
    if tk.heap.len() < tk.cap {
        tk.heap.push(cand);
        let last = tk.heap.len() - 1;
        sift_up_max(&mut tk.heap, last, order_by)?;
        return Ok(());
    }
    if let Some(worst) = tk.heap.first() {
        if compare_top_k(&cand, worst, order_by)? == Ordering::Less {
            if let Some(root) = tk.heap.first_mut() {
                *root = cand;
            }
            sift_down_max(&mut tk.heap, 0, order_by)?;
        }
    }
    Ok(())
}

fn sift_up_max(heap: &mut [TopKEntry], mut idx: usize, order_by: &[OrderByExpr]) -> BqResult<()> {
    while idx > 0 {
        let parent = (idx - 1) / 2;
        let (Some(child), Some(par)) = (heap.get(idx), heap.get(parent)) else {
            break;
        };
        if compare_top_k(child, par, order_by)? == Ordering::Greater {
            heap.swap(idx, parent);
            idx = parent;
        } else {
            break;
        }
    }
    Ok(())
}

fn sift_down_max(heap: &mut [TopKEntry], mut idx: usize, order_by: &[OrderByExpr]) -> BqResult<()> {
    let len = heap.len();
    loop {
        let left = idx * 2 + 1;
        if left >= len {
            break;
        }
        let right = left + 1;
        let mut largest = idx;
        if let (Some(lv), Some(cur)) = (heap.get(left), heap.get(largest)) {
            if compare_top_k(lv, cur, order_by)? == Ordering::Greater {
                largest = left;
            }
        }
        if right < len {
            if let (Some(rv), Some(cur)) = (heap.get(right), heap.get(largest)) {
                if compare_top_k(rv, cur, order_by)? == Ordering::Greater {
                    largest = right;
                }
            }
        }
        if largest == idx {
            break;
        }
        heap.swap(idx, largest);
        idx = largest;
    }
    Ok(())
}

fn finalize_top_k(heap: &mut Vec<TopKEntry>, order_by: &[OrderByExpr]) -> BqResult<Vec<BqValue>> {
    let mut sort_err: Option<Box<BqError>> = None;
    heap.sort_by(|a, b| {
        if sort_err.is_some() {
            return Ordering::Equal;
        }
        match compare_top_k(a, b, order_by) {
            Ok(ord) => ord,
            Err(e) => {
                sort_err = Some(e);
                Ordering::Equal
            }
        }
    });
    if let Some(e) = sort_err {
        return Err(e);
    }
    Ok(heap.drain(..).map(|e| e.val).collect())
}
