use std::sync::Arc;

use crate::ast::{BinaryOp, Expr, Ident, JoinKind, TableFactor, TableWithJoins};
use crate::error::{BqError, BqResult};
use crate::executor::context::{ColMeta, EvalRow, ExecContext, RowBinding, RowSchema};
use crate::executor::evaluator::eval_expr;
use crate::types::{BqType, BqValue};

use super::governance::{unpack_null_struct_unnest, unpack_struct_unnest};
use super::type_infer::infer_expr_type;

pub(super) fn eval_wildcard_tables(
    tref: &crate::catalog::TableRef,
    prefix: &str,
    alias: Option<&str>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<EvalRow>> {
    let ds = ctx.catalog.get_dataset(&tref.project, &tref.dataset)?;
    let mut all_rows = Vec::new();
    for (tbl_name, meta) in &ds.tables {
        let Some(suffix) = tbl_name.strip_prefix(prefix) else {
            continue;
        };
        let concrete_ref = crate::catalog::TableRef::new(&tref.project, &tref.dataset, tbl_name);
        let qual_arc: Option<Arc<str>> = Some(Arc::from(alias.unwrap_or(tbl_name)));
        let mut metas: Vec<ColMeta> = meta
            .columns
            .iter()
            .map(|c| ColMeta {
                qualifier: qual_arc.clone(),
                name: Arc::from(c.name.as_str()),
                ty: c.ty.clone(),
                is_range_var: false,
            })
            .collect();
        metas.push(ColMeta {
            qualifier: qual_arc,
            name: Arc::from("_TABLE_SUFFIX"),
            ty: BqType::String,
            is_range_var: false,
        });
        let schema = RowSchema::from_cols(metas);
        let (_, chunks_iter) = ctx.storage.scan_chunks(&concrete_ref);
        for chunk_res in chunks_iter {
            let chunk = chunk_res?;
            for row in &chunk.rows {
                let mut vals = Vec::with_capacity(row.len() + 1);
                vals.extend_from_slice(row);
                vals.push(BqValue::String(suffix.to_owned()));
                all_rows.push(EvalRow::from_schema(Arc::clone(&schema), vals));
            }
        }
    }
    Ok(all_rows)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "UNNEST accepts Null or Array"
)]
pub(super) fn eval_unnest(
    expr: &Expr,
    alias: Option<&Ident>,
    with_offset: Option<&Option<Ident>>,
    corr_row: Option<&EvalRow>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<EvalRow>> {
    let empty_row = EvalRow::default();
    let row_ref = corr_row.unwrap_or(&empty_row);
    let val = eval_expr(expr, row_ref, ctx)?;
    let items = match val {
        BqValue::Null => Vec::new(),
        BqValue::Array(items) => items,
        other => {
            return Err(BqError::query(format!(
                "UNNEST expects an ARRAY argument, got {}",
                other.infer_type()?
            )))
        }
    };
    let elem_name: Arc<str> = Arc::from(alias.map_or("f0_", |a| a.value.as_str()));
    let qual_arc: Option<Arc<str>> = alias.map(|a| Arc::from(a.value.as_str()));
    let offset_arc: Option<Arc<str>> = with_offset
        .map(|opt_alias| Arc::from(opt_alias.as_ref().map_or("offset", |a| a.value.as_str())));
    let static_elem_ty = match infer_expr_type(expr, row_ref, ctx) {
        BqType::Array(inner) => Some(*inner),
        _ => None,
    };
    if let Some(ref elem_ty) = static_elem_ty {
        if !matches!(elem_ty, BqType::Struct(_) | BqType::UntypedNull)
            && !items.iter().any(|v| matches!(v, BqValue::Struct(_)))
        {
            return Ok(eval_scalar_unnest_fast(
                items,
                qual_arc,
                elem_name,
                elem_ty.clone(),
                offset_arc,
                alias.is_some(),
            ));
        }
    }
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.into_iter().enumerate() {
        let ty = item.infer_type()?;
        let (mut cols, pseudo) = match (&item, &static_elem_ty) {
            (BqValue::Struct(fields), _) => unpack_struct_unnest(fields, alias, &item, &ty),
            (BqValue::Null, Some(BqType::Struct(sf))) => unpack_null_struct_unnest(sf, alias),
            _ => (
                vec![RowBinding {
                    qualifier: qual_arc.clone(),
                    name: elem_name.clone(),
                    ty,
                    value: item,
                }],
                Vec::new(),
            ),
        };
        if let Some(ref offset_name) = offset_arc {
            let off_val = i64::try_from(idx).unwrap_or(i64::MAX);
            cols.push(RowBinding {
                qualifier: None,
                name: offset_name.clone(),
                ty: BqType::Int64,
                value: BqValue::Int64(off_val),
            });
        }
        let is_struct_elem = !pseudo.is_empty();
        let mut eval_row = EvalRow::with_pseudo(cols, pseudo);
        if let Some(a) = alias {
            eval_row.mark_unnest_range_var(&a.value, is_struct_elem);
        }
        out.push(eval_row);
    }
    Ok(out)
}

fn eval_scalar_unnest_fast(
    items: Vec<BqValue>,
    qualifier: Option<Arc<str>>,
    name: Arc<str>,
    ty: BqType,
    offset_name: Option<Arc<str>>,
    is_range_var: bool,
) -> Vec<EvalRow> {
    let mut metas = vec![ColMeta {
        qualifier,
        name,
        ty,
        is_range_var,
    }];
    if let Some(off_name) = offset_name {
        metas.push(ColMeta {
            qualifier: None,
            name: off_name,
            ty: BqType::Int64,
            is_range_var: false,
        });
    }
    let has_off = metas.len() == 2;
    let schema = RowSchema::from_cols(metas);
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.into_iter().enumerate() {
        let vals = if has_off {
            vec![item, BqValue::Int64(i64::try_from(idx).unwrap_or(i64::MAX))]
        } else {
            vec![item]
        };
        out.push(EvalRow::from_schema(Arc::clone(&schema), vals));
    }
    out
}

/// Zero-intermediate fast path for `FROM lhs, UNNEST(lhs.arr) AS alias [WITH OFFSET]`
/// when the array element type is a known non-struct scalar type.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "UNNEST accepts Null or Array"
)]
pub(super) fn try_eval_unnest_cross_direct(
    left_rows: &[EvalRow],
    factor: &TableFactor,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<Vec<EvalRow>>> {
    let TableFactor::Unnest {
        expr,
        alias,
        with_offset,
    } = factor
    else {
        return Ok(None);
    };
    let Some(first_left) = left_rows.first() else {
        return Ok(Some(Vec::new()));
    };
    if !left_rows
        .iter()
        .skip(1)
        .all(|r| Arc::ptr_eq(&r.schema, &first_left.schema))
    {
        return Ok(None);
    }
    let BqType::Array(elem_ty) = infer_expr_type(expr, first_left, ctx) else {
        return Ok(None);
    };
    if matches!(elem_ty.as_ref(), BqType::Struct(_) | BqType::UntypedNull) {
        return Ok(None);
    }
    let mut right_metas = vec![ColMeta {
        qualifier: alias.as_ref().map(|a| Arc::from(a.value.as_str())),
        name: Arc::from(alias.as_ref().map_or("f0_", |a| a.value.as_str())),
        ty: *elem_ty,
        is_range_var: alias.is_some(),
    }];
    let has_off = with_offset.is_some();
    if let Some(opt_alias) = with_offset {
        right_metas.push(ColMeta {
            qualifier: None,
            name: Arc::from(opt_alias.as_ref().map_or("offset", |a| a.value.as_str())),
            ty: BqType::Int64,
            is_range_var: false,
        });
    }
    let right_schema = RowSchema::from_cols(right_metas);
    let combined_schema = RowSchema::concat(&first_left.schema, &right_schema);
    let extra_cols = 1 + usize::from(has_off);
    let mut out = Vec::with_capacity(left_rows.len());
    for lrow in left_rows {
        let items = match eval_expr(expr, lrow, ctx)? {
            BqValue::Null => continue,
            BqValue::Array(items) => items,
            other => {
                return Err(BqError::query(format!(
                    "UNNEST expects an ARRAY argument, got {}",
                    other.infer_type()?
                )))
            }
        };
        for (idx, item) in items.into_iter().enumerate() {
            let mut vals = Vec::with_capacity(lrow.values.len() + extra_cols);
            vals.extend_from_slice(&lrow.values);
            vals.push(item);
            if has_off {
                vals.push(BqValue::Int64(i64::try_from(idx).unwrap_or(i64::MAX)));
            }
            out.push(EvalRow::from_schema_with_pseudo(
                Arc::clone(&combined_schema),
                vals,
                lrow.pseudo_values.clone(),
            ));
        }
    }
    Ok(Some(out))
}

/// Returns true if `FROM` joins after the first table factor allow error-safe filtering of
/// the first table before joining (no `RIGHT` or `FULL` outer joins).
pub(super) fn can_push_where_to_first_table(from: &[TableWithJoins]) -> bool {
    let Some(first) = from.first() else {
        return false;
    };
    if first.joins.is_empty() && from.len() == 1 {
        return false;
    }
    first
        .joins
        .iter()
        .all(|j| matches!(j.kind, JoinKind::Inner | JoinKind::Cross | JoinKind::Left))
        && from.iter().skip(1).all(|twj| {
            twj.joins
                .iter()
                .all(|j| matches!(j.kind, JoinKind::Inner | JoinKind::Cross | JoinKind::Left))
        })
}

/// Extracts top-level `AND` conjuncts that are guaranteed error-free and reference only
/// columns present on `first_schema`, returning `(pushable, remaining)`.
pub(super) fn split_pushable_where<'a>(
    pred: &'a Expr,
    first_schema: &EvalRow,
) -> (Vec<&'a Expr>, Vec<&'a Expr>) {
    let mut conjuncts = Vec::new();
    flatten_and(pred, &mut conjuncts);
    let mut pushable = Vec::new();
    let mut remaining = Vec::new();
    for c in conjuncts {
        if is_safe_single_table_pred(c, first_schema) {
            pushable.push(c);
        } else {
            remaining.push(c);
        }
    }
    (pushable, remaining)
}

fn flatten_and<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let Expr::Binary {
        left,
        op: BinaryOp::And,
        right,
    } = expr
    {
        flatten_and(left, out);
        flatten_and(right, out);
    } else if let Expr::Grouped(inner) = expr {
        flatten_and(inner, out);
    } else {
        out.push(expr);
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only provably error-free column/literal comparisons are eligible for pushdown"
)]
fn is_safe_single_table_pred(expr: &Expr, schema: &EvalRow) -> bool {
    match expr {
        Expr::Binary {
            left,
            op:
                BinaryOp::Eq
                | BinaryOp::Neq
                | BinaryOp::Lt
                | BinaryOp::Lte
                | BinaryOp::Gt
                | BinaryOp::Gte,
            right,
        } => {
            (is_col_path_in_schema(left, schema) && is_simple_literal(right))
                || (is_simple_literal(left) && is_col_path_in_schema(right, schema))
        }
        Expr::Is { expr: inner, .. } => is_col_path_in_schema(inner, schema),
        _ => false,
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only plain literals and unary +/- literals qualify as simple literals"
)]
fn is_simple_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) => true,
        Expr::Unary {
            op: crate::ast::UnaryOp::Minus | crate::ast::UnaryOp::Plus,
            expr: inner,
        } => matches!(inner.as_ref(), Expr::Literal(_)),
        _ => false,
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only explicitly table-qualified column paths are safe to push down before joins"
)]
fn is_col_path_in_schema(expr: &Expr, schema: &EvalRow) -> bool {
    // Only table-qualified references (`alias.col`) may be pushed down to the first table before
    // subsequent joins/UNNESTs are evaluated: an unqualified identifier could be shadowed by a
    // later UNNEST range variable or become ambiguous with a column from a later joined table.
    match expr {
        Expr::CompoundIdent(parts) => match parts.as_slice() {
            [first, second, ..] => schema
                .resolve_qualified(&first.value, &second.value)
                .is_some(),
            _ => false,
        },
        _ => false,
    }
}

/// Validates that no two range variables in the same `FROM` clause share an alias
/// (case-insensitive), matching `GoogleSQL`/`BigQuery` name-scoping rules.
pub(super) fn validate_unique_from_aliases(from: &[TableWithJoins]) -> BqResult<()> {
    let mut seen: Vec<String> = Vec::new();
    for twj in from {
        collect_twj_aliases(twj, &mut seen)?;
    }
    Ok(())
}

fn collect_twj_aliases(twj: &TableWithJoins, seen: &mut Vec<String>) -> BqResult<()> {
    collect_factor_aliases(&twj.relation, seen)?;
    for join in &twj.joins {
        collect_factor_aliases(&join.relation, seen)?;
    }
    Ok(())
}

fn collect_factor_aliases(factor: &TableFactor, seen: &mut Vec<String>) -> BqResult<()> {
    match factor {
        TableFactor::Table { name, alias, .. } => {
            if let Some(a) = alias {
                register_from_alias(&a.value, seen)?;
            } else {
                let is_corr_array_path = name.parts.len() >= 2
                    && name
                        .parts
                        .first()
                        .is_some_and(|p| seen.iter().any(|s| s.eq_ignore_ascii_case(&p.value)));
                if !is_corr_array_path {
                    if let Some(last) = name.parts.last() {
                        register_from_alias(&last.value, seen)?;
                    }
                }
            }
        }
        TableFactor::Derived { alias, .. }
        | TableFactor::TableFunction { alias, .. }
        | TableFactor::Pivot { alias, .. }
        | TableFactor::Unpivot { alias, .. } => {
            if let Some(a) = alias {
                register_from_alias(&a.value, seen)?;
            }
        }
        TableFactor::Unnest { .. } => {}
        TableFactor::TableSample { source, .. } => collect_factor_aliases(source, seen)?,
        TableFactor::NestedJoin(inner) => collect_twj_aliases(inner, seen)?,
    }
    Ok(())
}

fn register_from_alias(alias: &str, seen: &mut Vec<String>) -> BqResult<()> {
    if seen.iter().any(|s| s.eq_ignore_ascii_case(alias)) {
        return Err(BqError::query(format!(
            "Duplicate table alias {alias} in the same FROM clause"
        )));
    }
    seen.push(alias.to_owned());
    Ok(())
}

/// Validates that a pipe `|> JOIN` right-hand side does not duplicate any range-variable
/// alias already active on the pipe input schema.
pub(super) fn validate_pipe_join_alias(left_schema: &EvalRow, right: &TableFactor) -> BqResult<()> {
    let mut seen: Vec<String> = Vec::new();
    for col in &left_schema.schema.cols {
        if let Some(ref q) = col.qualifier {
            if !seen.iter().any(|s| s.eq_ignore_ascii_case(q)) {
                seen.push(q.as_ref().to_owned());
            }
        }
    }
    collect_factor_aliases(right, &mut seen)
}
