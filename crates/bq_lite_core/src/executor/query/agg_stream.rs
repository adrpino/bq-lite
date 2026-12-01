use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use crate::ast::{Expr, FunctionCall, GroupByClause, GroupByItem, Select, SelectItem};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowRef, RowSchema};
use crate::executor::evaluator::{compare_values, eval_expr_ref, values_distinct_eq};
use crate::executor::result::QueryResult;
use crate::storage::Row;
use crate::types::{BqType, BqValue};

use super::agg::expr_has_aggregate;
use super::agg_grouping::expr_eq_gb;
use super::chunk_source::{resolve_chunk_source, ChunkSource};
use super::exec_util::{expect_bool_predicate, hash_value_slice};
use super::from_unnest::validate_unique_from_aliases;
use super::project::{has_untyped_null, project_eval_rows};
use super::schema::infer_select_columns;
use super::type_infer::infer_expr_type;
use super::window_dedup::expr_idents_in_schema;

#[derive(Debug, Clone, Copy)]
enum AggKind {
    CountStar,
    Count,
    CountIf,
    SumInt,
    SumFloat,
    AvgFloat,
    Min,
    Max,
    AnyValue,
    LogicalAnd,
    LogicalOr,
    BitAnd,
    BitOr,
    BitXor,
}

enum ProjSlot<'a> {
    GroupKey(usize),
    Agg {
        kind: AggKind,
        arg: Option<&'a Expr>,
    },
}

enum AggState {
    Count(i64),
    SumInt {
        sum: i64,
        any: bool,
    },
    SumFloat {
        sum: f64,
        any: bool,
    },
    AvgFloat {
        sum: f64,
        count: u64,
    },
    MinMax {
        best: Option<BqValue>,
        nan: Option<BqValue>,
        is_min: bool,
    },
    AnyValue(Option<BqValue>),
    Logical {
        val: Option<bool>,
        is_and: bool,
    },
    Bitwise {
        val: Option<i64>,
        op: u8,
    },
}

impl AggState {
    const fn new(kind: AggKind) -> Self {
        match kind {
            AggKind::CountStar | AggKind::Count | AggKind::CountIf => Self::Count(0),
            AggKind::SumInt => Self::SumInt { sum: 0, any: false },
            AggKind::SumFloat => Self::SumFloat {
                sum: 0.0,
                any: false,
            },
            AggKind::AvgFloat => Self::AvgFloat { sum: 0.0, count: 0 },
            AggKind::Min => Self::MinMax {
                best: None,
                nan: None,
                is_min: true,
            },
            AggKind::Max => Self::MinMax {
                best: None,
                nan: None,
                is_min: false,
            },
            AggKind::AnyValue => Self::AnyValue(None),
            AggKind::LogicalAnd => Self::Logical {
                val: None,
                is_and: true,
            },
            AggKind::LogicalOr => Self::Logical {
                val: None,
                is_and: false,
            },
            AggKind::BitAnd => Self::Bitwise { val: None, op: 0 },
            AggKind::BitOr => Self::Bitwise { val: None, op: 1 },
            AggKind::BitXor => Self::Bitwise { val: None, op: 2 },
        }
    }

    fn update(&mut self, kind: AggKind, val: Option<BqValue>) -> BqResult<()> {
        match self {
            Self::Count(c) => update_count(c, kind, val),
            Self::SumInt { sum, any } => {
                if let Some(BqValue::Int64(n)) = val {
                    *sum = sum
                        .checked_add(n)
                        .ok_or_else(|| BqError::semantic("INT64 overflow in SUM"))?;
                    *any = true;
                }
            }
            Self::SumFloat { sum, any } => {
                if let Some(f) = val.as_ref().and_then(as_f64) {
                    *sum += f;
                    *any = true;
                }
            }
            Self::AvgFloat { sum, count } => {
                if let Some(f) = val.as_ref().and_then(as_f64) {
                    *sum += f;
                    *count += 1;
                }
            }
            Self::MinMax { best, nan, is_min } => update_min_max(best, nan, *is_min, val)?,
            Self::AnyValue(slot) => {
                if slot.is_none() {
                    if let Some(v) = val.filter(|v| !v.is_null()) {
                        *slot = Some(v);
                    }
                }
            }
            Self::Logical { val: slot, is_and } => {
                if let Some(BqValue::Bool(b)) = val {
                    *slot = Some(slot.map_or(b, |cur| if *is_and { cur && b } else { cur || b }));
                }
            }
            Self::Bitwise { val: slot, op } => {
                if let Some(BqValue::Int64(n)) = val {
                    let op_code = *op;
                    *slot = Some(slot.map_or(n, |cur| match op_code {
                        0 => cur & n,
                        1 => cur | n,
                        _ => cur ^ n,
                    }));
                }
            }
        }
        Ok(())
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "BigQuery AVG returns IEEE-754 FLOAT64 divided by row count"
    )]
    fn finalize(self) -> BqValue {
        match self {
            Self::Count(c) => BqValue::Int64(c),
            Self::SumInt { sum, any } => {
                if any {
                    BqValue::Int64(sum)
                } else {
                    BqValue::Null
                }
            }
            Self::SumFloat { sum, any } => {
                if any {
                    BqValue::Float64(sum)
                } else {
                    BqValue::Null
                }
            }
            Self::AvgFloat { sum, count } => {
                if count == 0 {
                    BqValue::Null
                } else {
                    BqValue::Float64(sum / (count as f64))
                }
            }
            Self::MinMax { best, nan, .. } => nan.or(best).unwrap_or(BqValue::Null),
            Self::AnyValue(v) => v.unwrap_or(BqValue::Null),
            Self::Logical { val, .. } => val.map_or(BqValue::Null, BqValue::Bool),
            Self::Bitwise { val, .. } => val.map_or(BqValue::Null, BqValue::Int64),
        }
    }
}

fn update_count(c: &mut i64, kind: AggKind, val: Option<BqValue>) {
    let inc = match kind {
        AggKind::CountStar => true,
        AggKind::Count => val.is_some_and(|v| !v.is_null()),
        AggKind::CountIf => matches!(val, Some(BqValue::Bool(true))),
        AggKind::SumInt
        | AggKind::SumFloat
        | AggKind::AvgFloat
        | AggKind::Min
        | AggKind::Max
        | AggKind::AnyValue
        | AggKind::LogicalAnd
        | AggKind::LogicalOr
        | AggKind::BitAnd
        | AggKind::BitOr
        | AggKind::BitXor => false,
    };
    if inc {
        *c += 1;
    }
}

fn update_min_max(
    best: &mut Option<BqValue>,
    nan: &mut Option<BqValue>,
    is_min: bool,
    val: Option<BqValue>,
) -> BqResult<()> {
    let Some(v) = val else {
        return Ok(());
    };
    if v.is_null() || nan.is_some() {
        return Ok(());
    }
    if matches!(v, BqValue::Float64(f) if f.is_nan()) {
        *nan = Some(v);
        return Ok(());
    }
    *best = match best.take() {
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
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "BigQuery AVG promotes INT64 to FLOAT64"
)]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only INT64 and FLOAT64 contribute to floating-point SUM/AVG accumulators"
)]
const fn as_f64(v: &BqValue) -> Option<f64> {
    match v {
        BqValue::Int64(n) => Some(*n as f64),
        BqValue::Float64(f) => Some(*f),
        _ => None,
    }
}

/// Streams a single concrete table or chunked CTE through a `SELECT DISTINCT` deduplicator
/// without materializing the full source table in RAM.
pub(super) fn try_stream_distinct_select(
    select: &Select,
    scan_limit: Option<usize>,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<QueryResult>> {
    if !select.distinct
        || select.as_kind.is_some()
        || select.qualify.is_some()
        || select.from.len() != 1
    {
        return Ok(None);
    }
    let Some(only_from) = select.from.first() else {
        return Ok(None);
    };
    if !only_from.joins.is_empty() || select_has_expr_star(select) {
        return Ok(None);
    }
    validate_unique_from_aliases(&select.from)?;
    let Some((source, schema)) = resolve_chunk_source(&only_from.relation, ctx)? else {
        return Ok(None);
    };
    let schema_row =
        EvalRow::from_schema(Arc::clone(&schema), vec![BqValue::Null; schema.cols.len()]);
    let columns = infer_select_columns(select, &schema_row, ctx);
    if columns.is_empty() || columns.iter().any(|c| has_untyped_null(&c.ty)) {
        return Ok(None);
    }
    for col in &columns {
        if matches!(col.ty, BqType::Array(_) | BqType::Json) {
            return Err(BqError::query(format!(
                "SELECT DISTINCT is not supported on expressions of type {}",
                col.ty
            )));
        }
    }
    let rows = collect_distinct_rows(select, &source, &schema, scan_limit, ctx)?;
    Ok(Some(QueryResult::new(columns, rows)))
}

fn select_has_expr_star(select: &Select) -> bool {
    select.projection.iter().any(|i| {
        matches!(
            i,
            SelectItem::Expr { expr, .. } if matches!(expr.as_ref(), Expr::ExprStar(_))
        )
    })
}

fn collect_distinct_rows(
    select: &Select,
    source: &ChunkSource,
    schema: &Arc<RowSchema>,
    scan_limit: Option<usize>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<Row>> {
    let has_wildcard = select
        .projection
        .iter()
        .any(|i| matches!(i, SelectItem::Wildcard { .. }));
    let mut rows: Vec<Row> = Vec::new();
    let mut index: HashMap<u64, Vec<usize>> = HashMap::new();

    source.for_each_row(ctx.storage, |raw_row| {
        if scan_limit.is_some_and(|cap| rows.len() >= cap) {
            return Ok(false);
        }
        let borrowed = RowRef::Borrowed {
            schema,
            values: raw_row.as_slice(),
            pseudo_values: &[],
        };
        if let Some(ref pred) = select.where_clause {
            if !expect_bool_predicate(&eval_expr_ref(pred, borrowed, ctx)?, "WHERE")? {
                return Ok(true);
            }
        }
        let proj_vals = project_borrowed_row(select, has_wildcard, schema, raw_row, borrowed, ctx)?;
        let h = hash_value_slice(&proj_vals);
        let cands = index.entry(h).or_default();
        let is_dup = cands.iter().any(|&ex_idx| {
            rows.get(ex_idx).is_some_and(|ex| {
                ex.len() == proj_vals.len()
                    && ex
                        .iter()
                        .zip(&proj_vals)
                        .all(|(a, b)| values_distinct_eq(a, b).unwrap_or(false))
            })
        });
        if !is_dup {
            let new_idx = rows.len();
            rows.push(proj_vals);
            cands.push(new_idx);
        }
        Ok(scan_limit.is_none_or(|cap| rows.len() < cap))
    })?;
    Ok(rows)
}

fn project_borrowed_row(
    select: &Select,
    has_wildcard: bool,
    schema: &Arc<RowSchema>,
    raw_row: &Row,
    borrowed: RowRef<'_>,
    ctx: &ExecContext<'_>,
) -> BqResult<Row> {
    if has_wildcard {
        let eval_row = EvalRow::from_schema(Arc::clone(schema), raw_row.clone());
        let mut p = project_eval_rows(select, &[eval_row], ctx)?;
        return Ok(p.pop().map_or_else(Vec::new, |r| r.values));
    }
    let mut vals = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        if let SelectItem::Expr { expr, .. } = item {
            vals.push(eval_expr_ref(expr, borrowed, ctx)?);
        }
    }
    Ok(vals)
}

/// Streams a single concrete table or chunked CTE straight into O(groups) aggregate accumulators
/// without loading all source rows into RAM.
pub(super) fn try_stream_grouped_select(
    select: &Select,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<QueryResult>> {
    if select.distinct
        || select.as_kind.is_some()
        || select.qualify.is_some()
        || select.having.is_some()
        || select.from.len() != 1
    {
        return Ok(None);
    }
    let Some(only_from) = select.from.first() else {
        return Ok(None);
    };
    if !only_from.joins.is_empty() {
        return Ok(None);
    }
    let Some(group_exprs) = extract_simple_group_exprs(select.group_by.as_ref()) else {
        return Ok(None);
    };
    validate_unique_from_aliases(&select.from)?;
    let Some((source, schema)) = resolve_chunk_source(&only_from.relation, ctx)? else {
        return Ok(None);
    };
    let schema_row =
        EvalRow::from_schema(Arc::clone(&schema), vec![BqValue::Null; schema.cols.len()]);
    if !group_exprs.iter().all(|e| {
        expr_idents_in_schema(e, &schema)
            && !expr_has_aggregate(e)
            && !matches!(
                infer_expr_type(e, &schema_row, ctx),
                BqType::Array(_) | BqType::Json | BqType::Geography | BqType::UntypedNull
            )
    }) {
        return Ok(None);
    }
    let Some(slots) = plan_proj_slots(select, &group_exprs, &schema, &schema_row, ctx) else {
        return Ok(None);
    };
    let columns = infer_select_columns(select, &schema_row, ctx);
    if columns.is_empty() || columns.iter().any(|c| has_untyped_null(&c.ty)) {
        return Ok(None);
    }
    if has_duplicate_col_name(&columns) {
        return Ok(None);
    }

    let rows = run_streaming_groups(select, &group_exprs, &slots, &source, &schema, ctx)?;
    Ok(Some(QueryResult::new(columns, rows)))
}

fn has_duplicate_col_name(cols: &[crate::executor::result::QueryColumn]) -> bool {
    for (i, a) in cols.iter().enumerate() {
        for b in cols.iter().skip(i + 1) {
            if a.name.eq_ignore_ascii_case(&b.name) {
                return true;
            }
        }
    }
    false
}

fn extract_simple_group_exprs(clause: Option<&GroupByClause>) -> Option<Vec<&Expr>> {
    match clause {
        None => Some(Vec::new()),
        Some(GroupByClause::All) => None,
        Some(GroupByClause::Items(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let GroupByItem::Expr(e) = item else {
                    return None;
                };
                out.push(e.as_ref());
            }
            Some(out)
        }
    }
}

fn plan_proj_slots<'a>(
    select: &'a Select,
    group_exprs: &[&'a Expr],
    schema: &RowSchema,
    schema_row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> Option<Vec<ProjSlot<'a>>> {
    let mut slots = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        let SelectItem::Expr { expr, .. } = item else {
            return None;
        };
        if let Some(g_idx) = group_exprs.iter().position(|ge| expr_eq_gb(ge, expr)) {
            slots.push(ProjSlot::GroupKey(g_idx));
            continue;
        }
        let Expr::Function(fc) = expr.as_ref() else {
            return None;
        };
        let (kind, arg) = classify_stream_agg(fc, schema, schema_row, ctx)?;
        slots.push(ProjSlot::Agg { kind, arg });
    }
    Some(slots)
}

fn is_plain_agg_call(fc: &FunctionCall) -> bool {
    fc.over.is_none()
        && !fc.distinct
        && !fc.safe_prefix
        && fc.having.is_none()
        && fc.order_by.is_empty()
        && fc.limit.is_none()
        && fc.null_handling.is_none()
}

fn map_unary_agg_kind(upper: &str, arg_ty: &BqType) -> Option<AggKind> {
    let orderable = !matches!(arg_ty, BqType::Array(_) | BqType::Struct(_) | BqType::Json);
    match (upper, arg_ty) {
        ("COUNTIF", BqType::Bool) => Some(AggKind::CountIf),
        ("SUM", BqType::Int64) => Some(AggKind::SumInt),
        ("SUM", BqType::Float64) => Some(AggKind::SumFloat),
        ("AVG", BqType::Int64 | BqType::Float64) => Some(AggKind::AvgFloat),
        ("MIN", _) if orderable => Some(AggKind::Min),
        ("MAX", _) if orderable => Some(AggKind::Max),
        ("ANY_VALUE", _) => Some(AggKind::AnyValue),
        ("LOGICAL_AND", BqType::Bool) => Some(AggKind::LogicalAnd),
        ("LOGICAL_OR", BqType::Bool) => Some(AggKind::LogicalOr),
        ("BIT_AND", BqType::Int64) => Some(AggKind::BitAnd),
        ("BIT_OR", BqType::Int64) => Some(AggKind::BitOr),
        ("BIT_XOR", BqType::Int64) => Some(AggKind::BitXor),
        _ => None,
    }
}

fn classify_stream_agg<'a>(
    fc: &'a FunctionCall,
    schema: &RowSchema,
    schema_row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> Option<(AggKind, Option<&'a Expr>)> {
    if !is_plain_agg_call(fc) {
        return None;
    }
    let [single] = fc.name.parts.as_slice() else {
        return None;
    };
    let upper = single.value.to_ascii_uppercase();
    if upper == "COUNT" {
        return match fc.args.as_slice() {
            [a] if matches!(a.expr, Expr::Star) => Some((AggKind::CountStar, None)),
            [a] if a.name.is_none()
                && !expr_has_aggregate(&a.expr)
                && expr_idents_in_schema(&a.expr, schema) =>
            {
                Some((AggKind::Count, Some(&a.expr)))
            }
            _ => None,
        };
    }
    let [arg] = fc.args.as_slice() else {
        return None;
    };
    if arg.name.is_some()
        || expr_has_aggregate(&arg.expr)
        || !expr_idents_in_schema(&arg.expr, schema)
    {
        return None;
    }
    let arg_ty = infer_expr_type(&arg.expr, schema_row, ctx);
    map_unary_agg_kind(&upper, &arg_ty).map(|k| (k, Some(&arg.expr)))
}

struct GroupBucket {
    keys: Vec<BqValue>,
    states: Vec<AggState>,
}

fn find_or_insert_group(
    groups: &mut Vec<GroupBucket>,
    index: &mut HashMap<u64, Vec<usize>>,
    gkeys: Vec<BqValue>,
    agg_specs: &[(AggKind, Option<&Expr>)],
) -> usize {
    let h = hash_value_slice(&gkeys);
    let cands = index.entry(h).or_default();
    let found = cands.iter().copied().find(|&idx| {
        groups.get(idx).is_some_and(|gb| {
            gb.keys.len() == gkeys.len()
                && gb
                    .keys
                    .iter()
                    .zip(&gkeys)
                    .all(|(a, b)| values_distinct_eq(a, b).unwrap_or(false))
        })
    });
    found.unwrap_or_else(|| {
        let idx = groups.len();
        let states = agg_specs.iter().map(|(k, _)| AggState::new(*k)).collect();
        groups.push(GroupBucket {
            keys: gkeys,
            states,
        });
        cands.push(idx);
        idx
    })
}

fn run_streaming_groups(
    select: &Select,
    group_exprs: &[&Expr],
    slots: &[ProjSlot<'_>],
    source: &ChunkSource,
    schema: &Arc<RowSchema>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<Row>> {
    let agg_specs: Vec<(AggKind, Option<&Expr>)> = slots
        .iter()
        .filter_map(|s| match *s {
            ProjSlot::Agg { kind, arg } => Some((kind, arg)),
            ProjSlot::GroupKey(_) => None,
        })
        .collect();
    let mut groups: Vec<GroupBucket> = Vec::new();
    let mut index: HashMap<u64, Vec<usize>> = HashMap::new();

    source.for_each_row(ctx.storage, |raw_row| {
        let borrowed = RowRef::Borrowed {
            schema,
            values: raw_row.as_slice(),
            pseudo_values: &[],
        };
        if let Some(ref pred) = select.where_clause {
            if !expect_bool_predicate(&eval_expr_ref(pred, borrowed, ctx)?, "WHERE")? {
                return Ok(true);
            }
        }
        let mut gkeys = Vec::with_capacity(group_exprs.len());
        for ge in group_exprs {
            let v = eval_expr_ref(ge, borrowed, ctx)?;
            if matches!(
                v,
                BqValue::Array(_) | BqValue::Json(_) | BqValue::Geography(_)
            ) {
                return Err(BqError::query(format!(
                    "Grouping by expressions of type {} is not allowed",
                    v.infer_type()?
                )));
            }
            gkeys.push(v);
        }
        let g_idx = find_or_insert_group(&mut groups, &mut index, gkeys, &agg_specs);
        if let Some(bucket) = groups.get_mut(g_idx) {
            for ((kind, arg_opt), state) in agg_specs.iter().zip(bucket.states.iter_mut()) {
                let val = match arg_opt {
                    Some(e) => Some(eval_expr_ref(e, borrowed, ctx)?),
                    None => None,
                };
                state.update(*kind, val)?;
            }
        }
        Ok(true)
    })?;

    if groups.is_empty() && group_exprs.is_empty() {
        let states = agg_specs.iter().map(|(k, _)| AggState::new(*k)).collect();
        groups.push(GroupBucket {
            keys: Vec::new(),
            states,
        });
    }
    Ok(finalize_group_rows(groups, slots))
}

fn finalize_group_rows(groups: Vec<GroupBucket>, slots: &[ProjSlot<'_>]) -> Vec<Row> {
    let mut out = Vec::with_capacity(groups.len());
    for bucket in groups {
        let mut agg_iter = bucket.states.into_iter();
        let mut row = Vec::with_capacity(slots.len());
        for slot in slots {
            match *slot {
                ProjSlot::GroupKey(k_idx) => {
                    row.push(bucket.keys.get(k_idx).cloned().unwrap_or(BqValue::Null));
                }
                ProjSlot::Agg { .. } => {
                    row.push(agg_iter.next().map_or(BqValue::Null, AggState::finalize));
                }
            }
        }
        out.push(row);
    }
    out
}
