//! Rules for values that leave the engine: written to a table or returned as a query result.

use std::collections::HashSet;

use crate::catalog::ColumnSchema;
use crate::error::{BqError, BqResult};
use crate::types::{BqType, BqValue};

use super::evaluator::apply_type_params;
use super::result::QueryResult;

/// Checks the arrays of a query result and gives every column its own name.
pub(super) fn finish_query_result(mut result: QueryResult) -> BqResult<QueryResult> {
    let with_arrays: Vec<(usize, String)> = result
        .columns
        .iter()
        .enumerate()
        .filter(|(_, col)| contains_array(&col.ty))
        .map(|(idx, col)| (idx, col.name.clone()))
        .collect();
    for row in &result.rows {
        for (idx, name) in &with_arrays {
            if let Some(value) = row.get(*idx) {
                reject_null_elements(value, name)?;
            }
        }
    }
    let names = unique_names(result.columns.iter().map(|c| c.name.as_str()));
    for (col, name) in result.columns.iter_mut().zip(names) {
        col.name = name;
    }
    Ok(result)
}

fn contains_array(ty: &BqType) -> bool {
    match ty {
        BqType::Array(_) => true,
        BqType::Struct(fields) => fields.iter().any(|f| contains_array(&f.ty)),
        BqType::UntypedNull
        | BqType::Bool
        | BqType::Int64
        | BqType::Float64
        | BqType::Numeric
        | BqType::BigNumeric
        | BqType::String
        | BqType::StringCi
        | BqType::Bytes
        | BqType::Date
        | BqType::Datetime
        | BqType::Time
        | BqType::Timestamp
        | BqType::Interval
        | BqType::Json
        | BqType::Geography
        | BqType::Range(_) => false,
    }
}

/// A repeated name gets the first free suffix: `a, a, a, a_1` becomes `a, a_2, a_3, a_1`.
fn unique_names<'a>(names: impl Iterator<Item = &'a str> + Clone) -> Vec<String> {
    let mut taken: HashSet<String> = names.clone().map(str::to_ascii_lowercase).collect();
    let mut seen: HashSet<String> = HashSet::new();
    names
        .map(|name| {
            if seen.insert(name.to_ascii_lowercase()) {
                return name.to_owned();
            }
            let mut suffix = 1_usize;
            loop {
                let candidate = format!("{name}_{suffix}");
                if taken.insert(candidate.to_ascii_lowercase()) {
                    return candidate;
                }
                suffix += 1;
            }
        })
        .collect()
}

/// Arrays with NULL elements can be used inside a query but not stored or returned.
pub(super) fn reject_null_elements(value: &BqValue, path: &str) -> BqResult<()> {
    let Some(trail) = null_element_trail(value, path) else {
        return Ok(());
    };
    Err(BqError::query(format!(
        "Array cannot have a null element; {trail}"
    )))
}

fn null_element_trail(value: &BqValue, path: &str) -> Option<String> {
    let here = || format!("error in writing field {path}");
    match value {
        BqValue::Array(items) => items.iter().find_map(|item| {
            if item.is_null() {
                Some(here())
            } else {
                null_element_trail(item, path)
            }
        }),
        BqValue::Struct(fields) => fields.iter().find_map(|field| {
            let name = field.name.as_deref().unwrap_or_default();
            null_element_trail(&field.value, &format!("{path}.{name}"))
                .map(|inner| format!("{inner}; {}", here()))
        }),
        BqValue::Null
        | BqValue::Bool(_)
        | BqValue::Int64(_)
        | BqValue::Float64(_)
        | BqValue::Numeric(_)
        | BqValue::BigNumeric(_)
        | BqValue::String(_)
        | BqValue::StringCi(_)
        | BqValue::Bytes(_)
        | BqValue::Date(_)
        | BqValue::Datetime(_)
        | BqValue::Time(_)
        | BqValue::Timestamp(_)
        | BqValue::Interval(_)
        | BqValue::Json(_)
        | BqValue::Geography(_)
        | BqValue::Range(_) => None,
    }
}

/// Applies the declared length, precision and scale of a column to a new value.
pub(super) fn fit_column(col: &ColumnSchema, value: BqValue, is_insert: bool) -> BqResult<BqValue> {
    reject_null_elements(&value, &col.name)?;
    let Some(ty) = &col.type_params else {
        return Ok(value);
    };
    apply_type_params(value, ty).map_err(|mut err| {
        if is_insert {
            err.message = format!("Field {}: {}", col.name, err.message);
        }
        err
    })
}

#[cfg(test)]
mod tests {
    use super::unique_names;

    #[test]
    fn repeated_names_skip_the_ones_in_use() {
        let names = |list: &[&str]| unique_names(list.iter().copied());
        assert_eq!(names(&["a", "a"]), ["a", "a_1"]);
        assert_eq!(names(&["a", "A"]), ["a", "A_1"]);
        assert_eq!(names(&["a", "a", "a", "a_1"]), ["a", "a_2", "a_3", "a_1"]);
    }
}
