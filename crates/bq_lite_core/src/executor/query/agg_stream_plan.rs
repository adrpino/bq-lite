use crate::ast::{
    ArrayAccessKind, BinaryOp, DataTypeAst, Expr, FunctionCall, IsTest, Select, SelectItem, UnaryOp,
};
use crate::error::BqResult;
use crate::executor::context::{EvalRow, ExecContext, RowSchema};
use crate::types::BqType;

use super::agg::expr_has_aggregate;
use super::agg_array::{build_array_agg_spec, ArrayAggOutput, ArrayAggSpec};
use super::agg_builtins::is_aggregate_name;
use super::agg_grouping::expr_eq_gb;
use super::type_infer::infer_expr_type;
use super::window_dedup::expr_idents_in_schema;

#[derive(Clone)]
pub(super) enum StreamAggKind<'a> {
    CountStar,
    Count(&'a Expr),
    CountIf(&'a Expr),
    SumInt(&'a Expr),
    SumFloat(&'a Expr),
    AvgFloat(&'a Expr),
    Min(&'a Expr),
    Max(&'a Expr),
    AnyValue(&'a Expr),
    LogicalAnd(&'a Expr),
    LogicalOr(&'a Expr),
    BitAnd(&'a Expr),
    BitOr(&'a Expr),
    BitXor(&'a Expr),
    ArrayAgg(ArrayAggSpec<'a>),
}

pub(super) enum StreamExpr<'a> {
    GroupKey(usize),
    AggResult(usize),
    Const(&'a Expr),
    Grouped(Box<Self>),
    FieldAccess {
        base: Box<Self>,
        field: &'a str,
    },
    Subscript {
        base: Box<Self>,
        kind: ArrayAccessKind,
        index: Box<Self>,
    },
    Unary {
        op: UnaryOp,
        inner: Box<Self>,
    },
    Binary {
        left: Box<Self>,
        op: BinaryOp,
        right: Box<Self>,
    },
    Is {
        inner: Box<Self>,
        test: IsTest,
    },
    Cast {
        inner: Box<Self>,
        ty: &'a DataTypeAst,
        safe: bool,
    },
    Function {
        call: &'a FunctionCall,
        upper: String,
        args: Vec<Self>,
    },
    Case {
        operand: Option<Box<Self>>,
        whens: Vec<(Self, Self)>,
        else_res: Option<Box<Self>>,
        branch_exprs: Vec<&'a Expr>,
    },
    StructLit(Vec<(Option<String>, Self)>),
}

pub(super) struct StreamPlan<'a> {
    pub slots: Vec<StreamExpr<'a>>,
    pub aggs: Vec<StreamAggKind<'a>>,
}

struct PlanCtx<'ast, 'tmp, 'ctx> {
    group_exprs: &'tmp [&'ast Expr],
    schema: &'tmp RowSchema,
    schema_row: &'tmp EvalRow,
    exec: &'tmp ExecContext<'ctx>,
}

pub(super) fn plan_stream_projection<'a>(
    select: &'a Select,
    group_exprs: &[&'a Expr],
    schema: &RowSchema,
    schema_row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<StreamPlan<'a>>> {
    let mut slots = Vec::with_capacity(select.projection.len());
    let mut aggs = Vec::new();
    let pctx = PlanCtx {
        group_exprs,
        schema,
        schema_row,
        exec: ctx,
    };
    for item in &select.projection {
        let SelectItem::Expr { expr, .. } = item else {
            return Ok(None);
        };
        let Some(compiled) = plan_stream_expr(expr, &pctx, &mut aggs)? else {
            return Ok(None);
        };
        slots.push(compiled);
    }
    Ok(Some(StreamPlan { slots, aggs }))
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Unsupported grouped expression shapes fall back to full grouped executor"
)]
fn plan_stream_expr<'a>(
    expr: &'a Expr,
    pctx: &PlanCtx<'a, '_, '_>,
    aggs: &mut Vec<StreamAggKind<'a>>,
) -> BqResult<Option<StreamExpr<'a>>> {
    if let Some(g_idx) = pctx.group_exprs.iter().position(|ge| expr_eq_gb(ge, expr)) {
        return Ok(Some(StreamExpr::GroupKey(g_idx)));
    }
    match expr {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::PositionalParam(_) | Expr::SystemVar(_) => {
            Ok(Some(StreamExpr::Const(expr)))
        }
        Expr::Grouped(inner) => {
            Ok(plan_stream_expr(inner, pctx, aggs)?.map(|e| StreamExpr::Grouped(Box::new(e))))
        }
        Expr::FieldAccess { expr: inner, field } => {
            if let Some(fused) = try_plan_array_agg_field_extract(inner, &field.value, pctx, aggs)?
            {
                return Ok(Some(fused));
            }
            Ok(
                plan_stream_expr(inner, pctx, aggs)?.map(|base| StreamExpr::FieldAccess {
                    base: Box::new(base),
                    field: &field.value,
                }),
            )
        }
        Expr::Subscript {
            expr: inner,
            kind,
            index,
        } => plan_stream_subscript(inner, *kind, index, pctx, aggs),
        Expr::Unary { op, expr: inner } => {
            Ok(
                plan_stream_expr(inner, pctx, aggs)?.map(|e| StreamExpr::Unary {
                    op: *op,
                    inner: Box::new(e),
                }),
            )
        }
        Expr::Binary { left, op, right } => plan_stream_binary(left, *op, right, pctx, aggs),
        Expr::Is { expr: inner, test } => {
            Ok(
                plan_stream_expr(inner, pctx, aggs)?.map(|e| StreamExpr::Is {
                    inner: Box::new(e),
                    test: *test,
                }),
            )
        }
        Expr::Cast {
            expr: inner,
            ty,
            safe,
            format: None,
            time_zone: None,
        } => Ok(
            plan_stream_expr(inner, pctx, aggs)?.map(|e| StreamExpr::Cast {
                inner: Box::new(e),
                ty,
                safe: *safe,
            }),
        ),
        Expr::Function(fc) => plan_stream_function(fc, pctx, aggs),
        Expr::Case {
            operand,
            whens,
            else_result,
        } => plan_stream_case(
            operand.as_deref(),
            whens,
            else_result.as_deref(),
            pctx,
            aggs,
        ),
        Expr::StructLiteral {
            explicit_type: None,
            fields,
        } => plan_stream_struct(fields, pctx, aggs),
        Expr::CompoundIdent(parts) => Ok(plan_grouped_struct_path(parts, pctx.group_exprs)),
        _ => Ok(None),
    }
}

fn plan_stream_subscript<'a>(
    inner: &'a Expr,
    kind: ArrayAccessKind,
    index: &'a Expr,
    pctx: &PlanCtx<'a, '_, '_>,
    aggs: &mut Vec<StreamAggKind<'a>>,
) -> BqResult<Option<StreamExpr<'a>>> {
    let Some(base) = plan_stream_expr(inner, pctx, aggs)? else {
        return Ok(None);
    };
    let Some(idx_e) = plan_stream_expr(index, pctx, aggs)? else {
        return Ok(None);
    };
    Ok(Some(StreamExpr::Subscript {
        base: Box::new(base),
        kind,
        index: Box::new(idx_e),
    }))
}

fn plan_stream_binary<'a>(
    left: &'a Expr,
    op: BinaryOp,
    right: &'a Expr,
    pctx: &PlanCtx<'a, '_, '_>,
    aggs: &mut Vec<StreamAggKind<'a>>,
) -> BqResult<Option<StreamExpr<'a>>> {
    if matches!(op, BinaryOp::And | BinaryOp::Or) && expr_has_aggregate(right) {
        return Ok(None);
    }
    let Some(l) = plan_stream_expr(left, pctx, aggs)? else {
        return Ok(None);
    };
    let Some(r) = plan_stream_expr(right, pctx, aggs)? else {
        return Ok(None);
    };
    Ok(Some(StreamExpr::Binary {
        left: Box::new(l),
        op,
        right: Box::new(r),
    }))
}

fn plan_stream_struct<'a>(
    fields: &'a [crate::ast::StructFieldExpr],
    pctx: &PlanCtx<'a, '_, '_>,
    aggs: &mut Vec<StreamAggKind<'a>>,
) -> BqResult<Option<StreamExpr<'a>>> {
    let mut out = Vec::with_capacity(fields.len());
    for f in fields {
        let Some(e) = plan_stream_expr(&f.expr, pctx, aggs)? else {
            return Ok(None);
        };
        let name = f
            .name
            .as_ref()
            .map(|n| n.value.clone())
            .or_else(|| crate::executor::evaluator::infer_expr_col_name(&f.expr));
        out.push((name, e));
    }
    Ok(Some(StreamExpr::StructLit(out)))
}

fn plan_grouped_struct_path<'a>(
    parts: &'a [crate::ast::Ident],
    group_exprs: &[&'a Expr],
) -> Option<StreamExpr<'a>> {
    for prefix_len in (1..parts.len()).rev() {
        let prefix = parts.get(..prefix_len)?;
        let key_expr = match prefix {
            [single] => Expr::Ident(single.clone()),
            many => Expr::CompoundIdent(many.to_vec()),
        };
        if let Some(g_idx) = group_exprs.iter().position(|ge| expr_eq_gb(ge, &key_expr)) {
            let mut cur = StreamExpr::GroupKey(g_idx);
            for field in parts.get(prefix_len..).unwrap_or(&[]) {
                cur = StreamExpr::FieldAccess {
                    base: Box::new(cur),
                    field: &field.value,
                };
            }
            return Some(cur);
        }
    }
    None
}

fn plan_stream_case<'a>(
    operand: Option<&'a Expr>,
    whens: &'a [crate::ast::WhenBranch],
    else_result: Option<&'a Expr>,
    pctx: &PlanCtx<'a, '_, '_>,
    aggs: &mut Vec<StreamAggKind<'a>>,
) -> BqResult<Option<StreamExpr<'a>>> {
    if whens.iter().enumerate().any(|(idx, w)| {
        (idx > 0 && expr_has_aggregate(&w.condition)) || expr_has_aggregate(&w.result)
    }) || else_result.is_some_and(expr_has_aggregate)
    {
        return Ok(None);
    }
    let op_plan = match operand {
        Some(e) => match plan_stream_expr(e, pctx, aggs)? {
            Some(p) => Some(Box::new(p)),
            None => return Ok(None),
        },
        None => None,
    };
    let mut planned_whens = Vec::with_capacity(whens.len());
    let mut branch_exprs = Vec::with_capacity(whens.len() + usize::from(else_result.is_some()));
    for w in whens {
        let Some(c) = plan_stream_expr(&w.condition, pctx, aggs)? else {
            return Ok(None);
        };
        let Some(r) = plan_stream_expr(&w.result, pctx, aggs)? else {
            return Ok(None);
        };
        planned_whens.push((c, r));
        branch_exprs.push(&w.result);
    }
    let else_plan = match else_result {
        Some(e) => match plan_stream_expr(e, pctx, aggs)? {
            Some(p) => {
                branch_exprs.push(e);
                Some(Box::new(p))
            }
            None => return Ok(None),
        },
        None => None,
    };
    Ok(Some(StreamExpr::Case {
        operand: op_plan,
        whens: planned_whens,
        else_res: else_plan,
        branch_exprs,
    }))
}

fn plan_stream_function<'a>(
    fc: &'a FunctionCall,
    pctx: &PlanCtx<'a, '_, '_>,
    aggs: &mut Vec<StreamAggKind<'a>>,
) -> BqResult<Option<StreamExpr<'a>>> {
    if fc.over.is_some() {
        return Ok(None);
    }
    let [single] = fc.name.parts.as_slice() else {
        return Ok(None);
    };
    let upper = single.value.to_ascii_uppercase();
    if is_aggregate_name(&upper) {
        let Some(kind) = classify_stream_agg(fc, &upper, pctx.schema, pctx.schema_row, pctx.exec)?
        else {
            return Ok(None);
        };
        let idx = aggs.len();
        aggs.push(kind);
        return Ok(Some(StreamExpr::AggResult(idx)));
    }
    if fc.safe_prefix
        || !crate::executor::scalar::is_scalar_registered(&upper)
        || fc
            .args
            .iter()
            .any(|a| a.name.is_some() || matches!(a.expr, Expr::Lambda { .. }))
        || matches!(
            upper.as_str(),
            "DATE_TRUNC"
                | "DATETIME_TRUNC"
                | "TIMESTAMP_TRUNC"
                | "TIME_TRUNC"
                | "LAST_DAY"
                | "DATE_DIFF"
                | "DATETIME_DIFF"
                | "TIMESTAMP_DIFF"
                | "TIME_DIFF"
                | "DATE_ADD"
                | "DATE_SUB"
                | "RANGE"
        )
    {
        return Ok(None);
    }
    if matches!(upper.as_str(), "IF" | "COALESCE" | "IFNULL")
        && fc
            .args
            .iter()
            .skip(usize::from(upper == "IF"))
            .any(|a| expr_has_aggregate(&a.expr))
    {
        return Ok(None);
    }
    let mut planned_args = Vec::with_capacity(fc.args.len());
    for a in &fc.args {
        let Some(p) = plan_stream_expr(&a.expr, pctx, aggs)? else {
            return Ok(None);
        };
        planned_args.push(p);
    }
    Ok(Some(StreamExpr::Function {
        call: fc,
        upper,
        args: planned_args,
    }))
}

pub(super) fn classify_stream_agg<'a>(
    fc: &'a FunctionCall,
    upper: &str,
    schema: &RowSchema,
    schema_row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<StreamAggKind<'a>>> {
    if fc.over.is_some() || fc.safe_prefix || fc.having.is_some() {
        return Ok(None);
    }
    if upper == "ARRAY_AGG" {
        return classify_stream_array_agg(fc, schema, schema_row, ctx);
    }
    if fc.distinct || !fc.order_by.is_empty() || fc.limit.is_some() || fc.null_handling.is_some() {
        return Ok(None);
    }
    if upper == "COUNT" {
        return Ok(match fc.args.as_slice() {
            [a] if matches!(a.expr, Expr::Star) => Some(StreamAggKind::CountStar),
            [a] if a.name.is_none()
                && !expr_has_aggregate(&a.expr)
                && expr_idents_in_schema(&a.expr, schema) =>
            {
                Some(StreamAggKind::Count(&a.expr))
            }
            _ => None,
        });
    }
    let [arg] = fc.args.as_slice() else {
        return Ok(None);
    };
    if arg.name.is_some()
        || expr_has_aggregate(&arg.expr)
        || !expr_idents_in_schema(&arg.expr, schema)
    {
        return Ok(None);
    }
    let arg_ty = infer_expr_type(&arg.expr, schema_row, ctx);
    let orderable = !matches!(arg_ty, BqType::Array(_) | BqType::Struct(_) | BqType::Json);
    Ok(match (upper, arg_ty) {
        ("COUNTIF", BqType::Bool) => Some(StreamAggKind::CountIf(&arg.expr)),
        ("SUM", BqType::Int64) => Some(StreamAggKind::SumInt(&arg.expr)),
        ("SUM", BqType::Float64) => Some(StreamAggKind::SumFloat(&arg.expr)),
        ("AVG", BqType::Int64 | BqType::Float64) => Some(StreamAggKind::AvgFloat(&arg.expr)),
        ("MIN", _) if orderable => Some(StreamAggKind::Min(&arg.expr)),
        ("MAX", _) if orderable => Some(StreamAggKind::Max(&arg.expr)),
        ("ANY_VALUE", _) => Some(StreamAggKind::AnyValue(&arg.expr)),
        ("LOGICAL_AND", BqType::Bool) => Some(StreamAggKind::LogicalAnd(&arg.expr)),
        ("LOGICAL_OR", BqType::Bool) => Some(StreamAggKind::LogicalOr(&arg.expr)),
        ("BIT_AND", BqType::Int64) => Some(StreamAggKind::BitAnd(&arg.expr)),
        ("BIT_OR", BqType::Int64) => Some(StreamAggKind::BitOr(&arg.expr)),
        ("BIT_XOR", BqType::Int64) => Some(StreamAggKind::BitXor(&arg.expr)),
        _ => None,
    })
}

fn classify_stream_array_agg<'a>(
    fc: &'a FunctionCall,
    schema: &RowSchema,
    schema_row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqResult<Option<StreamAggKind<'a>>> {
    let [arg] = fc.args.as_slice() else {
        return Ok(None);
    };
    if arg.name.is_some()
        || expr_has_aggregate(&arg.expr)
        || !expr_idents_in_schema(&arg.expr, schema)
        || fc
            .order_by
            .iter()
            .any(|ob| expr_has_aggregate(&ob.expr) || !expr_idents_in_schema(&ob.expr, schema))
    {
        return Ok(None);
    }
    if let Some(ref lim) = fc.limit {
        if expr_has_aggregate(lim) || !expr_idents_in_schema(lim, &RowSchema::default()) {
            return Ok(None);
        }
    }
    let spec = build_array_agg_spec(fc, schema_row, ctx)?;
    Ok(Some(StreamAggKind::ArrayAgg(spec)))
}

fn unwrap_grouped(mut e: &Expr) -> &Expr {
    while let Expr::Grouped(inner) = e {
        e = inner;
    }
    e
}

fn try_plan_array_agg_field_extract<'a>(
    inner: &'a Expr,
    field_name: &str,
    pctx: &PlanCtx<'a, '_, '_>,
    aggs: &mut Vec<StreamAggKind<'a>>,
) -> BqResult<Option<StreamExpr<'a>>> {
    let Expr::Subscript {
        expr: arr_expr,
        kind,
        index,
    } = unwrap_grouped(inner)
    else {
        return Ok(None);
    };
    if !matches!(
        kind,
        ArrayAccessKind::SafeOffset | ArrayAccessKind::Offset | ArrayAccessKind::Raw
    ) || !matches!(
        unwrap_grouped(index),
        Expr::Literal(crate::ast::Literal::Int(0))
    ) {
        return Ok(None);
    }
    let Expr::Function(fc) = unwrap_grouped(arr_expr) else {
        return Ok(None);
    };
    let [single] = fc.name.parts.as_slice() else {
        return Ok(None);
    };
    if !single.value.eq_ignore_ascii_case("ARRAY_AGG")
        || fc.over.is_some()
        || fc.safe_prefix
        || fc.having.is_some()
        || fc.distinct
        || fc.order_by.len() != 1
    {
        return Ok(None);
    }
    let Some(StreamAggKind::ArrayAgg(mut spec)) =
        classify_stream_array_agg(fc, pctx.schema, pctx.schema_row, pctx.exec)?
    else {
        return Ok(None);
    };
    if spec.limit != Some(1) {
        return Ok(None);
    }
    let Some((cond_guard, fields)) = extract_if_struct_fields(spec.arg_expr) else {
        return Ok(None);
    };
    let Some(target_field) = fields.iter().find(|f| {
        f.name.as_ref().map_or_else(
            || {
                crate::executor::evaluator::infer_expr_col_name(&f.expr)
                    .is_some_and(|n| n.eq_ignore_ascii_case(field_name))
            },
            |n| n.value.eq_ignore_ascii_case(field_name),
        )
    }) else {
        return Ok(None);
    };
    if !fields
        .iter()
        .all(|f| expr_is_infallible(&f.expr, pctx.schema_row, pctx.exec))
    {
        return Ok(None);
    }
    spec.arg_expr = &target_field.expr;
    spec.cond_guard = cond_guard;
    spec.output = ArrayAggOutput::ScalarDeferred;
    let idx = aggs.len();
    aggs.push(StreamAggKind::ArrayAgg(spec));
    Ok(Some(StreamExpr::AggResult(idx)))
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only StructLiteral and IF(..., StructLiteral, NULL) support field extraction"
)]
fn extract_if_struct_fields(
    expr: &Expr,
) -> Option<(Option<&Expr>, &[crate::ast::StructFieldExpr])> {
    match unwrap_grouped(expr) {
        Expr::StructLiteral {
            explicit_type: None,
            fields,
        } => Some((None, fields)),
        Expr::Function(fc)
            if fc.over.is_none()
                && !fc.safe_prefix
                && fc.name.parts.len() == 1
                && fc
                    .name
                    .parts
                    .first()
                    .is_some_and(|p| p.value.eq_ignore_ascii_case("IF"))
                && fc.args.len() == 3 =>
        {
            let [cond, then_a, else_a] = fc.args.as_slice() else {
                return None;
            };
            if !matches!(
                unwrap_grouped(&else_a.expr),
                Expr::Literal(crate::ast::Literal::Null)
            ) {
                return None;
            }
            if let Expr::StructLiteral {
                explicit_type: None,
                fields,
            } = unwrap_grouped(&then_a.expr)
            {
                Some((Some(&cond.expr), fields))
            } else {
                None
            }
        }
        _ => None,
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Only simple scalar/column/comparison expressions are treated as infallible"
)]
fn expr_is_infallible(expr: &Expr, schema_row: &EvalRow, ctx: &ExecContext<'_>) -> bool {
    match expr {
        Expr::Literal(_) | Expr::Ident(_) => true,
        Expr::Grouped(inner) | Expr::Is { expr: inner, .. } => {
            expr_is_infallible(inner, schema_row, ctx)
        }
        Expr::Unary {
            op: UnaryOp::Not | UnaryOp::Plus,
            expr: inner,
        } => expr_is_infallible(inner, schema_row, ctx),
        Expr::Binary { left, op, right } => {
            if !expr_is_infallible(left, schema_row, ctx)
                || !expr_is_infallible(right, schema_row, ctx)
            {
                return false;
            }
            match op {
                BinaryOp::And | BinaryOp::Or => {
                    matches!(infer_expr_type(left, schema_row, ctx), BqType::Bool)
                        && matches!(infer_expr_type(right, schema_row, ctx), BqType::Bool)
                }
                BinaryOp::Eq
                | BinaryOp::Neq
                | BinaryOp::Lt
                | BinaryOp::Lte
                | BinaryOp::Gt
                | BinaryOp::Gte => {
                    let lt = infer_expr_type(left, schema_row, ctx);
                    let rt = infer_expr_type(right, schema_row, ctx);
                    is_infallible_cmp_ty(&lt) && is_infallible_cmp_ty(&rt)
                }
                _ => false,
            }
        }
        _ => false,
    }
}

const fn is_infallible_cmp_ty(ty: &BqType) -> bool {
    matches!(
        ty,
        BqType::Bool
            | BqType::Int64
            | BqType::Float64
            | BqType::String
            | BqType::Date
            | BqType::Datetime
            | BqType::Time
            | BqType::Timestamp
    )
}
