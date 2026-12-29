use std::cmp::Ordering;
use std::collections::HashMap;

use crate::ast::{Expr, FunctionCall, HavingKind};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowRef};
use crate::executor::evaluator::{compare_values, eval_expr, values_distinct_eq};
use crate::types::{BqType, BqValue};

use super::agg_approx::{
    eval_any_value, eval_approx_quantiles, eval_array_concat_agg, eval_avg, eval_bitwise_bytes_agg,
    eval_bivariate_stat_agg, eval_stat_agg, sum_collected_values, try_stream_sum,
    BivariateStatKind,
};
use super::agg_array::{build_array_agg_spec, ArrayAggAcc};
use super::agg_hll::{eval_approx_count_distinct, eval_hll_agg};
use super::agg_top::{eval_approx_top, eval_extreme_by, TieOrder};
use super::exec_util::{hash_single_value, RowSlice};
use super::sort::sort_with_order_keys;

const AGGREGATE_FUNCTIONS: &[&str] = &[
    "ANY_VALUE",
    "APPROX_COUNT_DISTINCT",
    "APPROX_QUANTILES",
    "APPROX_TOP_COUNT",
    "APPROX_TOP_SUM",
    "ARRAY_AGG",
    "ARRAY_CONCAT_AGG",
    "AVG",
    "BIT_AND",
    "BIT_OR",
    "BIT_XOR",
    "CORR",
    "COUNT",
    "COUNTIF",
    "COVAR_POP",
    "COVAR_SAMP",
    "HLL_COUNT.INIT",
    "HLL_COUNT.MERGE",
    "HLL_COUNT.MERGE_PARTIAL",
    "LOGICAL_AND",
    "LOGICAL_OR",
    "MAX",
    "MAX_BY",
    "MIN",
    "MIN_BY",
    "STDDEV",
    "STDDEV_POP",
    "STDDEV_SAMP",
    "STRING_AGG",
    "SUM",
    "VAR_POP",
    "VAR_SAMP",
    "VARIANCE",
];

#[must_use]
pub(super) fn is_aggregate_name(name: &str) -> bool {
    let mut buf = [0_u8; 32];
    if name.len() <= buf.len() && name.is_ascii() {
        for (dst, src) in buf.iter_mut().zip(name.as_bytes()) {
            *dst = src.to_ascii_uppercase();
        }
        if let Ok(upper) = std::str::from_utf8(buf.get(..name.len()).unwrap_or(&[])) {
            return AGGREGATE_FUNCTIONS.contains(&upper);
        }
    }
    let upper = name.to_ascii_uppercase();
    AGGREGATE_FUNCTIONS.contains(&upper.as_str())
}

fn reject_collated_approx(
    upper: &str,
    call: &FunctionCall,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<()> {
    let Some(arg) = call.args.first() else {
        return Ok(());
    };
    let sample = rows.first().cloned().unwrap_or_default();
    if super::type_infer::infer_expr_type(&arg.expr, &sample, ctx) != BqType::StringCi {
        return Ok(());
    }
    Err(if upper == "APPROX_COUNT_DISTINCT" {
        crate::executor::scalar::collation_not_supported("approx_count_distinct")
    } else {
        crate::executor::evaluator::error_at(
            &Expr::Function(Box::new(call.clone())),
            crate::executor::scalar::collation_not_allowed(),
        )
    })
}

pub(super) fn eval_aggregate_call(
    call: &FunctionCall,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let filtered_storage;
    let rows = if let Some((having_kind, ref having_expr)) = call.having {
        filtered_storage = filter_rows_by_having(rows, having_kind, having_expr, ctx)?;
        RowSlice::Owned(filtered_storage.as_slice())
    } else {
        rows
    };
    let mut stack_buf = [0_u8; 32];
    let owned_upper;
    let upper: &str = match call.name.parts.as_slice() {
        [single] if single.value.len() <= stack_buf.len() && single.value.is_ascii() => {
            for (d, b) in stack_buf.iter_mut().zip(single.value.as_bytes()) {
                *d = b.to_ascii_uppercase();
            }
            std::str::from_utf8(stack_buf.get(..single.value.len()).unwrap_or(&[])).unwrap_or("")
        }
        _ => {
            owned_upper = call.name.normalized_parts().join(".").to_ascii_uppercase();
            owned_upper.as_str()
        }
    };
    if upper.starts_with("APPROX_") {
        reject_collated_approx(upper, call, rows, ctx)?;
    }
    match upper {
        "COUNT" => eval_count(call, rows, ctx),
        "COUNTIF" => eval_countif(call, rows, ctx),
        "SUM" => eval_sum(call, rows, ctx),
        "AVG" => eval_avg(call, rows, ctx),
        "MIN" => eval_min_max(call, rows, ctx, true),
        "MAX" => eval_min_max(call, rows, ctx, false),
        "MAX_BY" | "MIN_BY" => eval_extreme_by(upper, call, rows, ctx),
        "APPROX_TOP_COUNT" | "APPROX_TOP_SUM" => {
            eval_approx_top(upper, call, rows, ctx, TieOrder::FirstSeen)
        }
        "HLL_COUNT.INIT" | "HLL_COUNT.MERGE" | "HLL_COUNT.MERGE_PARTIAL" => {
            eval_hll_agg(upper, call, rows, ctx)
        }
        "ANY_VALUE" => eval_any_value(call, rows, ctx),
        "APPROX_COUNT_DISTINCT" => eval_approx_count_distinct(call, rows, ctx),
        "APPROX_QUANTILES" => eval_approx_quantiles(call, rows, ctx),
        "ARRAY_AGG" => eval_array_agg(call, rows, ctx),
        "ARRAY_CONCAT_AGG" => eval_array_concat_agg(call, rows, ctx),
        "STRING_AGG" => eval_string_agg(call, rows, ctx),
        "LOGICAL_AND" => eval_logical(call, rows, ctx, true),
        "LOGICAL_OR" => eval_logical(call, rows, ctx, false),
        "BIT_AND" | "BIT_OR" | "BIT_XOR" => eval_bitwise_agg(upper, call, rows, ctx),
        "STDDEV" | "STDDEV_SAMP" => eval_stat_agg(call, rows, ctx, true, false),
        "STDDEV_POP" => eval_stat_agg(call, rows, ctx, true, true),
        "VARIANCE" | "VAR_SAMP" => eval_stat_agg(call, rows, ctx, false, false),
        "VAR_POP" => eval_stat_agg(call, rows, ctx, false, true),
        "COVAR_POP" => {
            if call.distinct {
                return Err(BqError::query(
                    "DISTINCT is not allowed for function COVAR_POP",
                ));
            }
            eval_bivariate_stat_agg(call, rows, ctx, BivariateStatKind::CovarPop)
        }
        "COVAR_SAMP" => {
            if call.distinct {
                return Err(BqError::query(
                    "DISTINCT is not allowed for function COVAR_SAMP",
                ));
            }
            eval_bivariate_stat_agg(call, rows, ctx, BivariateStatKind::CovarSamp)
        }
        "CORR" => {
            if call.distinct {
                return Err(BqError::query("DISTINCT is not allowed for function CORR"));
            }
            eval_bivariate_stat_agg(call, rows, ctx, BivariateStatKind::Corr)
        }
        _ => Err(BqError::unimplemented(format!(
            "Aggregate function '{upper}' is not implemented"
        ))),
    }
}

pub(super) fn collect_arg_values(
    call: &FunctionCall,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<BqValue>> {
    let arg = call
        .args
        .first()
        .ok_or_else(|| BqError::query("Aggregate expects at least 1 argument"))?;
    let mut vals = Vec::with_capacity(rows.len());
    for row in rows.iter() {
        let v = eval_expr(&arg.expr, row, ctx)?;
        if !v.is_null() {
            vals.push(v);
        }
    }
    if call.distinct {
        dedup_values(&mut vals)?;
    }
    Ok(vals)
}

pub(super) fn dedup_values(vals: &mut Vec<BqValue>) -> BqResult<()> {
    let mut out: Vec<BqValue> = Vec::with_capacity(vals.len());
    let mut index: HashMap<u64, Vec<usize>> = HashMap::with_capacity(vals.len());
    for v in vals.drain(..) {
        let h = hash_single_value(&v);
        let bucket = index.entry(h).or_default();
        let mut seen = false;
        for &idx in bucket.iter() {
            if let Some(existing) = out.get(idx) {
                if values_distinct_eq(existing, &v)? {
                    seen = true;
                    break;
                }
            }
        }
        if !seen {
            let new_idx = out.len();
            out.push(v);
            bucket.push(new_idx);
        }
    }
    *vals = out;
    Ok(())
}

fn eval_count(call: &FunctionCall, rows: RowSlice<'_>, ctx: &ExecContext<'_>) -> BqResult<BqValue> {
    if call.args.len() != 1 {
        return Err(BqError::query("COUNT requires exactly 1 argument"));
    }
    if call.null_handling.is_some() {
        return Err(BqError::query(
            "IGNORE NULLS and RESPECT NULLS are not allowed for aggregate function COUNT",
        ));
    }
    let Some(arg) = call.args.first() else {
        return Err(BqError::query("COUNT requires 1 argument"));
    };
    if matches!(arg.expr, Expr::Star) {
        return Ok(BqValue::Int64(
            i64::try_from(rows.len()).unwrap_or(i64::MAX),
        ));
    }
    if !call.distinct {
        let mut count = 0_i64;
        for row in rows.iter() {
            if !eval_expr(&arg.expr, row, ctx)?.is_null() {
                count += 1;
            }
        }
        return Ok(BqValue::Int64(count));
    }
    let vals = collect_arg_values(call, rows, ctx)?;
    if vals.iter().any(|v| matches!(v, BqValue::Array(_))) {
        return Err(BqError::query(
            "Aggregate functions with DISTINCT cannot be used with arguments of type ARRAY",
        ));
    }
    Ok(BqValue::Int64(
        i64::try_from(vals.len()).unwrap_or(i64::MAX),
    ))
}

fn eval_countif(
    call: &FunctionCall,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let arg = call
        .args
        .first()
        .ok_or_else(|| BqError::query("COUNTIF requires 1 argument"))?;
    let mut count = 0_i64;
    for row in rows.iter() {
        if matches!(eval_expr(&arg.expr, row, ctx)?, BqValue::Bool(true)) {
            if call.distinct {
                return Ok(BqValue::Int64(1));
            }
            count += 1;
        }
    }
    Ok(BqValue::Int64(count))
}

fn eval_sum(call: &FunctionCall, rows: RowSlice<'_>, ctx: &ExecContext<'_>) -> BqResult<BqValue> {
    if !call.distinct {
        if let Some(streamed) = try_stream_sum(call, rows, ctx)? {
            return Ok(streamed);
        }
    }
    let vals = collect_arg_values(call, rows, ctx)?;
    match sum_collected_values(vals) {
        Ok(v) => Ok(v),
        Err(e) if call.safe_prefix && e.is_safe_suppressible() => Ok(BqValue::Null),
        Err(e) => Err(e),
    }
}

fn eval_min_max(
    call: &FunctionCall,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
    is_min: bool,
) -> BqResult<BqValue> {
    let arg = call
        .args
        .first()
        .ok_or_else(|| BqError::query("Aggregate expects at least 1 argument"))?;
    let mut best: Option<BqValue> = None;
    let mut nan_val: Option<BqValue> = None;
    for row in rows.iter() {
        let v = eval_expr(&arg.expr, row, ctx)?;
        if v.is_null() {
            continue;
        }
        if nan_val.is_some() {
            continue;
        }
        super::key_types::check_min_max_arg(&v, is_min)?;
        if matches!(v, BqValue::Float64(f) if f.is_nan()) {
            nan_val = Some(v);
            continue;
        }
        best = match best {
            None => Some(v),
            Some(cur) => {
                let ord = compare_values(&v, &cur)?;
                let take_new = if is_min {
                    ord == Some(Ordering::Less)
                } else {
                    ord == Some(Ordering::Greater)
                };
                Some(if take_new { v } else { cur })
            }
        };
    }
    Ok(nan_val.or(best).unwrap_or(BqValue::Null))
}

fn filter_rows_by_having(
    rows: RowSlice<'_>,
    kind: HavingKind,
    having_expr: &Expr,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<EvalRow>> {
    let mut best_key: Option<BqValue> = None;
    let mut winners: Vec<EvalRow> = Vec::new();
    for row in rows.iter() {
        let key = eval_expr(having_expr, row, ctx)?;
        if key.is_null() {
            continue;
        }
        if matches!(
            key,
            BqValue::Array(_) | BqValue::Json(_) | BqValue::Geography(_) | BqValue::Struct(_)
        ) {
            return Err(BqError::query(format!(
                "HAVING modifier does not support expressions of type {}",
                key.infer_type()?
            )));
        }
        if matches!(key, BqValue::Float64(f) if f.is_nan()) {
            return Ok(Vec::new());
        }
        match &best_key {
            None => {
                best_key = Some(key);
                winners.clear();
                winners.push(row.clone());
            }
            Some(cur) => {
                let ord = compare_values(&key, cur)?;
                let is_better = match kind {
                    HavingKind::Max => ord == Some(Ordering::Greater),
                    HavingKind::Min => ord == Some(Ordering::Less),
                };
                if is_better {
                    best_key = Some(key);
                    winners.clear();
                    winners.push(row.clone());
                } else if ord == Some(Ordering::Equal) {
                    winners.push(row.clone());
                }
            }
        }
    }
    Ok(winners)
}

fn eval_array_agg(
    call: &FunctionCall,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let empty_row = EvalRow::default();
    let sample = rows.first().unwrap_or(&empty_row);
    let spec = build_array_agg_spec(call, sample, ctx)?;
    let mut acc = ArrayAggAcc::new(&spec);
    for row in rows.iter() {
        acc.push_row(&spec, RowRef::Single(row), ctx)?;
    }
    acc.finalize(&spec)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "STRING_AGG elements must be STRING or BYTES"
)]
fn join_string_or_bytes(vals: Vec<BqValue>, delim: Option<BqValue>) -> BqResult<BqValue> {
    if matches!(vals.first(), Some(BqValue::Bytes(_))) {
        let sep = match delim {
            None => b",".to_vec(),
            Some(BqValue::Bytes(b)) => b,
            _ => return Err(BqError::query("STRING_AGG delimiter must be BYTES")),
        };
        let mut out = Vec::new();
        for (i, v) in vals.into_iter().enumerate() {
            let BqValue::Bytes(b) = v else {
                return Err(BqError::query("STRING_AGG expects BYTES"));
            };
            if i > 0 {
                out.extend_from_slice(&sep);
            }
            out.extend_from_slice(&b);
        }
        return Ok(BqValue::Bytes(out));
    }
    let has_collation = matches!(vals.first(), Some(BqValue::StringCi(_)));
    let sep = match delim {
        None => ",".to_owned(),
        Some(BqValue::String(s) | BqValue::StringCi(s)) => s,
        _ => return Err(BqError::query("STRING_AGG delimiter must be STRING")),
    };
    let joined = vals
        .into_iter()
        .map(|v| match v {
            BqValue::String(s) | BqValue::StringCi(s) => Ok(s),
            other => Err(BqError::query(format!(
                "STRING_AGG expects STRING, got {}",
                other.infer_type()?
            ))),
        })
        .collect::<BqResult<Vec<_>>>()?
        .join(&sep);
    let joined = BqValue::String(joined);
    Ok(if has_collation {
        joined.with_und_ci()
    } else {
        joined
    })
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "STRING_AGG delimiter must be STRING, BYTES, or NULL"
)]
fn eval_string_agg(
    call: &FunctionCall,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let arg = call
        .args
        .first()
        .ok_or_else(|| BqError::query("STRING_AGG requires 1 or 2 arguments"))?;
    let delim = match call.args.get(1) {
        Some(d) => match eval_expr(&d.expr, &EvalRow::default(), ctx)? {
            BqValue::Null => {
                if call.safe_prefix {
                    return Ok(BqValue::Null);
                }
                return Err(BqError::semantic(
                    "Argument 2 to STRING_AGG must be non-NULL",
                ));
            }
            v @ (BqValue::String(_) | BqValue::StringCi(_) | BqValue::Bytes(_)) => Some(v),
            _ => {
                return Err(BqError::query(
                    "STRING_AGG delimiter must be STRING or BYTES",
                ))
            }
        },
        None => None,
    };
    let mut items = Vec::new();
    for row in rows.iter() {
        let val = eval_expr(&arg.expr, row, ctx)?;
        if val.is_null() {
            continue;
        }
        let keys = call
            .order_by
            .iter()
            .map(|ob| eval_expr(&ob.expr, row, ctx))
            .collect::<BqResult<Vec<_>>>()?;
        items.push((val, keys));
    }
    if !call.order_by.is_empty() {
        sort_with_order_keys(&mut items, &call.order_by)?;
    }
    let mut strs: Vec<BqValue> = items.into_iter().map(|(v, _)| v).collect();
    if call.distinct {
        dedup_values(&mut strs)?;
    }
    if strs.is_empty() {
        return Ok(BqValue::Null);
    }
    join_string_or_bytes(strs, delim)
}

fn eval_logical(
    call: &FunctionCall,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
    is_and: bool,
) -> BqResult<BqValue> {
    let vals = collect_arg_values(call, rows, ctx)?;
    if vals.is_empty() {
        return Ok(BqValue::Null);
    }
    let mut acc = is_and;
    for v in vals {
        let BqValue::Bool(b) = v else {
            return Err(BqError::query("LOGICAL_AND/OR expects BOOL"));
        };
        acc = if is_and { acc && b } else { acc || b };
    }
    Ok(BqValue::Bool(acc))
}

fn eval_bitwise_agg(
    name: &str,
    call: &FunctionCall,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let vals = collect_arg_values(call, rows, ctx)?;
    if vals.is_empty() {
        return Ok(BqValue::Null);
    }
    if matches!(vals.first(), Some(BqValue::Bytes(_))) {
        return eval_bitwise_bytes_agg(name, vals);
    }
    let mut ints = Vec::with_capacity(vals.len());
    for v in vals {
        let BqValue::Int64(n) = v else {
            return Err(BqError::query(format!("{name} expects INT64")));
        };
        ints.push(n);
    }
    let first = ints.first().copied().unwrap_or(0);
    let acc = ints.into_iter().skip(1).fold(first, |a, b| match name {
        "BIT_AND" => a & b,
        "BIT_OR" => a | b,
        _ => a ^ b,
    });
    Ok(BqValue::Int64(acc))
}
