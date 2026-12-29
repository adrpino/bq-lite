//! Columns that `CREATE TABLE ... AS SELECT` takes from its query.

use crate::catalog::ColumnSchema;
use crate::error::{BqError, BqResult};
use crate::executor::result::QueryColumn;
use crate::types::coercion::coerce_value;
use crate::types::BqValue;

pub(super) fn inferred_columns(
    query_columns: &[QueryColumn],
    collated: bool,
) -> BqResult<Vec<ColumnSchema>> {
    let mut seen = std::collections::HashSet::new();
    query_columns
        .iter()
        .map(|c| {
            if seen.insert(c.name.to_ascii_lowercase()) {
                let ty = if collated {
                    c.ty.clone().with_und_ci()
                } else {
                    c.ty.clone()
                };
                Ok(ColumnSchema::new(&c.name, ty))
            } else {
                Err(BqError::query(format!(
                    "CREATE TABLE has columns with duplicate name {}",
                    c.name
                )))
            }
        })
        .collect()
}

/// `DEFAULT COLLATE 'und:ci'` also applies to the columns that the query gives.
pub(super) fn with_default_collation(row: Vec<BqValue>, collated: bool) -> BqResult<Vec<BqValue>> {
    if !collated {
        return Ok(row);
    }
    row.into_iter()
        .map(|value| {
            let target = value.infer_type()?.with_und_ci();
            coerce_value(value, &target)
        })
        .collect()
}
