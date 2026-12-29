use crate::ast::{BinaryOp, Expr, Literal, ObjectName, UnaryOp};
use crate::executor::context::ExecContext;
use crate::executor::evaluator::{
    adapt_literal_types, infer_expr_col_name, lookup_udf_return_type,
};
use crate::types::coercion::common_supertype;
use crate::types::{BqType, RangeElementType, StructField};

use super::schema::{infer_query_columns, resolve_struct_type_for_name, struct_field_ty};
use crate::executor::context::EvalRow;

fn infer_ident_or_range_var_type(name: &str, row: &EvalRow) -> Option<BqType> {
    match row.resolve_ident(name) {
        Ok(Some(binding)) => {
            let owns_col = binding.is_range_var
                || binding
                    .qualifier
                    .is_some_and(|q| q.eq_ignore_ascii_case(name));
            if !owns_col {
                if let Some(rv_ty) = row.resolve_range_var_type(name) {
                    return Some(rv_ty);
                }
            }
            Some(binding.ty.clone())
        }
        Ok(None) | Err(_) => row.resolve_range_var_type(name),
    }
}

pub(in crate::executor) fn infer_expr_type(
    expr: &Expr,
    row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqType {
    match expr {
        Expr::Literal(lit) => infer_literal_type(lit),
        Expr::Ident(id) => infer_ident_or_range_var_type(&id.value, row)
            .or_else(|| {
                let key = id.value.to_ascii_lowercase();
                let declared = ctx.var_types.get(&key).cloned();
                declared.or_else(|| ctx.vars.get(&key).and_then(|v| v.infer_type().ok()))
            })
            .or_else(|| {
                ctx.outer_rows.iter().rev().find_map(|outer| {
                    let found = infer_ident_or_range_var_type(&id.value, outer.row);
                    if found.is_some() {
                        outer.mark_touched();
                    }
                    found
                })
            })
            .unwrap_or(BqType::UntypedNull),
        Expr::CompoundIdent(parts) => {
            let obj = ObjectName::new(parts.clone());
            resolve_struct_type_for_name(&obj, row).unwrap_or(BqType::UntypedNull)
        }
        Expr::Parameter(name) => ctx
            .resolve_param(name)
            .and_then(|v| v.infer_type().ok())
            .unwrap_or(BqType::UntypedNull),
        Expr::PositionalParam(idx) => ctx
            .positional_params
            .get(idx.saturating_sub(1))
            .and_then(|v| v.infer_type().ok())
            .unwrap_or(BqType::UntypedNull),
        Expr::SystemVar(_) => BqType::String,
        Expr::Grouped(inner) => infer_expr_type(inner, row, ctx),
        Expr::Unary { op, expr: inner } => match op {
            UnaryOp::Not => BqType::Bool,
            UnaryOp::Plus | UnaryOp::Minus | UnaryOp::BitNot => infer_expr_type(inner, row, ctx),
        },
        Expr::Binary { left, op, right } => infer_binary_type(*op, left, right, row, ctx),
        Expr::Is { .. }
        | Expr::Between { .. }
        | Expr::Like { .. }
        | Expr::LikeQuantified { .. }
        | Expr::In { .. }
        | Expr::Exists(_) => BqType::Bool,
        Expr::Cast { ty, .. } => ty.to_bq_type().unwrap_or(BqType::String),
        Expr::Extract { part, .. } => match part.value.to_ascii_uppercase().as_str() {
            "DATE" => BqType::Date,
            "TIME" => BqType::Time,
            "DATETIME" => BqType::Datetime,
            _ => BqType::Int64,
        },
        Expr::Interval { .. } => BqType::Interval,
        Expr::Case { .. }
        | Expr::ArrayLiteral { .. }
        | Expr::StructLiteral { .. }
        | Expr::FieldAccess { .. }
        | Expr::Subscript { .. }
        | Expr::RangeLiteral { .. }
        | Expr::Function(_)
        | Expr::Subquery(_)
        | Expr::ArraySubquery(_)
        | Expr::Star
        | Expr::QualifiedStar(_)
        | Expr::ExprStar(_)
        | Expr::WithExpr { .. }
        | Expr::Lambda { .. } => infer_complex_expr_type(expr, row, ctx),
    }
}

const fn infer_literal_type(lit: &Literal) -> BqType {
    match lit {
        Literal::Null => BqType::UntypedNull,
        Literal::Bool(_) => BqType::Bool,
        Literal::Int(_) => BqType::Int64,
        Literal::Float(_) | Literal::LongFloat(_) => BqType::Float64,
        Literal::Numeric(_) => BqType::Numeric,
        Literal::BigNumeric(_) => BqType::BigNumeric,
        Literal::String(_) => BqType::String,
        Literal::Bytes(_) => BqType::Bytes,
        Literal::Date(_) => BqType::Date,
        Literal::Datetime(_) => BqType::Datetime,
        Literal::Time(_) => BqType::Time,
        Literal::Timestamp(_) => BqType::Timestamp,
        Literal::Json(_) => BqType::Json,
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "Simple expression variants are handled directly in infer_expr_type"
)]
fn infer_complex_expr_type(expr: &Expr, row: &EvalRow, ctx: &ExecContext<'_>) -> BqType {
    match expr {
        Expr::Case {
            whens, else_result, ..
        } => {
            let results = whens
                .iter()
                .map(|w| &w.result)
                .chain(else_result.iter().map(AsRef::as_ref));
            infer_supertype(results, row, ctx).unwrap_or(BqType::UntypedNull)
        }
        Expr::ArrayLiteral {
            elem_type,
            elements,
        } => {
            let el = elem_type
                .as_ref()
                .and_then(|t| t.to_bq_type().ok())
                .unwrap_or_else(|| {
                    infer_supertype(elements.iter(), row, ctx).unwrap_or(BqType::UntypedNull)
                });
            BqType::array(el).unwrap_or(BqType::UntypedNull)
        }
        Expr::StructLiteral {
            explicit_type,
            fields,
        } => infer_struct_literal_type(explicit_type.as_ref(), fields, row, ctx),
        Expr::FieldAccess { expr: inner, field } => {
            let base = infer_expr_type(inner, row, ctx);
            if base == BqType::Json {
                return BqType::Json;
            }
            struct_field_ty(&base, &field.value).unwrap_or(BqType::UntypedNull)
        }
        Expr::Subscript { expr: inner, .. } => match infer_expr_type(inner, row, ctx) {
            BqType::Array(el) => *el,
            BqType::Json => BqType::Json,
            _ => BqType::UntypedNull,
        },
        Expr::RangeLiteral { elem_type, .. } => match elem_type.to_bq_type() {
            Ok(BqType::Date) => BqType::Range(RangeElementType::Date),
            Ok(BqType::Datetime) => BqType::Range(RangeElementType::Datetime),
            Ok(BqType::Timestamp) => BqType::Range(RangeElementType::Timestamp),
            Ok(BqType::Range(rt)) => BqType::Range(rt),
            _ => BqType::UntypedNull,
        },
        Expr::Function(call) => infer_fn_type(call, row, ctx),
        Expr::Subquery(q) => infer_query_columns(q, ctx)
            .ok()
            .and_then(|c| c.into_iter().next().map(|x| x.ty))
            .unwrap_or(BqType::UntypedNull),
        Expr::ArraySubquery(q) => {
            let el = infer_query_columns(q, ctx)
                .ok()
                .and_then(|c| c.into_iter().next().map(|x| x.ty))
                .unwrap_or(BqType::UntypedNull);
            BqType::array(el).unwrap_or(BqType::UntypedNull)
        }
        _ => BqType::UntypedNull,
    }
}

fn infer_struct_literal_type(
    explicit_type: Option<&crate::ast::DataTypeAst>,
    fields: &[crate::ast::StructFieldExpr],
    row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqType {
    explicit_type
        .and_then(|t| t.to_bq_type().ok())
        .unwrap_or_else(|| {
            let sf = fields
                .iter()
                .map(|f| {
                    let fname = f
                        .name
                        .as_ref()
                        .map(|n| n.value.clone())
                        .or_else(|| infer_expr_col_name(&f.expr));
                    let fty = infer_expr_type(&f.expr, row, ctx);
                    fname.map_or_else(
                        || StructField::anonymous(fty.clone()),
                        |n| StructField::named(n, fty.clone()),
                    )
                })
                .collect();
            BqType::Struct(sf)
        })
}

/// Common type of several expressions; decimal literals adapt to `NUMERIC` and `BIGNUMERIC`.
fn infer_supertype<'a>(
    exprs: impl Iterator<Item = &'a Expr> + Clone,
    row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> Option<BqType> {
    let mut tys: Vec<BqType> = exprs
        .clone()
        .map(|e| infer_expr_type(e, row, ctx))
        .collect();
    adapt_literal_types(exprs, &mut tys);
    common_supertype(&tys).ok()
}

fn infer_binary_type(
    op: BinaryOp,
    left: &Expr,
    right: &Expr,
    row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqType {
    match op {
        BinaryOp::And
        | BinaryOp::Or
        | BinaryOp::Eq
        | BinaryOp::Neq
        | BinaryOp::Lt
        | BinaryOp::Lte
        | BinaryOp::Gt
        | BinaryOp::Gte
        | BinaryOp::IsDistinctFrom
        | BinaryOp::IsNotDistinctFrom => BqType::Bool,
        BinaryOp::Div => {
            let lt = infer_expr_type(left, row, ctx);
            let rt = infer_expr_type(right, row, ctx);
            if matches!(lt, BqType::Int64) && matches!(rt, BqType::Int64) {
                BqType::Float64
            } else {
                infer_supertype([left, right].into_iter(), row, ctx).unwrap_or(BqType::Float64)
            }
        }
        BinaryOp::Add
        | BinaryOp::Sub
        | BinaryOp::Mul
        | BinaryOp::Concat
        | BinaryOp::BitAnd
        | BinaryOp::BitOr
        | BinaryOp::BitXor
        | BinaryOp::ShiftLeft
        | BinaryOp::ShiftRight => {
            let lt = infer_expr_type(left, row, ctx);
            let rt = infer_expr_type(right, row, ctx);
            match (op, &lt, &rt) {
                (BinaryOp::Add | BinaryOp::Sub, BqType::Date, BqType::Int64)
                | (BinaryOp::Add, BqType::Int64, BqType::Date) => BqType::Date,
                _ => infer_supertype([left, right].into_iter(), row, ctx)
                    .unwrap_or(BqType::UntypedNull),
            }
        }
    }
}

fn infer_fn_type(call: &crate::ast::FunctionCall, row: &EvalRow, ctx: &ExecContext<'_>) -> BqType {
    let upper = call.name.normalized_parts().join(".").to_ascii_uppercase();
    if upper == "COLLATE" {
        let removes = matches!(
            call.args.get(1).map(|arg| &arg.expr),
            Some(Expr::Literal(Literal::String(name))) if name.is_empty()
        );
        return if removes {
            BqType::String
        } else {
            BqType::StringCi
        };
    }
    let ty = infer_plain_fn_type(&upper, call, row, ctx);
    let is_list = matches!(&ty, BqType::Array(elem) if **elem == BqType::String);
    let is_text = is_list || ty == BqType::String;
    let has_collation = is_text
        && crate::executor::scalar::keeps_collation(&upper)
        && call
            .args
            .iter()
            .any(|arg| is_collated(&infer_expr_type(&arg.expr, row, ctx)));
    match (has_collation, is_list) {
        (false, _) => ty,
        (true, false) => BqType::StringCi,
        (true, true) => BqType::Array(Box::new(BqType::StringCi)),
    }
}

fn is_collated(ty: &BqType) -> bool {
    *ty == BqType::StringCi || matches!(ty, BqType::Array(elem) if **elem == BqType::StringCi)
}

fn infer_plain_fn_type(
    upper: &str,
    call: &crate::ast::FunctionCall,
    row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqType {
    if let Some(fixed) = infer_fixed_fn_type(upper) {
        return fixed;
    }
    match upper {
        "SUM" | "MIN" | "MAX" | "ANY_VALUE" | "FIRST_VALUE" | "LAST_VALUE" | "NTH_VALUE"
        | "LAG" | "LEAD" | "SAFE_NEGATE" | "ARRAY_REVERSE" | "ARRAY_SLICE" | "ARRAY_FILTER"
        | "RANGE_INTERSECT" | "MAX_BY" | "MIN_BY" | "PERCENTILE_DISC" => call
            .args
            .first()
            .map_or(BqType::UntypedNull, |a| infer_expr_type(&a.expr, row, ctx)),
        "ABS" | "SIGN" => call
            .args
            .first()
            .map(|a| infer_expr_type(&a.expr, row, ctx))
            .filter(|ty| *ty != BqType::UntypedNull)
            .unwrap_or(BqType::Int64),
        "ERROR" => BqType::UntypedNull,
        "ROUND" | "TRUNC" | "AVG" | "CEIL" | "CEILING" | "FLOOR" | "SQRT" | "CBRT" | "EXP"
        | "LN" | "LOG" | "LOG10" | "POW" | "POWER" | "SAFE_DIVIDE" => {
            infer_supertype(call.args.iter().map(|a| &a.expr), row, ctx)
                .filter(|ty| matches!(ty, BqType::Numeric | BqType::BigNumeric))
                .unwrap_or(BqType::Float64)
        }
        "TIMESTAMP_ADD" | "TIMESTAMP_SUB" | "TIMESTAMP_TRUNC" | "RANGE" | "IFNULL" | "NULLIF"
        | "IF" | "COALESCE" | "ARRAY_AGG" | "APPROX_QUANTILES" | "GREATEST" | "LEAST"
        | "SAFE_ADD" | "SAFE_SUBTRACT" | "SAFE_MULTIPLY" | "DIV" | "MOD" | "ARRAY_CONCAT"
        | "ARRAY_FIRST" | "ARRAY_LAST" | "GENERATE_ARRAY" | "RANGE_START" | "RANGE_END"
        | "JSON_QUERY" | "JSON_EXTRACT" | "JSON_QUERY_ARRAY" | "JSON_EXTRACT_ARRAY" | "SPLIT"
        | "APPROX_TOP_COUNT" | "APPROX_TOP_SUM" => infer_polymorphic_fn_type(upper, call, row, ctx),
        _ => lookup_udf_return_type(call, row, ctx).unwrap_or(BqType::String),
    }
}

fn infer_fixed_fn_type(upper: &str) -> Option<BqType> {
    if let Some(ty) = infer_fixed_scalar_type(upper) {
        return Some(ty);
    }
    match upper {
        "DATE"
        | "CURRENT_DATE"
        | "DATE_ADD"
        | "DATE_SUB"
        | "DATE_TRUNC"
        | "DATE_BUCKET"
        | "LAST_DAY"
        | "PARSE_DATE"
        | "DATE_FROM_UNIX_DATE" => Some(BqType::Date),
        "DATETIME" | "CURRENT_DATETIME" | "DATETIME_ADD" | "DATETIME_SUB" | "DATETIME_TRUNC"
        | "DATETIME_BUCKET" | "PARSE_DATETIME" => Some(BqType::Datetime),
        "TIME" | "CURRENT_TIME" | "TIME_ADD" | "TIME_SUB" | "TIME_TRUNC" | "PARSE_TIME" => {
            Some(BqType::Time)
        }
        "TIMESTAMP" | "CURRENT_TIMESTAMP" | "TIMESTAMP_BUCKET" | "PARSE_TIMESTAMP"
        | "TIMESTAMP_SECONDS" | "TIMESTAMP_MILLIS" | "TIMESTAMP_MICROS" => Some(BqType::Timestamp),
        "MAKE_INTERVAL" | "JUSTIFY_DAYS" | "JUSTIFY_HOURS" | "JUSTIFY_INTERVAL" => {
            Some(BqType::Interval)
        }
        "MD5"
        | "SHA1"
        | "SHA256"
        | "SHA512"
        | "FROM_BASE64"
        | "FROM_HEX"
        | "FROM_BASE32"
        | "HLL_COUNT.INIT"
        | "HLL_COUNT.MERGE_PARTIAL"
        | "NET.IPV4_FROM_INT64"
        | "CODE_POINTS_TO_BYTES"
        | "NET.IP_FROM_STRING"
        | "NET.SAFE_IP_FROM_STRING" => Some(BqType::Bytes),
        "PARSE_JSON" | "TO_JSON" | "JSON_OBJECT" | "JSON_ARRAY" | "JSON_SET" | "JSON_REMOVE"
        | "JSON_STRIP_NULLS" => Some(BqType::Json),
        "ST_GEOGPOINT" | "ST_GEOGFROMTEXT" => Some(BqType::Geography),
        "JSON_KEYS" | "JSON_VALUE_ARRAY" | "JSON_EXTRACT_STRING_ARRAY" | "REGEXP_EXTRACT_ALL" => {
            BqType::array(BqType::String).ok()
        }
        "TO_CODE_POINTS" => BqType::array(BqType::Int64).ok(),
        "GENERATE_DATE_ARRAY" => BqType::array(BqType::Date).ok(),
        _ => None,
    }
}

fn infer_fixed_scalar_type(upper: &str) -> Option<BqType> {
    match upper {
        "COUNT"
        | "COUNTIF"
        | "APPROX_COUNT_DISTINCT"
        | "BIT_AND"
        | "BIT_OR"
        | "BIT_XOR"
        | "GROUPING"
        | "ROW_NUMBER"
        | "RANK"
        | "DENSE_RANK"
        | "NTILE"
        | "LENGTH"
        | "CHAR_LENGTH"
        | "BYTE_LENGTH"
        | "OCTET_LENGTH"
        | "ASCII"
        | "UNICODE"
        | "STRPOS"
        | "INSTR"
        | "REGEXP_INSTR"
        | "ARRAY_LENGTH"
        | "UNIX_SECONDS"
        | "UNIX_MILLIS"
        | "UNIX_MICROS"
        | "UNIX_DATE"
        | "DATE_DIFF"
        | "DATETIME_DIFF"
        | "TIMESTAMP_DIFF"
        | "TIME_DIFF"
        | "FARM_FINGERPRINT"
        | "RANGE_BUCKET"
        | "EDIT_DISTANCE"
        | "LAX_INT64"
        | "NET.IPV4_TO_INT64"
        | "HLL_COUNT.EXTRACT"
        | "HLL_COUNT.MERGE"
        | "INT64" => Some(BqType::Int64),
        "PERCENT_RANK" | "CUME_DIST" | "IEEE_DIVIDE" | "RAND" | "COT" | "COTH" | "CSC" | "CSCH"
        | "SEC" | "SECH" | "DEGREES" | "RADIANS" | "STDDEV" | "STDDEV_POP" | "STDDEV_SAMP"
        | "VARIANCE" | "VAR_POP" | "VAR_SAMP" | "CORR" | "COVAR_POP" | "COVAR_SAMP"
        | "ST_DISTANCE" | "FLOAT64" | "LAX_FLOAT64" | "PERCENTILE_CONT" | "ACOS" | "ACOSH"
        | "ASIN" | "ASINH" | "ATAN" | "ATAN2" | "ATANH" | "COS" | "COSH" | "SIN" | "SINH"
        | "TAN" | "TANH" => Some(BqType::Float64),
        "LOGICAL_AND" | "LOGICAL_OR" | "STARTS_WITH" | "ENDS_WITH" | "REGEXP_CONTAINS"
        | "RANGE_CONTAINS" | "RANGE_OVERLAPS" | "ST_CONTAINS" | "ST_WITHIN" | "SEARCH" | "BOOL"
        | "LAX_BOOL" | "CONTAINS_SUBSTR" => Some(BqType::Bool),
        _ => None,
    }
}

fn infer_polymorphic_fn_type(
    upper: &str,
    call: &crate::ast::FunctionCall,
    row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqType {
    let first_type = || {
        let first = call.args.first();
        first.map_or(BqType::UntypedNull, |a| infer_expr_type(&a.expr, row, ctx))
    };
    match upper {
        "IFNULL" | "NULLIF" | "DIV" | "MOD" | "SAFE_ADD" | "SAFE_SUBTRACT" | "SAFE_MULTIPLY" => {
            infer_supertype(call.args.iter().take(2).map(|a| &a.expr), row, ctx)
                .unwrap_or(BqType::UntypedNull)
        }
        "RANGE" => match infer_supertype(call.args.iter().map(|a| &a.expr), row, ctx) {
            Some(BqType::Date) => BqType::Range(RangeElementType::Date),
            Some(BqType::Datetime) => BqType::Range(RangeElementType::Datetime),
            Some(BqType::Timestamp) => BqType::Range(RangeElementType::Timestamp),
            _ => BqType::UntypedNull,
        },
        "IF" => infer_supertype(call.args.iter().skip(1).map(|a| &a.expr), row, ctx)
            .unwrap_or(BqType::UntypedNull),
        "COALESCE" | "GREATEST" | "LEAST" | "ARRAY_CONCAT" => {
            infer_supertype(call.args.iter().map(|a| &a.expr), row, ctx)
                .unwrap_or(BqType::UntypedNull)
        }
        "ARRAY_AGG" | "APPROX_QUANTILES" => {
            let el = first_type();
            BqType::array(el).unwrap_or(BqType::UntypedNull)
        }
        "APPROX_TOP_COUNT" | "APPROX_TOP_SUM" => {
            let arg_ty = |idx: usize| {
                call.args
                    .get(idx)
                    .map_or(BqType::UntypedNull, |a| infer_expr_type(&a.expr, row, ctx))
            };
            let total = match upper {
                "APPROX_TOP_COUNT" => StructField::named("count", BqType::Int64),
                _ => StructField::named("sum", arg_ty(1)),
            };
            let fields = vec![StructField::named("value", arg_ty(0)), total];
            BqType::array(BqType::Struct(fields)).unwrap_or(BqType::UntypedNull)
        }
        "TIMESTAMP_ADD" | "TIMESTAMP_SUB" | "TIMESTAMP_TRUNC" => {
            match call
                .args
                .first()
                .map(|a| infer_expr_type(&a.expr, row, ctx))
            {
                Some(BqType::Date | BqType::Datetime) => BqType::Datetime,
                _ => BqType::Timestamp,
            }
        }
        "ARRAY_FIRST" | "ARRAY_LAST" => {
            if let BqType::Array(el) = first_type() {
                *el
            } else {
                BqType::UntypedNull
            }
        }
        "GENERATE_ARRAY" => {
            let el = infer_supertype(call.args.iter().map(|a| &a.expr), row, ctx)
                .unwrap_or(BqType::Int64);
            let elem = if matches!(el, BqType::UntypedNull) {
                BqType::Int64
            } else {
                el
            };
            BqType::array(elem).unwrap_or(BqType::UntypedNull)
        }
        "RANGE_START" | "RANGE_END" => {
            if let BqType::Range(r) = first_type() {
                r.to_bq_type()
            } else {
                BqType::UntypedNull
            }
        }
        "JSON_QUERY" | "JSON_EXTRACT" | "JSON_QUERY_ARRAY" | "JSON_EXTRACT_ARRAY" | "SPLIT" => {
            infer_json_or_split_type(upper, call, row, ctx)
        }
        _ => BqType::UntypedNull,
    }
}

fn infer_json_or_split_type(
    upper: &str,
    call: &crate::ast::FunctionCall,
    row: &EvalRow,
    ctx: &ExecContext<'_>,
) -> BqType {
    let arg0 = call
        .args
        .first()
        .map_or(BqType::String, |a| infer_expr_type(&a.expr, row, ctx));
    match upper {
        "JSON_QUERY" | "JSON_EXTRACT" => {
            if matches!(arg0, BqType::Json) {
                BqType::Json
            } else {
                BqType::String
            }
        }
        "JSON_QUERY_ARRAY" | "JSON_EXTRACT_ARRAY" => {
            let elem = if matches!(arg0, BqType::Json) {
                BqType::Json
            } else {
                BqType::String
            };
            BqType::array(elem).unwrap_or(BqType::UntypedNull)
        }
        "SPLIT" => {
            let elem = if matches!(arg0, BqType::Bytes) {
                BqType::Bytes
            } else {
                BqType::String
            };
            BqType::array(elem).unwrap_or(BqType::UntypedNull)
        }
        _ => BqType::UntypedNull,
    }
}
