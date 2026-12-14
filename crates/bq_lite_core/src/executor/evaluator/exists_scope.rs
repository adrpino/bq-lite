use crate::ast::{BinaryOp, Expr, Ident, InTarget};
use crate::executor::context::{ExecContext, RowSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExprScope {
    Constant,
    InnerOnly,
    OuterOnly,
    Mixed,
    Unsupported,
}

impl ExprScope {
    const fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unsupported, _) | (_, Self::Unsupported) => Self::Unsupported,
            (Self::Mixed, _)
            | (_, Self::Mixed)
            | (Self::InnerOnly, Self::OuterOnly)
            | (Self::OuterOnly, Self::InnerOnly) => Self::Mixed,
            (Self::Constant, x) | (x, Self::Constant) => x,
            (Self::InnerOnly, Self::InnerOnly) => Self::InnerOnly,
            (Self::OuterOnly, Self::OuterOnly) => Self::OuterOnly,
        }
    }
}

#[derive(Clone, Copy)]
struct ScopeEnv<'a> {
    inner: &'a RowSchema,
    outer: &'a RowSchema,
    ctx: &'a ExecContext<'a>,
}

pub(super) struct SplitPredicates {
    pub(super) inner_filters: Vec<Expr>,
    pub(super) eq_pairs: Vec<(Expr, Expr)>,
    pub(super) outer_filters: Vec<Expr>,
    pub(super) residual_filters: Vec<Expr>,
}

pub(super) fn unwrap_grouped(mut expr: &Expr) -> &Expr {
    while let Expr::Grouped(inner) = expr {
        expr = inner;
    }
    expr
}

fn collect_and_conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    let unwrapped = unwrap_grouped(expr);
    if let Expr::Binary {
        left,
        op: BinaryOp::And,
        right,
    } = unwrapped
    {
        collect_and_conjuncts(left, out);
        collect_and_conjuncts(right, out);
    } else {
        out.push(unwrapped);
    }
}

pub(super) fn split_where_predicates(
    where_expr: &Expr,
    inner_schema: &RowSchema,
    outer_schema: &RowSchema,
    ctx: &ExecContext<'_>,
) -> Option<SplitPredicates> {
    let env = ScopeEnv {
        inner: inner_schema,
        outer: outer_schema,
        ctx,
    };
    let mut conjuncts = Vec::new();
    collect_and_conjuncts(where_expr, &mut conjuncts);
    let mut split = SplitPredicates {
        inner_filters: Vec::new(),
        eq_pairs: Vec::new(),
        outer_filters: Vec::new(),
        residual_filters: Vec::new(),
    };
    for conj in conjuncts {
        if let Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } = conj
        {
            match (env.classify(left), env.classify(right)) {
                (ExprScope::Unsupported, _) | (_, ExprScope::Unsupported) => return None,
                (ExprScope::InnerOnly, ExprScope::OuterOnly) => {
                    split
                        .eq_pairs
                        .push((left.as_ref().clone(), right.as_ref().clone()));
                    continue;
                }
                (ExprScope::OuterOnly, ExprScope::InnerOnly) => {
                    split
                        .eq_pairs
                        .push((right.as_ref().clone(), left.as_ref().clone()));
                    continue;
                }
                _ => {}
            }
        }
        match env.classify(conj) {
            ExprScope::Constant | ExprScope::InnerOnly => split.inner_filters.push(conj.clone()),
            ExprScope::OuterOnly => split.outer_filters.push(conj.clone()),
            ExprScope::Mixed => split.residual_filters.push(conj.clone()),
            ExprScope::Unsupported => return None,
        }
    }
    Some(split)
}

pub(super) fn expr_is_inner_or_const(
    expr: &Expr,
    inner_schema: &RowSchema,
    outer_schema: &RowSchema,
    ctx: &ExecContext<'_>,
    select_alias: Option<&str>,
) -> bool {
    if let Some(alias) = select_alias {
        if let Expr::Ident(id) = unwrap_grouped(expr) {
            if id.value.eq_ignore_ascii_case(alias) {
                return true;
            }
        }
    }
    let env = ScopeEnv {
        inner: inner_schema,
        outer: outer_schema,
        ctx,
    };
    matches!(
        env.classify(expr),
        ExprScope::Constant | ExprScope::InnerOnly
    )
}

pub(super) fn expr_is_const(
    expr: &Expr,
    inner_schema: &RowSchema,
    outer_schema: &RowSchema,
    ctx: &ExecContext<'_>,
) -> bool {
    let env = ScopeEnv {
        inner: inner_schema,
        outer: outer_schema,
        ctx,
    };
    matches!(env.classify(expr), ExprScope::Constant)
}

fn schema_matches_ident(schema: &RowSchema, name: &str) -> bool {
    if !matches!(schema.lookup_ident_slot(name), Ok(None)) {
        return true;
    }
    schema.cols.iter().any(|c| {
        c.qualifier
            .as_deref()
            .is_some_and(|q| q.eq_ignore_ascii_case(name))
    })
}

fn is_impure_fn_name(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "RAND" | "GENERATE_UUID" | "ERROR" | "SESSION_USER"
    )
}

impl ScopeEnv<'_> {
    fn classify_ident(self, name: &str) -> ExprScope {
        if schema_matches_ident(self.inner, name) {
            return ExprScope::InnerOnly;
        }
        if self.ctx.vars.contains_key(&name.to_ascii_lowercase())
            || self.ctx.catalog.get_constant(name).is_some()
            || matches!(
                name.to_ascii_uppercase().as_str(),
                "CURRENT_DATE" | "CURRENT_DATETIME" | "CURRENT_TIME" | "CURRENT_TIMESTAMP"
            )
        {
            return ExprScope::Constant;
        }
        if schema_matches_ident(self.outer, name) {
            return ExprScope::OuterOnly;
        }
        ExprScope::Unsupported
    }

    fn classify_compound_ident(self, parts: &[Ident]) -> ExprScope {
        let Some(first) = parts.first() else {
            return ExprScope::Unsupported;
        };
        if let Some(second) = parts.get(1) {
            if self
                .inner
                .lookup_qualified_slot(&first.value, &second.value)
                .is_some()
            {
                return ExprScope::InnerOnly;
            }
            if self
                .outer
                .lookup_qualified_slot(&first.value, &second.value)
                .is_some()
            {
                return ExprScope::OuterOnly;
            }
        }
        self.classify_ident(&first.value)
    }

    fn classify_opt(self, base: ExprScope, opt: Option<&Expr>) -> ExprScope {
        opt.map_or(base, |e| base.combine(self.classify(e)))
    }

    fn classify_in_target(self, base: ExprScope, target: &InTarget) -> ExprScope {
        match target {
            InTarget::List(list) => list
                .iter()
                .fold(base, |acc, e| acc.combine(self.classify(e))),
            InTarget::Unnest(u) => base.combine(self.classify(u)),
            InTarget::Subquery(_) => ExprScope::Unsupported,
        }
    }

    fn classify_case(
        self,
        operand: Option<&Expr>,
        whens: &[crate::ast::WhenBranch],
        else_result: Option<&Expr>,
    ) -> ExprScope {
        let mut s = self.classify_opt(ExprScope::Constant, operand);
        for w in whens {
            s = s
                .combine(self.classify(&w.condition))
                .combine(self.classify(&w.result));
        }
        self.classify_opt(s, else_result)
    }

    fn classify_fn(self, fc: &crate::ast::FunctionCall) -> ExprScope {
        let fn_name = fc.name.parts.last().map_or("", |id| id.value.as_str());
        if fc.over.is_some() || is_impure_fn_name(fn_name) {
            return ExprScope::Unsupported;
        }
        let mut scope = fc.args.iter().fold(ExprScope::Constant, |acc, a| {
            let arg_scope = if matches!(unwrap_grouped(&a.expr), Expr::Star) {
                ExprScope::InnerOnly
            } else {
                self.classify(&a.expr)
            };
            acc.combine(arg_scope)
        });
        for ob in &fc.order_by {
            scope = scope.combine(self.classify(&ob.expr));
        }
        if let Some(ref lim) = fc.limit {
            scope = scope.combine(self.classify(lim));
        }
        if let Some((_, ref having_expr)) = fc.having {
            scope = scope.combine(self.classify(having_expr));
        }
        scope
    }

    fn classify(self, expr: &Expr) -> ExprScope {
        match expr {
            Expr::Literal(_)
            | Expr::Parameter(_)
            | Expr::PositionalParam(_)
            | Expr::SystemVar(_) => ExprScope::Constant,
            Expr::Ident(id) => self.classify_ident(&id.value),
            Expr::CompoundIdent(parts) => self.classify_compound_ident(parts),
            Expr::Grouped(e)
            | Expr::Unary { expr: e, .. }
            | Expr::Is { expr: e, .. }
            | Expr::FieldAccess { expr: e, .. }
            | Expr::Interval { value: e, .. } => self.classify(e),
            Expr::Binary {
                left: a, right: b, ..
            }
            | Expr::Like {
                expr: a,
                pattern: b,
                ..
            }
            | Expr::Subscript {
                expr: a, index: b, ..
            }
            | Expr::RangeLiteral {
                start: a, end: b, ..
            } => self.classify(a).combine(self.classify(b)),
            Expr::Between {
                expr: e, low, high, ..
            } => self
                .classify(e)
                .combine(self.classify(low))
                .combine(self.classify(high)),
            Expr::In {
                expr: e, target, ..
            }
            | Expr::LikeQuantified {
                expr: e, target, ..
            } => self.classify_in_target(self.classify(e), target),
            Expr::Cast {
                expr: e,
                format,
                time_zone,
                ..
            } => {
                let s = self.classify_opt(self.classify(e), format.as_deref());
                self.classify_opt(s, time_zone.as_deref())
            }
            Expr::Extract {
                expr: e, time_zone, ..
            } => self.classify_opt(self.classify(e), time_zone.as_deref()),
            Expr::Case {
                operand,
                whens,
                else_result,
            } => self.classify_case(operand.as_deref(), whens, else_result.as_deref()),
            Expr::Function(fc) => self.classify_fn(fc),
            Expr::ArrayLiteral { elements, .. } => elements
                .iter()
                .fold(ExprScope::Constant, |acc, e| acc.combine(self.classify(e))),
            Expr::StructLiteral { fields, .. } => {
                fields.iter().fold(ExprScope::Constant, |acc, f| {
                    acc.combine(self.classify(&f.expr))
                })
            }
            Expr::Star
            | Expr::QualifiedStar(_)
            | Expr::ExprStar(_)
            | Expr::WithExpr { .. }
            | Expr::ArraySubquery(_)
            | Expr::Lambda { .. }
            | Expr::Exists(_)
            | Expr::Subquery(_) => ExprScope::Unsupported,
        }
    }
}
