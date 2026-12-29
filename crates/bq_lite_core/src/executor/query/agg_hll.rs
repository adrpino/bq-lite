//! `HLL_COUNT.*` and `APPROX_COUNT_DISTINCT`.

use crate::ast::{Expr, FunctionCall};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext};
use crate::executor::evaluator::eval_expr;
use crate::executor::hll::{count_hash, typed_hash, Sketch, DEFAULT_PRECISION};
use crate::types::BqValue;

use super::agg_builtins::dedup_values;
use super::agg_top::arg_expr;
use super::exec_util::RowSlice;

fn decode(name: &str, value: &BqValue) -> BqResult<Sketch> {
    let BqValue::Bytes(raw) = value else {
        return Err(BqError::query(format!(
            "No matching signature for aggregate function {name}"
        )));
    };
    // `BigQuery` always merges in two steps, and names the first one.
    let step = if name == "HLL_COUNT.MERGE" {
        "HLL_COUNT.MERGE_PARTIAL"
    } else {
        name
    };
    Sketch::from_bytes(raw)
        .ok_or_else(|| BqError::semantic(format!("Invalid or incompatible sketch in {step}")))
}

pub(in crate::executor) fn eval_hll_extract(sketch: &BqValue) -> BqResult<BqValue> {
    if sketch.is_null() {
        return Ok(BqValue::Int64(0));
    }
    decode("HLL_COUNT.EXTRACT", sketch).map(|sketch| BqValue::Int64(sketch.estimate()))
}

fn precision(call: &FunctionCall, ctx: &ExecContext<'_>) -> BqResult<u32> {
    let Some(arg) = call.args.get(1) else {
        return Ok(DEFAULT_PRECISION);
    };
    if let BqValue::Int64(bits @ 10..=24) = eval_expr(&arg.expr, &EvalRow::default(), ctx)? {
        return Ok(u32::try_from(bits).unwrap_or(DEFAULT_PRECISION));
    }
    Err(BqError::query(
        "Argument 2 to HLL_COUNT.INIT must be between 10 and 24",
    ))
}

fn init(
    name: &str,
    call: &FunctionCall,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let input = arg_expr(name, call, 0)?;
    let precision = precision(call, ctx)?;
    let mut value_type = None;
    let mut hashes = Vec::new();
    for row in rows.iter() {
        let value = eval_expr(input, row, ctx)?;
        if value.is_null() {
            continue;
        }
        let Some((ty, hash)) = typed_hash(&value) else {
            return Err(BqError::query(format!(
                "No matching signature for aggregate function {name}\n  Argument types: {}",
                value.infer_type()?
            )));
        };
        value_type = Some(ty);
        hashes.push(hash);
    }
    Ok(value_type.map_or(BqValue::Null, |ty| {
        BqValue::Bytes(Sketch::of_hashes(ty, precision, &hashes).to_bytes())
    }))
}

fn merge(
    name: &str,
    input: &Expr,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<Sketch>> {
    let mut merged: Option<Sketch> = None;
    for row in rows.iter() {
        let value = eval_expr(input, row, ctx)?;
        if value.is_null() {
            continue;
        }
        let sketch = decode(name, &value)?;
        let Some(sum) = &mut merged else {
            merged = Some(sketch);
            continue;
        };
        if !sum.merge(&sketch) {
            return Err(BqError::semantic(
                "HLL_COUNT.MERGE_PARTIAL failed to compute.",
            ));
        }
    }
    Ok(merged)
}

pub(super) fn eval_hll_agg(
    name: &str,
    call: &FunctionCall,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    if name == "HLL_COUNT.INIT" {
        return init(name, call, rows, ctx);
    }
    let merged = merge(name, arg_expr(name, call, 0)?, rows, ctx)?;
    Ok(if name == "HLL_COUNT.MERGE" {
        BqValue::Int64(merged.map_or(0, |sketch| sketch.estimate()))
    } else {
        merged.map_or(BqValue::Null, |sketch| BqValue::Bytes(sketch.to_bytes()))
    })
}

pub(super) fn eval_approx_count_distinct(
    call: &FunctionCall,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let [arg] = call.args.as_slice() else {
        return Err(BqError::query("APPROX_COUNT_DISTINCT expects 1 argument"));
    };
    let mut hashes = Vec::new();
    let mut others = Vec::new();
    for row in rows.iter() {
        let value = eval_expr(&arg.expr, row, ctx)?;
        if value.is_null() {
            continue;
        }
        match count_hash(&value) {
            Some(hash) => hashes.push(hash),
            None => others.push(value),
        }
    }
    if others.is_empty() {
        let sketch = Sketch::of_hashes(0, DEFAULT_PRECISION, &hashes);
        return Ok(BqValue::Int64(sketch.estimate()));
    }
    dedup_values(&mut others)?;
    Ok(BqValue::Int64(
        i64::try_from(others.len()).unwrap_or(i64::MAX),
    ))
}
