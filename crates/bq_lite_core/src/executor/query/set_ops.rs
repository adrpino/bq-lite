use crate::ast::{
    Expr, Literal, SelectItem, SetColumnMatchMode, SetCorrespondence, SetExpr, SetOpKind,
    SetQuantifier,
};
use crate::error::{BqError, BqResult};
use crate::executor::evaluator::{
    cast_float_text, is_float_literal_expr, long_float_text, values_distinct_eq,
};
use crate::executor::result::{QueryColumn, QueryResult};
use crate::types::coercion::{cast_value, coerce_value, common_supertype};
use crate::types::{BqType, BqValue};

type AlignedSetInputs = (Vec<QueryColumn>, Vec<Vec<BqValue>>, Vec<Vec<BqValue>>);

/// A column whose values are all constants takes the type of the other side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LiteralColumn {
    No,
    Text,
    /// With the digits that `FLOAT64` does not keep.
    Decimal(Option<String>),
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only literals adapt to the other side"
)]
pub(super) fn literal_columns(expr: &SetExpr) -> Vec<LiteralColumn> {
    match expr {
        SetExpr::Select(sel) => sel
            .projection
            .iter()
            .map(|item| match item {
                SelectItem::Expr { expr, .. } => match expr.as_ref() {
                    Expr::Literal(Literal::String(_)) => LiteralColumn::Text,
                    other if is_float_literal_expr(other) => {
                        LiteralColumn::Decimal(long_float_text(other))
                    }
                    _ => LiteralColumn::No,
                },
                SelectItem::Wildcard { .. } => LiteralColumn::No,
            })
            .collect(),
        SetExpr::Query(q) => literal_columns(&q.body),
        SetExpr::SetOperation { left, right, .. } => {
            let l = literal_columns(left);
            let r = literal_columns(right);
            if l.len() == r.len() {
                l.into_iter()
                    .zip(r)
                    .map(|(a, b)| if a == b { a } else { LiteralColumn::No })
                    .collect()
            } else {
                Vec::new()
            }
        }
        SetExpr::Values(_) => Vec::new(),
    }
}

pub(super) fn execute_set_op(
    op: SetOpKind,
    quantifier: SetQuantifier,
    correspondence: &SetCorrespondence,
    left: QueryResult,
    right: QueryResult,
    lit_flags: (&[LiteralColumn], &[LiteralColumn]),
) -> BqResult<QueryResult> {
    let (l_cols, l_rows, r_rows) = match correspondence {
        SetCorrespondence::Positional => align_positional(left, right, lit_flags)?,
        SetCorrespondence::ByName { mode, on_columns } => {
            align_by_name_mode(left, right, *mode, on_columns, lit_flags)?
        }
    };
    let rows = match op {
        SetOpKind::Union => eval_union(l_rows, r_rows, quantifier)?,
        SetOpKind::Intersect => eval_intersect(l_rows, r_rows, quantifier)?,
        SetOpKind::Except => eval_except(l_rows, r_rows, quantifier)?,
    };
    Ok(QueryResult::new(l_cols, rows))
}

const fn is_temporal_type(ty: &BqType) -> bool {
    matches!(
        ty,
        BqType::Date | BqType::Datetime | BqType::Time | BqType::Timestamp
    )
}

const fn is_decimal_type(ty: &BqType) -> bool {
    matches!(ty, BqType::Numeric | BqType::BigNumeric)
}

fn set_op_pair_supertype(
    lty: &BqType,
    rty: &BqType,
    l_lit: &LiteralColumn,
    r_lit: &LiteralColumn,
) -> BqResult<BqType> {
    if matches!(l_lit, LiteralColumn::Decimal(_)) && is_decimal_type(rty) {
        return Ok(rty.clone());
    }
    if matches!(r_lit, LiteralColumn::Decimal(_)) && is_decimal_type(lty) {
        return Ok(lty.clone());
    }
    if let Ok(ty) = common_supertype(&[lty.clone(), rty.clone()]) {
        return Ok(ty);
    }
    if *lty == BqType::String && *l_lit == LiteralColumn::Text && is_temporal_type(rty) {
        return Ok(rty.clone());
    }
    if *rty == BqType::String && *r_lit == LiteralColumn::Text && is_temporal_type(lty) {
        return Ok(lty.clone());
    }
    common_supertype(&[lty.clone(), rty.clone()])
}

fn align_positional(
    left: QueryResult,
    right: QueryResult,
    lit_flags: (&[LiteralColumn], &[LiteralColumn]),
) -> BqResult<AlignedSetInputs> {
    if left.columns.len() != right.columns.len() {
        return Err(BqError::query(format!(
            "Set operation column count mismatch: {} vs {}",
            left.columns.len(),
            right.columns.len()
        )));
    }
    let mut cols = Vec::with_capacity(left.columns.len());
    for (idx, (lc, rc)) in left.columns.iter().zip(right.columns.iter()).enumerate() {
        let l_lit = lit_flags.0.get(idx).unwrap_or(&LiteralColumn::No);
        let r_lit = lit_flags.1.get(idx).unwrap_or(&LiteralColumn::No);
        let ty = set_op_pair_supertype(&lc.ty, &rc.ty, l_lit, r_lit)?;
        cols.push(QueryColumn::new(lc.name.clone(), ty));
    }
    let l_rows = coerce_rows(left.rows, &cols, lit_flags.0)?;
    let r_rows = coerce_rows(right.rows, &cols, lit_flags.1)?;
    Ok((cols, l_rows, r_rows))
}

fn resolve_target_columns(
    left: &QueryResult,
    right: &QueryResult,
    mode: SetColumnMatchMode,
    on_columns: &[String],
) -> BqResult<Vec<String>> {
    if !on_columns.is_empty() {
        return Ok(on_columns.to_vec());
    }
    match mode {
        SetColumnMatchMode::Strict => {
            if left.columns.len() != right.columns.len() {
                return Err(BqError::query(
                    "BY NAME set operation column count mismatch",
                ));
            }
            Ok(left.columns.iter().map(|c| c.name.clone()).collect())
        }
        SetColumnMatchMode::Inner => {
            let names: Vec<String> = left
                .columns
                .iter()
                .filter(|lc| right.column_index(&lc.name).is_some())
                .map(|lc| lc.name.clone())
                .collect();
            if names.is_empty() {
                return Err(BqError::query(
                    "CORRESPONDING set operation has no matching column names",
                ));
            }
            Ok(names)
        }
        SetColumnMatchMode::Left => Ok(left.columns.iter().map(|c| c.name.clone()).collect()),
        SetColumnMatchMode::Full => {
            let mut names: Vec<String> = left.columns.iter().map(|c| c.name.clone()).collect();
            for rc in &right.columns {
                if left.column_index(&rc.name).is_none() {
                    names.push(rc.name.clone());
                }
            }
            Ok(names)
        }
    }
}

fn align_by_name_mode(
    left: QueryResult,
    right: QueryResult,
    mode: SetColumnMatchMode,
    on_columns: &[String],
    lit_flags: (&[LiteralColumn], &[LiteralColumn]),
) -> BqResult<AlignedSetInputs> {
    let target_names = resolve_target_columns(&left, &right, mode, on_columns)?;
    let mut l_indices: Vec<Option<usize>> = Vec::with_capacity(target_names.len());
    let mut r_indices: Vec<Option<usize>> = Vec::with_capacity(target_names.len());
    let mut l_proj_lits: Vec<LiteralColumn> = Vec::with_capacity(target_names.len());
    let mut r_proj_lits: Vec<LiteralColumn> = Vec::with_capacity(target_names.len());
    let mut cols: Vec<QueryColumn> = Vec::with_capacity(target_names.len());
    for name in target_names {
        let li = left.column_index(&name);
        let ri = right.column_index(&name);
        let l_lit = li
            .and_then(|idx| lit_flags.0.get(idx).cloned())
            .unwrap_or(LiteralColumn::No);
        let r_lit = ri
            .and_then(|idx| lit_flags.1.get(idx).cloned())
            .unwrap_or(LiteralColumn::No);
        let ty = match (li, ri) {
            (Some(l), Some(r)) => {
                let lc = left
                    .columns
                    .get(l)
                    .ok_or_else(|| BqError::internal("missing left column"))?;
                let rc = right
                    .columns
                    .get(r)
                    .ok_or_else(|| BqError::internal("missing right column"))?;
                set_op_pair_supertype(&lc.ty, &rc.ty, &l_lit, &r_lit)?
            }
            (Some(l), None)
                if matches!(mode, SetColumnMatchMode::Left | SetColumnMatchMode::Full) =>
            {
                left.columns
                    .get(l)
                    .ok_or_else(|| BqError::internal("missing left column"))?
                    .ty
                    .clone()
            }
            (None, Some(r)) if matches!(mode, SetColumnMatchMode::Full) => right
                .columns
                .get(r)
                .ok_or_else(|| BqError::internal("missing right column"))?
                .ty
                .clone(),
            _ => {
                return Err(BqError::query(format!(
                    "Column '{name}' is missing in BY NAME / CORRESPONDING set operation"
                )));
            }
        };
        cols.push(QueryColumn::new(name, ty));
        l_indices.push(li);
        r_indices.push(ri);
        l_proj_lits.push(l_lit);
        r_proj_lits.push(r_lit);
    }
    let proj_l = project_optional_indices(left.rows, &l_indices);
    let proj_r = project_optional_indices(right.rows, &r_indices);
    let l_rows = coerce_rows(proj_l, &cols, &l_proj_lits)?;
    let r_rows = coerce_rows(proj_r, &cols, &r_proj_lits)?;
    Ok((cols, l_rows, r_rows))
}

fn project_optional_indices(
    rows: Vec<Vec<BqValue>>,
    indices: &[Option<usize>],
) -> Vec<Vec<BqValue>> {
    rows.into_iter()
        .map(|row| {
            indices
                .iter()
                .map(|opt| {
                    opt.and_then(|idx| row.get(idx).cloned())
                        .unwrap_or(BqValue::Null)
                })
                .collect()
        })
        .collect()
}

fn coerce_rows(
    rows: Vec<Vec<BqValue>>,
    cols: &[QueryColumn],
    literals: &[LiteralColumn],
) -> BqResult<Vec<Vec<BqValue>>> {
    rows.into_iter()
        .map(|row| {
            row.into_iter()
                .zip(cols.iter())
                .enumerate()
                .map(|(idx, (v, c))| {
                    let literal = literals.get(idx).unwrap_or(&LiteralColumn::No);
                    let is_text = matches!(v, BqValue::String(_));
                    if *literal == LiteralColumn::Text && is_text && is_temporal_type(&c.ty) {
                        cast_value(v, &c.ty)
                    } else if let (LiteralColumn::Decimal(text), true) =
                        (literal, is_decimal_type(&c.ty))
                    {
                        cast_float_text(text.clone(), v, &c.ty)
                    } else {
                        coerce_value(v, &c.ty)
                    }
                })
                .collect()
        })
        .collect()
}

fn eval_union(
    mut left: Vec<Vec<BqValue>>,
    right: Vec<Vec<BqValue>>,
    quantifier: SetQuantifier,
) -> BqResult<Vec<Vec<BqValue>>> {
    left.extend(right);
    if quantifier == SetQuantifier::Distinct {
        if left
            .iter()
            .flatten()
            .any(|v| matches!(v, BqValue::Array(_)))
        {
            return Err(BqError::query(
                "Type ARRAY is not supported in UNION DISTINCT operation",
            ));
        }
        dedup_rows(left)
    } else {
        Ok(left)
    }
}

fn eval_intersect(
    left: Vec<Vec<BqValue>>,
    right: Vec<Vec<BqValue>>,
    quantifier: SetQuantifier,
) -> BqResult<Vec<Vec<BqValue>>> {
    let mut right_set = RowMultiset::from_rows(right)?;
    let mut out = Vec::new();
    for lrow in left {
        let matched = match quantifier {
            SetQuantifier::Distinct => right_set.take_all(&lrow)?,
            SetQuantifier::All => right_set.take_one(&lrow)?,
        };
        if matched {
            out.push(lrow);
        }
    }
    Ok(out)
}

fn eval_except(
    left: Vec<Vec<BqValue>>,
    right: Vec<Vec<BqValue>>,
    quantifier: SetQuantifier,
) -> BqResult<Vec<Vec<BqValue>>> {
    let mut right_set = RowMultiset::from_rows(right)?;
    let mut out = Vec::new();
    for lrow in left {
        let matched = match quantifier {
            SetQuantifier::Distinct => right_set.contains(&lrow)?,
            SetQuantifier::All => right_set.take_one(&lrow)?,
        };
        if !matched {
            out.push(lrow);
        }
    }
    if quantifier == SetQuantifier::Distinct {
        dedup_rows(out)
    } else {
        Ok(out)
    }
}

struct RowMultiset {
    rows: Vec<Vec<BqValue>>,
    counts: Vec<usize>,
    buckets: std::collections::HashMap<u64, Vec<usize>>,
}

impl RowMultiset {
    fn from_rows(input: Vec<Vec<BqValue>>) -> BqResult<Self> {
        let cap = input.len();
        let mut rows: Vec<Vec<BqValue>> = Vec::with_capacity(cap);
        let mut counts: Vec<usize> = Vec::with_capacity(cap);
        let mut buckets: std::collections::HashMap<u64, Vec<usize>> =
            std::collections::HashMap::with_capacity(cap);
        for row in input {
            let h = super::exec_util::hash_value_slice(&row);
            let cands = buckets.entry(h).or_default();
            let mut found = None;
            for &idx in cands.iter() {
                if let Some(ex) = rows.get(idx) {
                    if rows_equal(ex, &row)? {
                        found = Some(idx);
                        break;
                    }
                }
            }
            if let Some(idx) = found {
                if let Some(cnt) = counts.get_mut(idx) {
                    *cnt = cnt.saturating_add(1);
                }
            } else {
                let new_idx = rows.len();
                rows.push(row);
                counts.push(1);
                cands.push(new_idx);
            }
        }
        Ok(Self {
            rows,
            counts,
            buckets,
        })
    }

    fn find_idx(&self, needle: &[BqValue]) -> BqResult<Option<usize>> {
        let h = super::exec_util::hash_value_slice(needle);
        let Some(cands) = self.buckets.get(&h) else {
            return Ok(None);
        };
        for &idx in cands {
            if let Some(ex) = self.rows.get(idx) {
                if rows_equal(ex, needle)? {
                    return Ok(Some(idx));
                }
            }
        }
        Ok(None)
    }

    fn contains(&self, needle: &[BqValue]) -> BqResult<bool> {
        Ok(self.find_idx(needle)?.is_some())
    }

    fn take_one(&mut self, needle: &[BqValue]) -> BqResult<bool> {
        if let Some(idx) = self.find_idx(needle)? {
            if let Some(cnt) = self.counts.get_mut(idx) {
                if *cnt > 0 {
                    *cnt -= 1;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn take_all(&mut self, needle: &[BqValue]) -> BqResult<bool> {
        if let Some(idx) = self.find_idx(needle)? {
            if let Some(cnt) = self.counts.get_mut(idx) {
                if *cnt > 0 {
                    *cnt = 0;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

pub(super) fn dedup_rows(rows: Vec<Vec<BqValue>>) -> BqResult<Vec<Vec<BqValue>>> {
    let mut out: Vec<Vec<BqValue>> = Vec::with_capacity(rows.len());
    let mut index: std::collections::HashMap<u64, Vec<usize>> =
        std::collections::HashMap::with_capacity(rows.len());
    for row in rows {
        let h = super::exec_util::hash_value_slice(&row);
        let cands = index.entry(h).or_default();
        let mut seen = false;
        for &idx in cands.iter() {
            if let Some(ex) = out.get(idx) {
                if rows_equal(ex, &row)? {
                    seen = true;
                    break;
                }
            }
        }
        if !seen {
            let new_idx = out.len();
            out.push(row);
            cands.push(new_idx);
        }
    }
    Ok(out)
}

pub(super) fn rows_equal(a: &[BqValue], b: &[BqValue]) -> BqResult<bool> {
    if a.len() != b.len() {
        return Ok(false);
    }
    for (va, vb) in a.iter().zip(b.iter()) {
        if !values_distinct_eq(va, vb)? {
            return Ok(false);
        }
    }
    Ok(true)
}
