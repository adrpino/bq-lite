use crate::ast::{Expr, Ident, InTarget, WhenBranch};
use crate::executor::context::EvalRow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExprSide {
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

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Complex/subquery expressions default safely to Mixed so hash join falls back"
)]
pub(super) fn classify_expr_side(
    expr: &Expr,
    left_schema: &EvalRow,
    right_schema: &EvalRow,
) -> ExprSide {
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
