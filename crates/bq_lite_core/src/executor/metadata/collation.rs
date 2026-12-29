//! The collation of columns in `INFORMATION_SCHEMA`.

use super::binding;
use crate::executor::context::RowBinding;
use crate::types::collation::UND_CI;
use crate::types::{BqType, BqValue};

/// `collation_name`: only `STRING` and `ARRAY<STRING>` have one. `BigQuery` gives the text `NULL`
/// for the others.
pub(super) fn name_binding(qual: &str, ty: &BqType) -> RowBinding {
    let text = if let BqType::Array(elem) = ty {
        elem
    } else {
        ty
    };
    let name = if *text == BqType::StringCi {
        UND_CI
    } else {
        "NULL"
    };
    binding(
        qual,
        "collation_name",
        BqType::String,
        BqValue::String(name.to_owned()),
    )
}

/// The type in a `CREATE TABLE` statement, with `COLLATE`.
pub(super) fn ddl_type(ty: &BqType) -> String {
    if *ty == BqType::StringCi {
        return format!("STRING COLLATE '{UND_CI}'");
    }
    if let BqType::Array(elem) = ty {
        return format!("ARRAY<{}>", ddl_type(elem));
    }
    if let BqType::Struct(fields) = ty {
        let fields: Vec<String> = fields
            .iter()
            .map(|field| {
                let ty = ddl_type(&field.ty);
                match &field.name {
                    Some(name) => format!("{name} {ty}"),
                    None => ty,
                }
            })
            .collect();
        return format!("STRUCT<{}>", fields.join(", "));
    }
    ty.to_string()
}
