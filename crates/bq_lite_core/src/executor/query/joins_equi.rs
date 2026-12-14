use crate::ast::{BinaryOp, Expr, Ident, InTarget, JoinConstraint, WhenBranch};
use crate::executor::context::EvalRow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExprSide {
    Neither,
    Left,
    Right,
    Mixed,
}

impl ExprSide {
    const fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Neither, x) | (x, Self::Neither) => x,
            (Self::Left, Self::Left) => Self::Left,
            (Self::Right, Self::Right) => Self::Right,
            _ => Self::Mixed,
        }
    }
}

pub(super) fn on_has_equi_join(expr: &Expr, left_schema: &EvalRow, right_schema: &EvalRow) -> bool {
    let mut out = Vec::new();
    let _ = collect_conjunct_pairs(expr, left_schema, right_schema, &mut out);
    !out.is_empty()
}

pub(in crate::executor) fn extract_equi_pairs(
    constraint: &JoinConstraint,
    left_schema: &EvalRow,
    right_schema: &EvalRow,
) -> (Vec<(Expr, Expr)>, bool) {
    match constraint {
        JoinConstraint::None => (Vec::new(), false),
        JoinConstraint::Using(cols) => (
            cols.iter()
                .map(|c| (Expr::Ident(c.clone()), Expr::Ident(c.clone())))
                .collect(),
            true,
        ),
        JoinConstraint::On(expr) => {
            let mut out = Vec::new();
            let pure = collect_conjunct_pairs(expr, left_schema, right_schema, &mut out);
            (out, pure)
        }
    }
}

fn collect_conjunct_pairs(
    expr: &Expr,
    left_schema: &EvalRow,
    right_schema: &EvalRow,
    out: &mut Vec<(Expr, Expr)>,
) -> bool {
    if let Expr::Grouped(inner) = expr {
        return collect_conjunct_pairs(inner, left_schema, right_schema, out);
    }
    if let Expr::Binary {
        left,
        op: BinaryOp::And,
        right,
    } = expr
    {
        let lp = collect_conjunct_pairs(left, left_schema, right_schema, out);
        let rp = collect_conjunct_pairs(right, left_schema, right_schema, out);
        return lp && rp;
    }
    if let Expr::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    } = expr
    {
        let ls = classify_expr_side(left, left_schema, right_schema);
        let rs = classify_expr_side(right, left_schema, right_schema);
        if ls == ExprSide::Left && rs == ExprSide::Right {
            out.push((left.as_ref().clone(), right.as_ref().clone()));
            return true;
        }
        if ls == ExprSide::Right && rs == ExprSide::Left {
            out.push((right.as_ref().clone(), left.as_ref().clone()));
            return true;
        }
    }
    false
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Complex/subquery expressions default safely to Mixed so hash join falls back"
)]
fn classify_expr_side(expr: &Expr, left_schema: &EvalRow, right_schema: &EvalRow) -> ExprSide {
    let cl = |e: &Expr| classify_expr_side(e, left_schema, right_schema);
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::PositionalParam(_) | Expr::SystemVar(_) => {
            ExprSide::Neither
        }
        Expr::Ident(id) => classify_ident_side(&id.value, left_schema, right_schema),
        Expr::CompoundIdent(parts) => classify_compound_side(parts, left_schema, right_schema),
        Expr::Grouped(inner)
        | Expr::Unary { expr: inner, .. }
        | Expr::Is { expr: inner, .. }
        | Expr::FieldAccess { expr: inner, .. }
        | Expr::Interval { value: inner, .. } => cl(inner),
        Expr::Binary { left, right, .. }
        | Expr::Like {
            expr: left,
            pattern: right,
            ..
        }
        | Expr::Subscript {
            expr: left,
            index: right,
            ..
        }
        | Expr::RangeLiteral {
            start: left,
            end: right,
            ..
        } => cl(left).merge(cl(right)),
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => cl(inner).merge(cl(low)).merge(cl(high)),
        Expr::In {
            expr: inner,
            target,
            ..
        }
        | Expr::LikeQuantified {
            expr: inner,
            target,
            ..
        } => classify_in_side(inner, target, left_schema, right_schema),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => classify_case_side(
            operand.as_deref(),
            whens,
            else_result.as_deref(),
            left_schema,
            right_schema,
        ),
        other => classify_expr_side_extra(other, left_schema, right_schema),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Complex/subquery expressions default safely to Mixed so hash join falls back"
)]
fn classify_expr_side_extra(
    expr: &Expr,
    left_schema: &EvalRow,
    right_schema: &EvalRow,
) -> ExprSide {
    let cl = |e: &Expr| classify_expr_side(e, left_schema, right_schema);
    let cl_opt = |e: Option<&Expr>| e.map_or(ExprSide::Neither, cl);
    match expr {
        Expr::Cast {
            expr: inner,
            format,
            time_zone,
            ..
        } => cl(inner)
            .merge(cl_opt(format.as_deref()))
            .merge(cl_opt(time_zone.as_deref())),
        Expr::Extract {
            expr: inner,
            time_zone,
            ..
        } => cl(inner).merge(cl_opt(time_zone.as_deref())),
        Expr::ArrayLiteral { elements, .. } => {
            classify_slice_side(elements, left_schema, right_schema)
        }
        Expr::StructLiteral { fields, .. } => fields
            .iter()
            .fold(ExprSide::Neither, |acc, f| acc.merge(cl(&f.expr))),
        Expr::Function(call) if call.over.is_none() => call
            .args
            .iter()
            .fold(ExprSide::Neither, |acc, a| acc.merge(cl(&a.expr))),
        _ => ExprSide::Mixed,
    }
}

fn classify_ident_side(name: &str, left_schema: &EvalRow, right_schema: &EvalRow) -> ExprSide {
    let l_slot = left_schema.schema.lookup_ident_slot(name).ok().flatten();
    let r_slot = right_schema.schema.lookup_ident_slot(name).ok().flatten();
    let l_rv = l_slot.is_some_and(|s| left_schema.schema.is_range_var_slot(s));
    let r_rv = r_slot.is_some_and(|s| right_schema.schema.is_range_var_slot(s));
    match (l_slot.is_some(), r_slot.is_some(), l_rv, r_rv) {
        (true, false, _, _) | (true, true, true, false) => ExprSide::Left,
        (false, true, _, _) | (true, true, false, true) => ExprSide::Right,
        _ => ExprSide::Mixed,
    }
}

fn classify_opt_side(
    expr: Option<&Expr>,
    left_schema: &EvalRow,
    right_schema: &EvalRow,
) -> ExprSide {
    expr.map_or(ExprSide::Neither, |e| {
        classify_expr_side(e, left_schema, right_schema)
    })
}

fn classify_slice_side(exprs: &[Expr], left_schema: &EvalRow, right_schema: &EvalRow) -> ExprSide {
    exprs.iter().fold(ExprSide::Neither, |acc, e| {
        acc.merge(classify_expr_side(e, left_schema, right_schema))
    })
}

fn classify_in_side(
    inner: &Expr,
    target: &InTarget,
    left_schema: &EvalRow,
    right_schema: &EvalRow,
) -> ExprSide {
    let base = classify_expr_side(inner, left_schema, right_schema);
    match target {
        InTarget::List(items) => base.merge(classify_slice_side(items, left_schema, right_schema)),
        InTarget::Unnest(arr) => base.merge(classify_expr_side(arr, left_schema, right_schema)),
        InTarget::Subquery(_) => ExprSide::Mixed,
    }
}

fn classify_case_side(
    operand: Option<&Expr>,
    whens: &[WhenBranch],
    else_result: Option<&Expr>,
    left_schema: &EvalRow,
    right_schema: &EvalRow,
) -> ExprSide {
    let mut side = classify_opt_side(operand, left_schema, right_schema);
    for w in whens {
        side = side
            .merge(classify_expr_side(&w.condition, left_schema, right_schema))
            .merge(classify_expr_side(&w.result, left_schema, right_schema));
    }
    side.merge(classify_opt_side(else_result, left_schema, right_schema))
}

fn classify_compound_side(
    parts: &[Ident],
    left_schema: &EvalRow,
    right_schema: &EvalRow,
) -> ExprSide {
    let Some(first) = parts.first() else {
        return ExprSide::Mixed;
    };
    // Match `resolve_compound_ident`: a qualified `alias.col` match takes precedence over an
    // unqualified `struct_col.field` lookup on either side.
    if let Some(p1) = parts.get(1) {
        let qual_l = left_schema
            .resolve_qualified(&first.value, &p1.value)
            .is_some();
        let qual_r = right_schema
            .resolve_qualified(&first.value, &p1.value)
            .is_some();
        match (qual_l, qual_r) {
            (true, false) => return ExprSide::Left,
            (false, true) => return ExprSide::Right,
            (true, true) => return ExprSide::Mixed,
            (false, false) => {}
        }
    }
    let col_l = left_schema
        .resolve_ident(&first.value)
        .ok()
        .flatten()
        .is_some();
    let col_r = right_schema
        .resolve_ident(&first.value)
        .ok()
        .flatten()
        .is_some();
    match (col_l, col_r) {
        (true, false) => ExprSide::Left,
        (false, true) => ExprSide::Right,
        _ => ExprSide::Mixed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{BinaryOp, Expr};
    use crate::executor::context::RowBinding;
    use crate::types::{BqType, BqValue};

    fn binding(qual: &str, name: &str, ty: BqType) -> RowBinding {
        RowBinding {
            qualifier: Some(qual.into()),
            name: name.into(),
            ty,
            value: BqValue::Null,
        }
    }

    fn compound(a: &str, b: &str) -> Expr {
        Expr::CompoundIdent(vec![Ident::unquoted(a), Ident::unquoted(b)])
    }

    #[test]
    fn alias_matching_other_side_column_extracts_equi_pair() {
        let left = EvalRow::new(vec![
            binding("s", "id", BqType::Int64),
            binding("s", "s", BqType::String),
        ]);
        let right = EvalRow::new(vec![
            binding("b", "r", BqType::Int64),
            binding("b", "s", BqType::String),
        ]);
        let constraint = JoinConstraint::On(Box::new(Expr::Binary {
            left: Box::new(compound("S", "id")),
            op: BinaryOp::Eq,
            right: Box::new(compound("b", "r")),
        }));
        let (pairs, pure_equi) = extract_equi_pairs(&constraint, &left, &right);
        assert_eq!(pairs.len(), 1);
        assert!(pure_equi);
    }

    #[test]
    fn unqualified_struct_field_still_extracts_equi_pair() {
        let left = EvalRow::new(vec![binding(
            "a",
            "meta",
            BqType::Struct(vec![crate::types::StructField {
                name: Some("id".to_owned()),
                ty: BqType::Int64,
            }]),
        )]);
        let right = EvalRow::new(vec![binding("b", "id", BqType::Int64)]);
        let constraint = JoinConstraint::On(Box::new(Expr::Binary {
            left: Box::new(compound("meta", "id")),
            op: BinaryOp::Eq,
            right: Box::new(compound("b", "id")),
        }));
        let (pairs, pure_equi) = extract_equi_pairs(&constraint, &left, &right);
        assert_eq!(pairs.len(), 1);
        assert!(pure_equi);
    }

    #[test]
    fn duplicate_alias_on_both_sides_stays_mixed() {
        let left = EvalRow::new(vec![binding("a", "id", BqType::Int64)]);
        let right = EvalRow::new(vec![binding("a", "id", BqType::Int64)]);
        let constraint = JoinConstraint::On(Box::new(Expr::Binary {
            left: Box::new(compound("a", "id")),
            op: BinaryOp::Eq,
            right: Box::new(compound("a", "id")),
        }));
        let (pairs, _) = extract_equi_pairs(&constraint, &left, &right);
        assert_eq!(pairs.len(), 0);
    }
}
