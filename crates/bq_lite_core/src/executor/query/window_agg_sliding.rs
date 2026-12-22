use crate::ast::{FunctionCall, WindowFrame, WindowFrameBound, WindowFrameUnit, WindowSpec};
use crate::error::{BqError, BqResult};
use crate::executor::context::ExecContext;
use crate::executor::evaluator::eval_expr;
use crate::types::BqValue;

use super::window_agg_queue::{eval_bounds_float_queue, eval_bounds_min_max, is_monotonic_bounds};
use super::window_fns::{set_out, WindowPart};
use super::window_frames::{eval_offset_int, frame_bounds, keys_equal};

pub(super) fn compute_peer_ranges(
    part_keys: &[Vec<BqValue>],
) -> BqResult<(Vec<usize>, Vec<usize>)> {
    let total = part_keys.len();
    let mut starts = vec![0; total];
    let mut ends = vec![0; total];
    let mut start = 0;
    while start < total {
        let cur = part_keys.get(start).map_or(&[][..], Vec::as_slice);
        let mut end = start + 1;
        while end < total {
            let next = part_keys.get(end).map_or(&[][..], Vec::as_slice);
            if !keys_equal(cur, next)? {
                break;
            }
            end += 1;
        }
        let peer_end = end - 1;
        for slot in starts.get_mut(start..end).unwrap_or(&mut []) {
            *slot = start;
        }
        for slot in ends.get_mut(start..end).unwrap_or(&mut []) {
            *slot = peer_end;
        }
        start = end;
    }
    Ok((starts, ends))
}

#[derive(Clone, Copy)]
enum ResolvedRowBound {
    UnboundedStart,
    UnboundedEnd,
    Offset(i128),
}

fn resolve_static_row_bound(
    bound: &WindowFrameBound,
    ctx: &ExecContext<'_>,
) -> BqResult<ResolvedRowBound> {
    match bound {
        WindowFrameBound::Preceding(None) => Ok(ResolvedRowBound::UnboundedStart),
        WindowFrameBound::Following(None) => Ok(ResolvedRowBound::UnboundedEnd),
        WindowFrameBound::CurrentRow => Ok(ResolvedRowBound::Offset(0)),
        WindowFrameBound::Preceding(Some(e)) => {
            let n = i128::try_from(eval_offset_int(e, ctx)?).unwrap_or(i128::MAX);
            Ok(ResolvedRowBound::Offset(-n))
        }
        WindowFrameBound::Following(Some(e)) => {
            let n = i128::try_from(eval_offset_int(e, ctx)?).unwrap_or(i128::MAX);
            Ok(ResolvedRowBound::Offset(n))
        }
    }
}

const fn eval_resolved_row_bound(bound: ResolvedRowBound, pos: i128, last: i128) -> i128 {
    match bound {
        ResolvedRowBound::UnboundedStart => 0,
        ResolvedRowBound::UnboundedEnd => last,
        ResolvedRowBound::Offset(delta) => pos.saturating_add(delta),
    }
}

const fn has_numeric_offsets(frame: &WindowFrame) -> bool {
    matches!(
        frame.start,
        WindowFrameBound::Preceding(Some(_)) | WindowFrameBound::Following(Some(_))
    ) || matches!(
        frame.end,
        Some(WindowFrameBound::Preceding(Some(_)) | WindowFrameBound::Following(Some(_)))
    )
}

pub(super) fn compute_all_frame_bounds(
    spec: &WindowSpec,
    part_len: usize,
    part_keys: &[Vec<BqValue>],
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<(usize, usize)>> {
    let last = part_len.saturating_sub(1);
    if let Some(ref frame) = spec.frame {
        if frame.unit == WindowFrameUnit::Rows {
            let start_b = resolve_static_row_bound(&frame.start, ctx)?;
            let end_b = match &frame.end {
                Some(b) => resolve_static_row_bound(b, ctx)?,
                None => ResolvedRowBound::Offset(0),
            };
            let last_i = i128::try_from(last).unwrap_or(i128::MAX);
            let mut bounds = Vec::with_capacity(part_len);
            for pos in 0..part_len {
                let pos_i = i128::try_from(pos).unwrap_or(0);
                let s = eval_resolved_row_bound(start_b, pos_i, last_i);
                let e = eval_resolved_row_bound(end_b, pos_i, last_i);
                if e < 0 || s > last_i || s > e {
                    bounds.push((1, 0));
                } else {
                    let su = usize::try_from(s.max(0)).unwrap_or(0);
                    let eu = usize::try_from(e.min(last_i)).unwrap_or(last);
                    bounds.push((su, eu));
                }
            }
            return Ok(bounds);
        }
        if !has_numeric_offsets(frame) {
            let (peer_starts, peer_ends) = compute_peer_ranges(part_keys)?;
            let end_bound = frame.end.as_ref().unwrap_or(&WindowFrameBound::CurrentRow);
            let mut bounds = Vec::with_capacity(part_len);
            for pos in 0..part_len {
                let s = match frame.start {
                    WindowFrameBound::CurrentRow if spec.order_by.is_empty() => 0,
                    WindowFrameBound::CurrentRow => peer_starts.get(pos).copied().unwrap_or(pos),
                    WindowFrameBound::Following(None) => last,
                    WindowFrameBound::Preceding(_) | WindowFrameBound::Following(Some(_)) => 0,
                };
                let e = match end_bound {
                    WindowFrameBound::CurrentRow if spec.order_by.is_empty() => last,
                    WindowFrameBound::CurrentRow => peer_ends.get(pos).copied().unwrap_or(pos),
                    WindowFrameBound::Preceding(None) => 0,
                    WindowFrameBound::Following(_) | WindowFrameBound::Preceding(Some(_)) => last,
                };
                bounds.push((s, e));
            }
            return Ok(bounds);
        }
    }
    let mut bounds = Vec::with_capacity(part_len);
    for pos in 0..part_len {
        bounds.push(frame_bounds(spec, pos, part_len, part_keys, ctx)?);
    }
    Ok(bounds)
}

pub(super) fn eval_bounded_agg(
    upper: &str,
    call: &FunctionCall,
    part: WindowPart<'_>,
    bounds: &[(usize, usize)],
    ctx: &ExecContext<'_>,
    out: &mut [BqValue],
) -> BqResult<bool> {
    if call.distinct
        || call.having.is_some()
        || call.safe_prefix
        || call.null_handling.is_some()
        || call.args.len() != 1
    {
        return Ok(false);
    }
    if !matches!(
        upper,
        "COUNT"
            | "COUNTIF"
            | "SUM"
            | "AVG"
            | "MIN"
            | "MAX"
            | "LOGICAL_OR"
            | "LOGICAL_AND"
            | "ANY_VALUE"
    ) {
        return Ok(false);
    }
    let Some(arg) = call.args.first() else {
        return Ok(false);
    };
    let mut vals = Vec::with_capacity(part.indices.len());
    for &row_idx in part.indices {
        let row = part
            .rows
            .get(row_idx)
            .ok_or_else(|| BqError::internal("row idx"))?;
        vals.push(eval_expr(&arg.expr, row, ctx)?);
    }
    match upper {
        "COUNT" => {
            eval_bounds_count(&vals, part.indices, bounds, out, false);
            Ok(true)
        }
        "COUNTIF" => {
            eval_bounds_count(&vals, part.indices, bounds, out, true);
            Ok(true)
        }
        "LOGICAL_OR" => eval_bounds_logical(&vals, part.indices, bounds, out, false),
        "LOGICAL_AND" => eval_bounds_logical(&vals, part.indices, bounds, out, true),
        "ANY_VALUE" => {
            eval_bounds_any_value(&vals, part.indices, bounds, out);
            Ok(true)
        }
        "SUM" => eval_bounds_sum_or_avg(&vals, part.indices, bounds, out, false),
        "AVG" => eval_bounds_sum_or_avg(&vals, part.indices, bounds, out, true),
        "MIN" => eval_bounds_min_max(&vals, part.indices, bounds, out, true),
        "MAX" => eval_bounds_min_max(&vals, part.indices, bounds, out, false),
        _ => Ok(false),
    }
}

fn eval_bounds_count(
    vals: &[BqValue],
    indices: &[usize],
    bounds: &[(usize, usize)],
    out: &mut [BqValue],
    count_if: bool,
) {
    let n = vals.len();
    let mut prefix = Vec::with_capacity(n + 1);
    prefix.push(0_i64);
    let mut acc = 0_i64;
    for v in vals {
        let hit = if count_if {
            matches!(v, BqValue::Bool(true))
        } else {
            !v.is_null()
        };
        if hit {
            acc = acc.saturating_add(1);
        }
        prefix.push(acc);
    }
    for (&row_idx, &(s, e)) in indices.iter().zip(bounds.iter()) {
        let count = if s <= e && e < n {
            let hi = prefix.get(e + 1).copied().unwrap_or(0);
            let lo = prefix.get(s).copied().unwrap_or(0);
            hi.saturating_sub(lo)
        } else {
            0
        };
        set_out(out, row_idx, BqValue::Int64(count));
    }
}

fn eval_bounds_logical(
    vals: &[BqValue],
    indices: &[usize],
    bounds: &[(usize, usize)],
    out: &mut [BqValue],
    is_and: bool,
) -> BqResult<bool> {
    let n = vals.len();
    let mut p_true = Vec::with_capacity(n + 1);
    let mut p_false = Vec::with_capacity(n + 1);
    p_true.push(0_usize);
    p_false.push(0_usize);
    let mut trues = 0_usize;
    let mut falses = 0_usize;
    for v in vals {
        if let BqValue::Bool(b) = v {
            if *b {
                trues += 1;
            } else {
                falses += 1;
            }
        } else if !v.is_null() {
            return Err(BqError::query("LOGICAL_AND/OR expects BOOL"));
        }
        p_true.push(trues);
        p_false.push(falses);
    }
    for (&row_idx, &(s, e)) in indices.iter().zip(bounds.iter()) {
        let val = if s <= e && e < n {
            let t = p_true.get(e + 1).copied().unwrap_or(0) - p_true.get(s).copied().unwrap_or(0);
            let f = p_false.get(e + 1).copied().unwrap_or(0) - p_false.get(s).copied().unwrap_or(0);
            if t + f == 0 {
                BqValue::Null
            } else if is_and {
                BqValue::Bool(f == 0)
            } else {
                BqValue::Bool(t > 0)
            }
        } else {
            BqValue::Null
        };
        set_out(out, row_idx, val);
    }
    Ok(true)
}

fn eval_bounds_any_value(
    vals: &[BqValue],
    indices: &[usize],
    bounds: &[(usize, usize)],
    out: &mut [BqValue],
) {
    let n = vals.len();
    let mut next_non_null = vec![n; n + 1];
    let mut next = n;
    for i in (0..n).rev() {
        if vals.get(i).is_some_and(|v| !v.is_null()) {
            next = i;
        }
        if let Some(slot) = next_non_null.get_mut(i) {
            *slot = next;
        }
    }
    for (&row_idx, &(s, e)) in indices.iter().zip(bounds.iter()) {
        let val = if s <= e && e < n {
            let idx = next_non_null.get(s).copied().unwrap_or(n);
            if idx <= e {
                vals.get(idx).cloned().unwrap_or(BqValue::Null)
            } else {
                BqValue::Null
            }
        } else {
            BqValue::Null
        };
        set_out(out, row_idx, val);
    }
}

enum NumericKind {
    IntOnly,
    FloatMixed,
    Other,
}

fn classify_numeric_vals(vals: &[BqValue]) -> NumericKind {
    let mut has_float = false;
    for v in vals {
        if matches!(v, BqValue::Float64(_)) {
            has_float = true;
        } else if !matches!(v, BqValue::Null | BqValue::Int64(_)) {
            return NumericKind::Other;
        }
    }
    if has_float {
        NumericKind::FloatMixed
    } else {
        NumericKind::IntOnly
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "AVG over INT64 returns IEEE-754 FLOAT64 in GoogleSQL"
)]
fn eval_bounds_sum_or_avg(
    vals: &[BqValue],
    indices: &[usize],
    bounds: &[(usize, usize)],
    out: &mut [BqValue],
    is_avg: bool,
) -> BqResult<bool> {
    match classify_numeric_vals(vals) {
        NumericKind::Other => Ok(false),
        NumericKind::FloatMixed => {
            if !is_monotonic_bounds(bounds, vals.len()) {
                return Ok(false);
            }
            eval_bounds_float_queue(vals, indices, bounds, out, is_avg)?;
            Ok(true)
        }
        NumericKind::IntOnly => {
            let n = vals.len();
            let mut p_sum = Vec::with_capacity(n + 1);
            let mut p_cnt = Vec::with_capacity(n + 1);
            p_sum.push(0_i128);
            p_cnt.push(0_u64);
            let mut sum = 0_i128;
            let mut cnt = 0_u64;
            for v in vals {
                if let BqValue::Int64(x) = v {
                    sum += i128::from(*x);
                    cnt += 1;
                }
                p_sum.push(sum);
                p_cnt.push(cnt);
            }
            for (&row_idx, &(s, e)) in indices.iter().zip(bounds.iter()) {
                let val = if s <= e && e < n {
                    let c =
                        p_cnt.get(e + 1).copied().unwrap_or(0) - p_cnt.get(s).copied().unwrap_or(0);
                    if c == 0 {
                        BqValue::Null
                    } else {
                        let diff = p_sum.get(e + 1).copied().unwrap_or(0)
                            - p_sum.get(s).copied().unwrap_or(0);
                        if is_avg {
                            BqValue::Float64((diff as f64) / (c as f64))
                        } else {
                            let narrowed = i64::try_from(diff)
                                .map_err(|_| BqError::semantic("INT64 overflow in SUM"))?;
                            BqValue::Int64(narrowed)
                        }
                    }
                } else {
                    BqValue::Null
                };
                set_out(out, row_idx, val);
            }
            Ok(true)
        }
    }
}
