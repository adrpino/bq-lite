use std::collections::BTreeSet;
use std::sync::Arc;

use crate::ast::{Expr, UnpivotSpec};
use crate::error::{BqError, BqResult};
use crate::executor::context::{EvalRow, ExecContext, RowBinding};
use crate::executor::evaluator::eval_expr;
use crate::types::{BqType, BqValue};

pub(super) fn apply_unpivot(
    rows: Vec<EvalRow>,
    spec: &UnpivotSpec,
    alias: Option<&str>,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<EvalRow>> {
    let mut unpivoted_names: BTreeSet<String> = BTreeSet::new();
    for (cols, _) in &spec.in_cols {
        if cols.len() != spec.value_cols.len() {
            return Err(BqError::query("UNPIVOT IN column count mismatch"));
        }
        for c in cols {
            if !unpivoted_names.insert(c.value.to_ascii_lowercase()) {
                return Err(BqError::query(
                    "Column names in UNPIVOT IN clause cannot be repeated",
                ));
            }
        }
    }
    let label_vals = eval_unpivot_labels(spec, ctx)?;
    if let Some(sample) = rows.first() {
        validate_unpivot_column_types(sample, spec)?;
    }

    let mut out = Vec::new();
    for row in rows {
        let base_cols = base_unpivot_cols(&row, &unpivoted_names, alias);
        for ((src_cols, _), (label_val, label_ty)) in spec.in_cols.iter().zip(&label_vals) {
            if let Some(unpivoted) = build_unpivot_row(
                &row,
                &base_cols,
                src_cols,
                (label_val, label_ty),
                spec,
                alias,
            )? {
                out.push(unpivoted);
            }
        }
    }
    Ok(out)
}

fn eval_unpivot_labels(
    spec: &UnpivotSpec,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<(BqValue, BqType)>> {
    let mut raw = Vec::with_capacity(spec.in_cols.len());
    let mut common_ty = BqType::UntypedNull;
    for (src_cols, label_expr) in &spec.in_cols {
        let val = match label_expr {
            Some(expr) => eval_expr(expr, &EvalRow::default(), ctx)?,
            None => BqValue::String(
                src_cols
                    .iter()
                    .map(|c| c.value.as_str())
                    .collect::<Vec<_>>()
                    .join("_"),
            ),
        };
        let vty = val.infer_type()?;
        if !matches!(vty, BqType::UntypedNull) {
            common_ty = if matches!(common_ty, BqType::UntypedNull) {
                vty
            } else {
                crate::types::coercion::common_supertype(&[common_ty, vty])?
            };
        }
        raw.push(val);
    }
    let final_ty = if matches!(common_ty, BqType::UntypedNull) {
        BqType::String
    } else {
        common_ty
    };
    raw.into_iter()
        .map(|v| {
            let coerced = if v.is_null() {
                v
            } else {
                crate::types::coercion::cast_value(v, &final_ty)?
            };
            Ok((coerced, final_ty.clone()))
        })
        .collect()
}

fn validate_unpivot_column_types(sample: &EvalRow, spec: &UnpivotSpec) -> BqResult<()> {
    for pos in 0..spec.value_cols.len() {
        let mut expected_ty: Option<BqType> = None;
        for (src_cols, _) in &spec.in_cols {
            let Some(col_ident) = src_cols.get(pos) else {
                continue;
            };
            let b = sample.resolve_ident(&col_ident.value)?.ok_or_else(|| {
                BqError::query(format!("Column '{}' not found in UNPIVOT", col_ident.value))
            })?;
            let ty = b.ty.clone();
            if matches!(ty, BqType::UntypedNull) {
                continue;
            }
            if let Some(ref prev) = expected_ty {
                if !unpivot_types_compatible(prev, &ty) {
                    return Err(BqError::query(format!(
                        "The datatype of column '{}' ({ty}) does not match other datatypes ({prev}) in the IN clause",
                        col_ident.value
                    )));
                }
            } else {
                expected_ty = Some(ty);
            }
        }
    }
    Ok(())
}

fn unpivot_types_compatible(a: &BqType, b: &BqType) -> bool {
    if a == b {
        return true;
    }
    match (a, b) {
        (BqType::Struct(fa), BqType::Struct(fb)) => {
            fa.len() == fb.len()
                && fa.iter().zip(fb.iter()).all(|(x, y)| {
                    let names_ok = match (&x.name, &y.name) {
                        (Some(na), Some(nb)) => na.eq_ignore_ascii_case(nb),
                        _ => true,
                    };
                    names_ok && unpivot_types_compatible(&x.ty, &y.ty)
                })
        }
        (BqType::Array(ea), BqType::Array(eb)) => unpivot_types_compatible(ea, eb),
        _ => crate::types::coercion::common_supertype(&[a.clone(), b.clone()]).is_ok(),
    }
}

fn base_unpivot_cols(
    row: &EvalRow,
    excluded: &BTreeSet<String>,
    alias: Option<&str>,
) -> Vec<RowBinding> {
    let qual_arc: Option<Arc<str>> = alias.map(Arc::from);
    row.iter_cols()
        .filter(|c| !excluded.contains(&c.name.to_ascii_lowercase()))
        .map(|c| RowBinding {
            qualifier: qual_arc.clone(),
            name: Arc::clone(c.name),
            ty: c.ty.clone(),
            value: c.value.clone(),
        })
        .collect()
}

fn build_unpivot_row(
    row: &EvalRow,
    base_cols: &[RowBinding],
    src_cols: &[crate::ast::Ident],
    label: (&BqValue, &BqType),
    spec: &UnpivotSpec,
    alias: Option<&str>,
) -> BqResult<Option<EvalRow>> {
    let (label_val, label_ty) = label;
    if src_cols.len() != spec.value_cols.len() {
        return Err(BqError::query("UNPIVOT IN column count mismatch"));
    }
    let mut vals = Vec::with_capacity(src_cols.len());
    for sc in src_cols {
        let b = row
            .resolve_ident(&sc.value)?
            .ok_or_else(|| BqError::query(format!("Column '{}' not found in UNPIVOT", sc.value)))?;
        vals.push(b);
    }
    if !spec.include_nulls && vals.iter().all(|b| b.value.is_null()) {
        return Ok(None);
    }
    let qual_arc: Option<Arc<str>> = alias.map(Arc::from);
    let mut new_cols = base_cols.to_vec();
    for (dst_ident, src_binding) in spec.value_cols.iter().zip(vals) {
        new_cols.push(RowBinding {
            qualifier: qual_arc.clone(),
            name: Arc::from(dst_ident.value.as_str()),
            ty: src_binding.ty.clone(),
            value: src_binding.value.clone(),
        });
    }
    new_cols.push(RowBinding {
        qualifier: qual_arc,
        name: Arc::from(spec.name_col.value.as_str()),
        ty: label_ty.clone(),
        value: label_val.clone(),
    });
    Ok(Some(EvalRow::new(new_cols)))
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::wildcard_enum_match_arm,
    reason = "TABLESAMPLE computes row sample count from numeric percentage/count"
)]
pub(super) fn apply_tablesample(
    rows: Vec<EvalRow>,
    amount_expr: &Expr,
    is_percent: bool,
    ctx: &ExecContext<'_>,
) -> BqResult<Vec<EvalRow>> {
    let val = eval_expr(amount_expr, &EvalRow::default(), ctx)?;
    if val.is_null() {
        return Err(BqError::semantic("TABLESAMPLE size cannot be NULL"));
    }
    let amt = match val {
        BqValue::Int64(n) => n as f64,
        BqValue::Float64(f) => f,
        BqValue::Numeric(n) => n.to_f64(),
        BqValue::BigNumeric(bn) => bn.to_f64(),
        _ => return Err(BqError::query("TABLESAMPLE size must be numeric")),
    };
    if is_percent {
        if !(0.0..=100.0).contains(&amt) {
            return Err(BqError::semantic(
                "TABLESAMPLE PERCENT must be between 0 and 100",
            ));
        }
        if amt <= 0.0 {
            return Ok(Vec::new());
        }
        if amt >= 100.0 {
            return Ok(rows);
        }
        let total = rows.len();
        let target = ((total as f64) * (amt / 100.0)).round() as usize;
        Ok(rows.into_iter().take(target.min(total)).collect())
    } else {
        if amt < 0.0 {
            return Err(BqError::semantic("TABLESAMPLE ROWS cannot be negative"));
        }
        let total = rows.len();
        let cap = amt.trunc() as usize;
        Ok(rows.into_iter().take(cap.min(total)).collect())
    }
}
