//! `MAX_BY`, `MIN_BY`, `APPROX_TOP_COUNT`, `APPROX_TOP_SUM` and `HLL_COUNT.*`.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};

use crate::ast::FunctionCall;
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext};
use crate::executor::evaluator::{compare_values, eval_expr, values_distinct_eq};
use crate::types::{BqStructFieldValue, BqValue};

use super::agg_approx::sum_collected_values;
use super::exec_util::{hash_single_value, RowSlice};

fn arg_expr<'a>(
    name: &str,
    call: &'a FunctionCall,
    position: usize,
) -> BqResult<&'a crate::ast::Expr> {
    call.args.get(position).map(|a| &a.expr).ok_or_else(|| {
        BqError::query(format!(
            "No matching signature for aggregate function {name}"
        ))
    })
}

/// The value of the first argument in the row where the second one is largest or smallest.
pub(super) fn eval_extreme_by(
    name: &str,
    call: &FunctionCall,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let (value, key) = (arg_expr(name, call, 0)?, arg_expr(name, call, 1)?);
    let wanted = if name == "MAX_BY" {
        Ordering::Greater
    } else {
        Ordering::Less
    };
    let mut best: Option<(BqValue, &EvalRow)> = None;
    for row in rows.iter() {
        let candidate = eval_expr(key, row, ctx)?;
        if candidate.is_null() {
            continue;
        }
        let better = match &best {
            None => true,
            Some((current, _)) => compare_values(&candidate, current)? == Some(wanted),
        };
        if better {
            best = Some((candidate, row));
        }
    }
    best.map_or(Ok(BqValue::Null), |(_, row)| eval_expr(value, row, ctx))
}

/// Distinct values with their weights, in the order they first appear.
struct Weighted {
    value: BqValue,
    count: i64,
    /// Only for `APPROX_TOP_SUM`.
    weights: Vec<BqValue>,
}

/// Order of values with the same count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TieOrder {
    /// With `GROUP BY`, and for `APPROX_TOP_SUM`.
    FirstSeen,
    /// Highest value first and NULL last: `APPROX_TOP_COUNT` over the whole table.
    HighestValue,
}

pub(super) fn eval_approx_top(
    name: &str,
    call: &FunctionCall,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
    ties: TieOrder,
) -> BqResult<BqValue> {
    let by_sum = name == "APPROX_TOP_SUM";
    let value_expr = arg_expr(name, call, 0)?;
    let limit_position = if by_sum { 2 } else { 1 };
    let limit_expr = arg_expr(name, call, limit_position)?;
    let BqValue::Int64(limit) = eval_expr(limit_expr, &EvalRow::default(), ctx)? else {
        return Err(BqError::query(format!(
            "Argument {} to {name} must be non-NULL",
            limit_position + 1
        )));
    };
    if limit < 1 {
        return Err(BqError::query(format!(
            "Argument {} to {name} must be at least 1",
            limit_position + 1
        )));
    }
    let mut groups: Vec<Weighted> = Vec::new();
    let mut index: HashMap<u64, Vec<usize>> = HashMap::new();
    for row in rows.iter() {
        let value = eval_expr(value_expr, row, ctx)?;
        if matches!(value, BqValue::StringCi(_)) {
            return Err(crate::executor::evaluator::error_at(
                &crate::ast::Expr::Function(Box::new(call.clone())),
                crate::executor::scalar::collation_not_allowed(),
            ));
        }
        let weight = if by_sum {
            eval_expr(arg_expr(name, call, 1)?, row, ctx)?
        } else {
            BqValue::Null
        };
        let slots = index.entry(hash_single_value(&value)).or_default();
        let mut found = None;
        for &slot in slots.iter() {
            if let Some(group) = groups.get(slot) {
                if values_distinct_eq(&group.value, &value)? {
                    found = Some(slot);
                    break;
                }
            }
        }
        let slot = found.unwrap_or_else(|| {
            slots.push(groups.len());
            groups.push(Weighted {
                value,
                count: 0,
                weights: Vec::new(),
            });
            groups.len() - 1
        });
        if let Some(group) = groups.get_mut(slot) {
            group.count += 1;
            if !weight.is_null() {
                group.weights.push(weight);
            }
        }
    }
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    top_groups(groups, limit, by_sum, ties)
}

/// Highest value first and NULL last.
fn compare_descending(a: &BqValue, b: &BqValue, failed: &mut Option<Box<BqError>>) -> Ordering {
    if let (BqValue::Int64(a), BqValue::Int64(b)) = (a, b) {
        return b.cmp(a);
    }
    if let (BqValue::String(a), BqValue::String(b)) = (a, b) {
        return b.cmp(a);
    }
    match (a.is_null(), b.is_null()) {
        (false, false) => compare_values(b, a)
            .unwrap_or_else(|e| {
                *failed = Some(e);
                None
            })
            .unwrap_or(Ordering::Equal),
        (a_null, b_null) => a_null.cmp(&b_null),
    }
}

fn top_groups(
    groups: Vec<Weighted>,
    limit: usize,
    by_sum: bool,
    ties: TieOrder,
) -> BqResult<BqValue> {
    let mut totals = groups
        .into_iter()
        .enumerate()
        .map(|(seen, g)| {
            let total = if by_sum {
                sum_collected_values(g.weights)?
            } else {
                BqValue::Int64(g.count)
            };
            Ok((g.value, total, seen))
        })
        .collect::<BqResult<Vec<_>>>()?;
    let mut failed = None;
    let mut order = |a: &(BqValue, BqValue, usize), b: &(BqValue, BqValue, usize)| {
        compare_descending(&a.1, &b.1, &mut failed)
            .then_with(|| match ties {
                TieOrder::FirstSeen => Ordering::Equal,
                TieOrder::HighestValue => compare_descending(&a.0, &b.0, &mut failed),
            })
            .then(a.2.cmp(&b.2))
    };
    if limit < totals.len() {
        totals.select_nth_unstable_by(limit, &mut order);
        totals.truncate(limit);
    }
    totals.sort_unstable_by(&mut order);
    if let Some(e) = failed {
        return Err(e);
    }
    let total_name = if by_sum { "sum" } else { "count" };
    let field = |name: &str, value| BqStructFieldValue {
        name: Some(name.to_owned()),
        value,
    };
    Ok(BqValue::Array(
        totals
            .into_iter()
            .map(|(value, total, _)| {
                BqValue::Struct(vec![field("value", value), field(total_name, total)])
            })
            .collect(),
    ))
}

const SKETCH_HEADER: &[u8] = b"bqlite-hll1";
const HASH_LEN: usize = 8;

/// A sketch holds the sorted hashes of the distinct values. Its bytes are not the ones `BigQuery`
/// writes, so sketches cannot be exchanged between the two.
fn encode_sketch(hashes: &BTreeSet<[u8; HASH_LEN]>) -> BqValue {
    let mut out = SKETCH_HEADER.to_vec();
    for hash in hashes {
        out.extend_from_slice(hash);
    }
    BqValue::Bytes(out)
}

fn decode_sketch(name: &str, sketch: &BqValue) -> BqResult<BTreeSet<[u8; HASH_LEN]>> {
    let invalid = || BqError::semantic(format!("Invalid or incompatible sketch in {name}"));
    let BqValue::Bytes(raw) = sketch else {
        return Err(BqError::query(format!(
            "No matching signature for aggregate function {name}"
        )));
    };
    let body = raw.strip_prefix(SKETCH_HEADER).ok_or_else(invalid)?;
    if body.len() % HASH_LEN != 0 {
        return Err(invalid());
    }
    body.chunks_exact(HASH_LEN)
        .map(|chunk| <[u8; HASH_LEN]>::try_from(chunk).map_err(|_| invalid()))
        .collect()
}

fn sketch_size(hashes: &BTreeSet<[u8; HASH_LEN]>) -> BqValue {
    BqValue::Int64(i64::try_from(hashes.len()).unwrap_or(i64::MAX))
}

pub(in crate::executor) fn eval_hll_extract(sketch: &BqValue) -> BqResult<BqValue> {
    if sketch.is_null() {
        return Ok(BqValue::Int64(0));
    }
    decode_sketch("HLL_COUNT.EXTRACT", sketch).map(|hashes| sketch_size(&hashes))
}

pub(super) fn eval_hll_agg(
    name: &str,
    call: &FunctionCall,
    rows: RowSlice<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<BqValue> {
    let input = arg_expr(name, call, 0)?;
    let is_init = name == "HLL_COUNT.INIT";
    if let Some(precision) = call.args.get(1).filter(|_| is_init) {
        let value = eval_expr(&precision.expr, &EvalRow::default(), ctx)?;
        if !matches!(value, BqValue::Int64(10..=24)) {
            return Err(BqError::query(
                "Argument 2 to HLL_COUNT.INIT must be between 10 and 24",
            ));
        }
    }
    let mut hashes = BTreeSet::new();
    let mut seen = false;
    for row in rows.iter() {
        let value = eval_expr(input, row, ctx)?;
        if value.is_null() {
            continue;
        }
        seen = true;
        if !is_init {
            hashes.append(&mut decode_sketch(name, &value)?);
        } else if matches!(
            value,
            BqValue::Int64(_)
                | BqValue::Numeric(_)
                | BqValue::BigNumeric(_)
                | BqValue::String(_)
                | BqValue::StringCi(_)
                | BqValue::Bytes(_)
        ) {
            hashes.insert(stable_hash(&value));
        } else {
            return Err(BqError::query(format!(
                "No matching signature for aggregate function {name}\n  Argument types: {}",
                value.infer_type()?
            )));
        }
    }
    Ok(match name {
        "HLL_COUNT.MERGE" => sketch_size(&hashes),
        _ if seen => encode_sketch(&hashes),
        _ => BqValue::Null,
    })
}

/// Sketches can be stored, so the hash must not change between runs.
fn stable_hash(value: &BqValue) -> [u8; HASH_LEN] {
    use sha2::{Digest, Sha256};
    let digest = if let BqValue::Bytes(raw) = value {
        Sha256::digest(raw)
    } else {
        Sha256::digest(value.to_string().as_bytes())
    };
    let mut out = [0; HASH_LEN];
    for (slot, byte) in out.iter_mut().zip(digest.iter()) {
        *slot = *byte;
    }
    out
}
