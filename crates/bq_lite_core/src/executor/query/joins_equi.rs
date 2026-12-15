use crate::ast::{BinaryOp, Expr, IsTest, JoinConstraint};
use crate::executor::context::EvalRow;

use super::joins_equi_side::{classify_expr_side, ExprSide};

const MAX_DISJUNCTIVE_BRANCHES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::executor) enum EquiOp {
    /// Standard SQL `=`: `NULL` and `NaN` never match.
    Eq,
    /// `x = y OR (x IS NULL AND y IS NULL)`: `NULL` matches `NULL`, `NaN` never matches.
    NullSafeEq,
    /// `x IS NOT DISTINCT FROM y`: `NULL` matches `NULL`, `NaN` matches `NaN`.
    NotDistinct,
}

#[derive(Debug, Clone)]
pub(in crate::executor) struct EquiPair {
    pub(in crate::executor) left: Expr,
    pub(in crate::executor) right: Expr,
    pub(in crate::executor) op: EquiOp,
}

#[derive(Debug, Clone)]
pub(in crate::executor) struct EquiBranch {
    pub(in crate::executor) pairs: Vec<EquiPair>,
    pub(in crate::executor) pure_equi: bool,
}

#[derive(Debug, Clone)]
pub(in crate::executor) enum EquiJoinPlan {
    None,
    Conjunctive(EquiBranch),
    Disjunctive {
        branches: Vec<EquiBranch>,
        all_pure: bool,
    },
}

pub(super) fn on_has_equi_join(expr: &Expr, left_schema: &EvalRow, right_schema: &EvalRow) -> bool {
    !matches!(
        extract_equi_plan_on(expr, left_schema, right_schema),
        EquiJoinPlan::None
    )
}

pub(in crate::executor) fn extract_equi_plan(
    constraint: &JoinConstraint,
    left_schema: &EvalRow,
    right_schema: &EvalRow,
) -> EquiJoinPlan {
    match constraint {
        JoinConstraint::None => EquiJoinPlan::None,
        JoinConstraint::Using(cols) => {
            if cols.is_empty() {
                return EquiJoinPlan::None;
            }
            EquiJoinPlan::Conjunctive(EquiBranch {
                pairs: cols
                    .iter()
                    .map(|c| EquiPair {
                        left: Expr::Ident(c.clone()),
                        right: Expr::Ident(c.clone()),
                        op: EquiOp::Eq,
                    })
                    .collect(),
                pure_equi: true,
            })
        }
        JoinConstraint::On(expr) => extract_equi_plan_on(expr, left_schema, right_schema),
    }
}

fn extract_equi_plan_on(
    expr: &Expr,
    left_schema: &EvalRow,
    right_schema: &EvalRow,
) -> EquiJoinPlan {
    let mut pairs = Vec::new();
    let pure_equi = collect_conjunct_pairs(expr, left_schema, right_schema, &mut pairs);
    if !pairs.is_empty() {
        return EquiJoinPlan::Conjunctive(EquiBranch { pairs, pure_equi });
    }
    extract_disjunctive_plan(expr, left_schema, right_schema)
}

fn extract_disjunctive_plan(
    expr: &Expr,
    left_schema: &EvalRow,
    right_schema: &EvalRow,
) -> EquiJoinPlan {
    let mut conjuncts = Vec::new();
    flatten_and_conjuncts(expr, &mut conjuncts);
    let has_outer_residual = conjuncts.len() > 1;
    for conj in conjuncts {
        let mut raw_branches = Vec::new();
        flatten_or_branches(conj, &mut raw_branches);
        if raw_branches.len() < 2 || raw_branches.len() > MAX_DISJUNCTIVE_BRANCHES {
            continue;
        }
        let mut branches = Vec::with_capacity(raw_branches.len());
        let mut all_have_equi = true;
        let mut all_pure = !has_outer_residual;
        for b in raw_branches {
            let mut b_pairs = Vec::new();
            let b_pure = collect_conjunct_pairs(b, left_schema, right_schema, &mut b_pairs);
            if b_pairs.is_empty() {
                all_have_equi = false;
                break;
            }
            let effective_pure = b_pure && !has_outer_residual;
            all_pure &= effective_pure;
            branches.push(EquiBranch {
                pairs: b_pairs,
                pure_equi: effective_pure,
            });
        }
        if all_have_equi {
            return EquiJoinPlan::Disjunctive { branches, all_pure };
        }
    }
    EquiJoinPlan::None
}

fn strip_grouped(mut expr: &Expr) -> &Expr {
    while let Expr::Grouped(inner) = expr {
        expr = inner;
    }
    expr
}

fn flatten_and_conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    let expr = strip_grouped(expr);
    if let Expr::Binary {
        left,
        op: BinaryOp::And,
        right,
    } = expr
    {
        flatten_and_conjuncts(left, out);
        flatten_and_conjuncts(right, out);
    } else {
        out.push(expr);
    }
}

fn flatten_or_branches<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    let expr = strip_grouped(expr);
    if let Expr::Binary {
        left,
        op: BinaryOp::Or,
        right,
    } = expr
    {
        flatten_or_branches(left, out);
        flatten_or_branches(right, out);
    } else {
        out.push(expr);
    }
}

fn collect_conjunct_pairs(
    expr: &Expr,
    left_schema: &EvalRow,
    right_schema: &EvalRow,
    out: &mut Vec<EquiPair>,
) -> bool {
    let Expr::Binary { left, op, right } = strip_grouped(expr) else {
        return false;
    };
    match op {
        BinaryOp::And => {
            let lp = collect_conjunct_pairs(left, left_schema, right_schema, out);
            let rp = collect_conjunct_pairs(right, left_schema, right_schema, out);
            lp && rp
        }
        BinaryOp::Eq => push_oriented_pair(left, right, EquiOp::Eq, left_schema, right_schema, out),
        BinaryOp::IsNotDistinctFrom => push_oriented_pair(
            left,
            right,
            EquiOp::NotDistinct,
            left_schema,
            right_schema,
            out,
        ),
        BinaryOp::Or => try_extract_null_safe_eq(left, right, left_schema, right_schema)
            .is_some_and(|pair| {
                out.push(pair);
                true
            }),
        BinaryOp::Add
        | BinaryOp::Sub
        | BinaryOp::Mul
        | BinaryOp::Div
        | BinaryOp::Concat
        | BinaryOp::Neq
        | BinaryOp::Lt
        | BinaryOp::Lte
        | BinaryOp::Gt
        | BinaryOp::Gte
        | BinaryOp::IsDistinctFrom
        | BinaryOp::BitAnd
        | BinaryOp::BitOr
        | BinaryOp::BitXor
        | BinaryOp::ShiftLeft
        | BinaryOp::ShiftRight => false,
    }
}

fn push_oriented_pair(
    left: &Expr,
    right: &Expr,
    op: EquiOp,
    left_schema: &EvalRow,
    right_schema: &EvalRow,
    out: &mut Vec<EquiPair>,
) -> bool {
    let ls = classify_expr_side(left, left_schema, right_schema);
    let rs = classify_expr_side(right, left_schema, right_schema);
    if ls == ExprSide::Left && rs == ExprSide::Right {
        out.push(EquiPair {
            left: left.clone(),
            right: right.clone(),
            op,
        });
        return true;
    }
    if ls == ExprSide::Right && rs == ExprSide::Left {
        out.push(EquiPair {
            left: right.clone(),
            right: left.clone(),
            op,
        });
        return true;
    }
    false
}

/// Recognizes `(x = y) OR (x IS NULL AND y IS NULL)` (in either branch/operand order).
fn try_extract_null_safe_eq(
    lhs: &Expr,
    rhs: &Expr,
    left_schema: &EvalRow,
    right_schema: &EvalRow,
) -> Option<EquiPair> {
    let ((eq_l, eq_r), (null_a, null_b)) = if let (Some(eq), Some(nulls)) =
        (extract_eq_operands(lhs), extract_both_is_null(rhs))
    {
        (eq, nulls)
    } else if let (Some(eq), Some(nulls)) = (extract_eq_operands(rhs), extract_both_is_null(lhs)) {
        (eq, nulls)
    } else {
        return None;
    };
    let same_operands = (exprs_equiv(eq_l, null_a) && exprs_equiv(eq_r, null_b))
        || (exprs_equiv(eq_l, null_b) && exprs_equiv(eq_r, null_a));
    if !same_operands {
        return None;
    }
    let ls = classify_expr_side(eq_l, left_schema, right_schema);
    let rs = classify_expr_side(eq_r, left_schema, right_schema);
    if ls == ExprSide::Left && rs == ExprSide::Right {
        Some(EquiPair {
            left: eq_l.clone(),
            right: eq_r.clone(),
            op: EquiOp::NullSafeEq,
        })
    } else if ls == ExprSide::Right && rs == ExprSide::Left {
        Some(EquiPair {
            left: eq_r.clone(),
            right: eq_l.clone(),
            op: EquiOp::NullSafeEq,
        })
    } else {
        None
    }
}

fn extract_eq_operands(expr: &Expr) -> Option<(&Expr, &Expr)> {
    let Expr::Binary {
        left,
        op: BinaryOp::Eq,
        right,
    } = strip_grouped(expr)
    else {
        return None;
    };
    Some((left, right))
}

fn extract_both_is_null(expr: &Expr) -> Option<(&Expr, &Expr)> {
    let Expr::Binary {
        left,
        op: BinaryOp::And,
        right,
    } = strip_grouped(expr)
    else {
        return None;
    };
    let Expr::Is {
        expr: a,
        test: IsTest::Null,
    } = strip_grouped(left)
    else {
        return None;
    };
    let Expr::Is {
        expr: b,
        test: IsTest::Null,
    } = strip_grouped(right)
    else {
        return None;
    };
    Some((a, b))
}

fn exprs_equiv(a: &Expr, b: &Expr) -> bool {
    match (strip_grouped(a), strip_grouped(b)) {
        (Expr::Ident(x), Expr::Ident(y)) => x.value.eq_ignore_ascii_case(&y.value),
        (Expr::CompoundIdent(xs), Expr::CompoundIdent(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys)
                    .all(|(x, y)| x.value.eq_ignore_ascii_case(&y.value))
        }
        (a_stripped, b_stripped) => a_stripped == b_stripped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{BinaryOp, Expr, Ident};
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
        let EquiJoinPlan::Conjunctive(branch) = extract_equi_plan(&constraint, &left, &right)
        else {
            panic!("expected conjunctive plan");
        };
        assert_eq!(branch.pairs.len(), 1);
        assert!(branch.pure_equi);
        assert_eq!(branch.pairs[0].op, EquiOp::Eq);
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
        let EquiJoinPlan::Conjunctive(branch) = extract_equi_plan(&constraint, &left, &right)
        else {
            panic!("expected conjunctive plan");
        };
        assert_eq!(branch.pairs.len(), 1);
        assert!(branch.pure_equi);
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
        assert!(matches!(
            extract_equi_plan(&constraint, &left, &right),
            EquiJoinPlan::None
        ));
    }

    #[test]
    fn is_not_distinct_from_extracts_not_distinct_pair() {
        let left = EvalRow::new(vec![binding("a", "k", BqType::Int64)]);
        let right = EvalRow::new(vec![binding("b", "k", BqType::Int64)]);
        let constraint = JoinConstraint::On(Box::new(Expr::Binary {
            left: Box::new(compound("a", "k")),
            op: BinaryOp::IsNotDistinctFrom,
            right: Box::new(compound("b", "k")),
        }));
        let EquiJoinPlan::Conjunctive(branch) = extract_equi_plan(&constraint, &left, &right)
        else {
            panic!("expected conjunctive plan");
        };
        assert_eq!(branch.pairs.len(), 1);
        assert!(branch.pure_equi);
        assert_eq!(branch.pairs[0].op, EquiOp::NotDistinct);
    }

    #[test]
    fn eq_or_both_null_extracts_null_safe_pair() {
        let left = EvalRow::new(vec![binding("a", "k", BqType::Int64)]);
        let right = EvalRow::new(vec![binding("b", "k", BqType::Int64)]);
        let eq = Expr::Binary {
            left: Box::new(compound("a", "k")),
            op: BinaryOp::Eq,
            right: Box::new(compound("b", "k")),
        };
        let both_null = Expr::Grouped(Box::new(Expr::Binary {
            left: Box::new(Expr::Is {
                expr: Box::new(compound("A", "K")),
                test: IsTest::Null,
            }),
            op: BinaryOp::And,
            right: Box::new(Expr::Is {
                expr: Box::new(compound("b", "k")),
                test: IsTest::Null,
            }),
        }));
        let constraint = JoinConstraint::On(Box::new(Expr::Binary {
            left: Box::new(eq),
            op: BinaryOp::Or,
            right: Box::new(both_null),
        }));
        let EquiJoinPlan::Conjunctive(branch) = extract_equi_plan(&constraint, &left, &right)
        else {
            panic!("expected conjunctive null-safe plan");
        };
        assert_eq!(branch.pairs.len(), 1);
        assert!(branch.pure_equi);
        assert_eq!(branch.pairs[0].op, EquiOp::NullSafeEq);
    }

    #[test]
    fn or_of_equi_branches_extracts_disjunctive_plan() {
        let left = EvalRow::new(vec![
            binding("a", "id", BqType::Int64),
            binding("a", "s", BqType::String),
        ]);
        let right = EvalRow::new(vec![
            binding("b", "r", BqType::Int64),
            binding("b", "s", BqType::String),
        ]);
        let constraint = JoinConstraint::On(Box::new(Expr::Binary {
            left: Box::new(Expr::Binary {
                left: Box::new(compound("a", "id")),
                op: BinaryOp::Eq,
                right: Box::new(compound("b", "r")),
            }),
            op: BinaryOp::Or,
            right: Box::new(Expr::Binary {
                left: Box::new(compound("a", "s")),
                op: BinaryOp::Eq,
                right: Box::new(compound("b", "s")),
            }),
        }));
        let EquiJoinPlan::Disjunctive { branches, all_pure } =
            extract_equi_plan(&constraint, &left, &right)
        else {
            panic!("expected disjunctive plan");
        };
        assert_eq!(branches.len(), 2);
        assert!(all_pure);
    }

    #[test]
    fn or_with_non_equi_branch_falls_back_to_none() {
        let left = EvalRow::new(vec![binding("a", "id", BqType::Int64)]);
        let right = EvalRow::new(vec![binding("b", "r", BqType::Int64)]);
        let constraint = JoinConstraint::On(Box::new(Expr::Binary {
            left: Box::new(Expr::Binary {
                left: Box::new(compound("a", "id")),
                op: BinaryOp::Eq,
                right: Box::new(compound("b", "r")),
            }),
            op: BinaryOp::Or,
            right: Box::new(Expr::Binary {
                left: Box::new(compound("a", "id")),
                op: BinaryOp::Lt,
                right: Box::new(compound("b", "r")),
            }),
        }));
        assert!(matches!(
            extract_equi_plan(&constraint, &left, &right),
            EquiJoinPlan::None
        ));
    }
}
