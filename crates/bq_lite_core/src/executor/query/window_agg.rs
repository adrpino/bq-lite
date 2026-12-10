use std::cmp::Ordering;

use crate::ast::{BinaryOp, Expr, FunctionCall, WindowFrameBound, WindowFrameUnit, WindowSpec};
use crate::error::{BqError, BqResult};
use crate::executor::context::ExecContext;
use crate::executor::evaluator::{compare_values, eval_binary, eval_expr};
use crate::types::BqValue;

use super::agg_builtins::eval_aggregate_call;
use super::exec_util::RowSlice;
use super::window_agg_sliding::{compute_all_frame_bounds, compute_peer_ranges, eval_bounded_agg};
use super::window_fns::{set_out, WindowPart};

pub(super) fn eval_window_agg(
    upper: &str,
    call: &FunctionCall,
    spec: &WindowSpec,
    part: WindowPart<'_>,
    ctx: &ExecContext<'_>,
    out: &mut [BqValue],
) -> BqResult<()> {
    if part.indices.is_empty() {
        return Ok(());
    }
    if is_whole_partition_frame(spec) {
        return eval_whole_partition_agg(upper, call, part, ctx, out);
    }
    if let Some(use_peers) = prefix_frame_mode(spec) {
        if eval_prefix_agg(upper, call, part, use_peers, ctx, out)? {
            return Ok(());
        }
    }
    if let Some(use_peers) = suffix_frame_mode(spec) {
        if eval_suffix_agg(upper, call, part, use_peers, ctx, out)? {
            return Ok(());
        }
    }
    let bounds = compute_all_frame_bounds(spec, part.indices.len(), part.keys, ctx)?;
    let is_count_star = upper == "COUNT"
        && call.having.is_none()
        && call.null_handling.is_none()
        && matches!(call.args.first().map(|a| &a.expr), Some(Expr::Star));
    if is_count_star {
        for (&row_idx, &(start, end)) in part.indices.iter().zip(bounds.iter()) {
            let count = if start <= end && end < part.indices.len() {
                end - start + 1
            } else {
                0
            };
            set_out(
                out,
                row_idx,
                BqValue::Int64(i64::try_from(count).unwrap_or(i64::MAX)),
            );
        }
        return Ok(());
    }
    if eval_bounded_agg(upper, call, part, &bounds, ctx, out)? {
        return Ok(());
    }
    for (&row_idx, &(start, end)) in part.indices.iter().zip(bounds.iter()) {
        let indices = part.indices.get(start..=end).unwrap_or(&[]);
        let val = eval_aggregate_call(
            call,
            RowSlice::Indexed {
                rows: part.rows,
                indices,
            },
            ctx,
        )?;
        set_out(out, row_idx, val);
    }
    Ok(())
}

fn is_whole_partition_frame(spec: &WindowSpec) -> bool {
    match &spec.frame {
        None => spec.order_by.is_empty(),
        Some(frame) => {
            let unbounded_start = matches!(frame.start, WindowFrameBound::Preceding(None));
            let unbounded_end = matches!(frame.end, Some(WindowFrameBound::Following(None)));
            if unbounded_start && unbounded_end {
                return true;
            }
            if frame.unit == WindowFrameUnit::Range && spec.order_by.is_empty() {
                let start_at_zero = matches!(
                    frame.start,
                    WindowFrameBound::Preceding(None) | WindowFrameBound::CurrentRow
                );
                let end_at_last = matches!(
                    frame.end,
                    None | Some(WindowFrameBound::CurrentRow | WindowFrameBound::Following(None))
                );
                return start_at_zero && end_at_last;
            }
            false
        }
    }
}

fn prefix_frame_mode(spec: &WindowSpec) -> Option<bool> {
    match &spec.frame {
        None if !spec.order_by.is_empty() => Some(true),
        Some(frame)
            if matches!(frame.start, WindowFrameBound::Preceding(None))
                && matches!(frame.end, None | Some(WindowFrameBound::CurrentRow)) =>
        {
            match frame.unit {
                WindowFrameUnit::Rows => Some(false),
                WindowFrameUnit::Range if !spec.order_by.is_empty() => Some(true),
                WindowFrameUnit::Range => None,
            }
        }
        _ => None,
    }
}

fn suffix_frame_mode(spec: &WindowSpec) -> Option<bool> {
    let frame = spec.frame.as_ref()?;
    if matches!(frame.start, WindowFrameBound::CurrentRow)
        && matches!(frame.end, Some(WindowFrameBound::Following(None)))
    {
        return match frame.unit {
            WindowFrameUnit::Rows => Some(false),
            WindowFrameUnit::Range if !spec.order_by.is_empty() => Some(true),
            WindowFrameUnit::Range => None,
        };
    }
    None
}

fn eval_whole_partition_agg(
    upper: &str,
    call: &FunctionCall,
    part: WindowPart<'_>,
    ctx: &ExecContext<'_>,
    out: &mut [BqValue],
) -> BqResult<()> {
    let val = if upper == "COUNT"
        && call.having.is_none()
        && call.null_handling.is_none()
        && matches!(call.args.first().map(|a| &a.expr), Some(Expr::Star))
    {
        BqValue::Int64(i64::try_from(part.indices.len()).unwrap_or(i64::MAX))
    } else {
        eval_aggregate_call(
            call,
            RowSlice::Indexed {
                rows: part.rows,
                indices: part.indices,
            },
            ctx,
        )?
    };
    for &row_idx in part.indices {
        set_out(out, row_idx, val.clone());
    }
    Ok(())
}

fn is_prefix_supported_agg(upper: &str) -> bool {
    matches!(
        upper,
        "COUNT"
            | "COUNTIF"
            | "SUM"
            | "MIN"
            | "MAX"
            | "AVG"
            | "LOGICAL_OR"
            | "LOGICAL_AND"
            | "ANY_VALUE"
    )
}

fn eval_prefix_agg(
    upper: &str,
    call: &FunctionCall,
    part: WindowPart<'_>,
    use_peers: bool,
    ctx: &ExecContext<'_>,
    out: &mut [BqValue],
) -> BqResult<bool> {
    if call.distinct || call.having.is_some() || call.safe_prefix || call.null_handling.is_some() {
        return Ok(false);
    }
    let Some(arg) = call.args.first() else {
        return Ok(false);
    };
    if upper == "COUNT" && matches!(arg.expr, Expr::Star) {
        let peer_ends = if use_peers {
            Some(compute_peer_ranges(part.keys)?.1)
        } else {
            None
        };
        for (pos, &row_idx) in part.indices.iter().enumerate() {
            let end = peer_ends
                .as_ref()
                .and_then(|e| e.get(pos).copied())
                .unwrap_or(pos);
            set_out(
                out,
                row_idx,
                BqValue::Int64(i64::try_from(end + 1).unwrap_or(i64::MAX)),
            );
        }
        return Ok(true);
    }
    if call.args.len() != 1 || !is_prefix_supported_agg(upper) {
        return Ok(false);
    }
    let mut vals = Vec::with_capacity(part.indices.len());
    for &row_idx in part.indices {
        let row = part
            .rows
            .get(row_idx)
            .ok_or_else(|| BqError::internal("row idx"))?;
        vals.push(eval_expr(&arg.expr, row, ctx)?);
    }
    let Some(prefix) = build_prefix_values(upper, &vals)? else {
        return Ok(false);
    };
    let peer_ends = if use_peers {
        Some(compute_peer_ranges(part.keys)?.1)
    } else {
        None
    };
    for (pos, &row_idx) in part.indices.iter().enumerate() {
        let end = peer_ends
            .as_ref()
            .and_then(|e| e.get(pos).copied())
            .unwrap_or(pos);
        let val = prefix.get(end).cloned().unwrap_or(BqValue::Null);
        set_out(out, row_idx, val);
    }
    Ok(true)
}

fn eval_suffix_agg(
    upper: &str,
    call: &FunctionCall,
    part: WindowPart<'_>,
    use_peers: bool,
    ctx: &ExecContext<'_>,
    out: &mut [BqValue],
) -> BqResult<bool> {
    if call.distinct || call.having.is_some() || call.safe_prefix || call.null_handling.is_some() {
        return Ok(false);
    }
    let Some(arg) = call.args.first() else {
        return Ok(false);
    };
    let n = part.indices.len();
    if upper == "COUNT" && matches!(arg.expr, Expr::Star) {
        let peer_starts = if use_peers {
            Some(compute_peer_ranges(part.keys)?.0)
        } else {
            None
        };
        for (pos, &row_idx) in part.indices.iter().enumerate() {
            let start = peer_starts
                .as_ref()
                .and_then(|s| s.get(pos).copied())
                .unwrap_or(pos);
            set_out(
                out,
                row_idx,
                BqValue::Int64(i64::try_from(n.saturating_sub(start)).unwrap_or(i64::MAX)),
            );
        }
        return Ok(true);
    }
    if call.args.len() != 1 || !is_prefix_supported_agg(upper) {
        return Ok(false);
    }
    let mut rev_vals = Vec::with_capacity(n);
    for &row_idx in part.indices.iter().rev() {
        let row = part
            .rows
            .get(row_idx)
            .ok_or_else(|| BqError::internal("row idx"))?;
        rev_vals.push(eval_expr(&arg.expr, row, ctx)?);
    }
    let Some(rev_prefix) = build_prefix_values(upper, &rev_vals)? else {
        return Ok(false);
    };
    let peer_starts = if use_peers {
        Some(compute_peer_ranges(part.keys)?.0)
    } else {
        None
    };
    for (pos, &row_idx) in part.indices.iter().enumerate() {
        let start = peer_starts
            .as_ref()
            .and_then(|s| s.get(pos).copied())
            .unwrap_or(pos);
        let rev_idx = n.saturating_sub(1).saturating_sub(start);
        let val = rev_prefix.get(rev_idx).cloned().unwrap_or(BqValue::Null);
        set_out(out, row_idx, val);
    }
    Ok(true)
}

fn build_prefix_values(upper: &str, vals: &[BqValue]) -> BqResult<Option<Vec<BqValue>>> {
    match upper {
        "COUNT" => Ok(Some(prefix_count(vals, false))),
        "COUNTIF" => Ok(Some(prefix_count(vals, true))),
        "SUM" => prefix_sum(vals).map(Some),
        "MIN" => prefix_min_max(vals, true).map(Some),
        "MAX" => prefix_min_max(vals, false).map(Some),
        "AVG" => Ok(prefix_avg(vals)),
        "LOGICAL_OR" => prefix_logical(vals, false).map(Some),
        "LOGICAL_AND" => prefix_logical(vals, true).map(Some),
        "ANY_VALUE" => Ok(Some(prefix_any_value(vals))),
        _ => Ok(None),
    }
}

fn prefix_count(vals: &[BqValue], count_if: bool) -> Vec<BqValue> {
    let mut prefix = Vec::with_capacity(vals.len());
    let mut count = 0_i64;
    for v in vals {
        let hit = if count_if {
            matches!(v, BqValue::Bool(true))
        } else {
            !v.is_null()
        };
        if hit {
            count = count.saturating_add(1);
        }
        prefix.push(BqValue::Int64(count));
    }
    prefix
}

fn prefix_logical(vals: &[BqValue], is_and: bool) -> BqResult<Vec<BqValue>> {
    let mut prefix = Vec::with_capacity(vals.len());
    let mut acc: Option<bool> = None;
    for v in vals {
        if let BqValue::Bool(b) = v {
            acc = Some(match acc {
                None => *b,
                Some(cur) if is_and => cur && *b,
                Some(cur) => cur || *b,
            });
        } else if !v.is_null() {
            return Err(BqError::query("LOGICAL_AND/OR expects BOOL"));
        }
        prefix.push(acc.map_or(BqValue::Null, BqValue::Bool));
    }
    Ok(prefix)
}

fn prefix_any_value(vals: &[BqValue]) -> Vec<BqValue> {
    let mut prefix = Vec::with_capacity(vals.len());
    let mut first: Option<BqValue> = None;
    for v in vals {
        if first.is_none() && !v.is_null() {
            first = Some(v.clone());
        }
        prefix.push(first.clone().unwrap_or(BqValue::Null));
    }
    prefix
}

fn prefix_sum(vals: &[BqValue]) -> BqResult<Vec<BqValue>> {
    if vals
        .iter()
        .all(|v| matches!(v, BqValue::Null | BqValue::Int64(_)))
    {
        let mut prefix = Vec::with_capacity(vals.len());
        let mut sum = 0_i128;
        let mut has_any = false;
        for v in vals {
            if let BqValue::Int64(n) = v {
                sum += i128::from(*n);
                has_any = true;
            }
            if has_any {
                let narrowed =
                    i64::try_from(sum).map_err(|_| BqError::semantic("INT64 overflow in SUM"))?;
                prefix.push(BqValue::Int64(narrowed));
            } else {
                prefix.push(BqValue::Null);
            }
        }
        return Ok(prefix);
    }
    let mut prefix = Vec::with_capacity(vals.len());
    let mut acc: Option<BqValue> = None;
    for v in vals {
        if !v.is_null() {
            acc = match acc {
                None => Some(v.clone()),
                Some(cur) => Some(eval_binary(BinaryOp::Add, cur, v.clone())?),
            };
        }
        prefix.push(acc.clone().unwrap_or(BqValue::Null));
    }
    Ok(prefix)
}

fn prefix_min_max(vals: &[BqValue], is_min: bool) -> BqResult<Vec<BqValue>> {
    let mut prefix = Vec::with_capacity(vals.len());
    let mut best: Option<BqValue> = None;
    let mut nan_val: Option<BqValue> = None;
    for v in vals {
        if !v.is_null() && nan_val.is_none() {
            if matches!(v, BqValue::Float64(f) if f.is_nan()) {
                nan_val = Some(v.clone());
            } else {
                best = match best {
                    None => Some(v.clone()),
                    Some(cur) => {
                        let ord = compare_values(v, &cur)?;
                        let take_new = if is_min {
                            ord == Some(Ordering::Less)
                        } else {
                            ord == Some(Ordering::Greater)
                        };
                        Some(if take_new { v.clone() } else { cur })
                    }
                };
            }
        }
        prefix.push(
            nan_val
                .as_ref()
                .or(best.as_ref())
                .cloned()
                .unwrap_or(BqValue::Null),
        );
    }
    Ok(prefix)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "AVG over INT64/FLOAT64 returns IEEE-754 FLOAT64 in GoogleSQL"
)]
fn prefix_avg(vals: &[BqValue]) -> Option<Vec<BqValue>> {
    let mut has_float = false;
    for v in vals {
        if let BqValue::Float64(_) = v {
            has_float = true;
        } else if !matches!(v, BqValue::Null | BqValue::Int64(_)) {
            return None;
        }
    }
    let mut prefix = Vec::with_capacity(vals.len());
    let mut int_sum = 0_i128;
    let mut float_sum = 0.0_f64;
    let mut count = 0_u64;
    for v in vals {
        if let BqValue::Int64(n) = v {
            if has_float {
                float_sum += *n as f64;
            } else {
                int_sum += i128::from(*n);
            }
            count += 1;
        } else if let BqValue::Float64(f) = v {
            float_sum += *f;
            count += 1;
        } else if !v.is_null() {
            return None;
        }
        let val = if count == 0 {
            BqValue::Null
        } else if has_float {
            BqValue::Float64(float_sum / (count as f64))
        } else {
            BqValue::Float64((int_sum as f64) / (count as f64))
        };
        prefix.push(val);
    }
    Some(prefix)
}
