//! Pre-bundled `bqutil.fn.*` community UDFs vendored from
//! `GoogleCloudPlatform/bigquery-utils` (Apache-2.0).
//!
//! Loading is strictly opt-in via [`Engine::load_bqutil`]. When not called,
//! no parsing, allocation, or `bqutil` catalog entries occur.

use crate::catalog::DatasetMeta;
use crate::error::{BqError, BqResult};
use crate::executor::Engine;

/// Project name under which pre-bundled community UDFs are registered.
pub const BQUTIL_PROJECT: &str = "bqutil";
/// Dataset name under which pre-bundled community UDFs are registered.
pub const BQUTIL_DATASET: &str = "fn";

/// A bundled `bqutil.fn.*` UDF definition.
#[derive(Debug, Clone, Copy)]
pub struct BundledUdf {
    pub name: &'static str,
    pub path: &'static str,
    pub sql: &'static str,
}

macro_rules! sql_udf {
    ($name:literal) => {
        BundledUdf {
            name: $name,
            path: concat!("assets/bqutil/sql/", $name, ".sql"),
            sql: include_str!(concat!("../assets/bqutil/sql/", $name, ".sql")),
        }
    };
}

#[cfg(feature = "js-udf")]
macro_rules! js_udf {
    ($name:literal) => {
        BundledUdf {
            name: $name,
            path: concat!("assets/bqutil/js/", $name, ".sql"),
            sql: include_str!(concat!("../assets/bqutil/js/", $name, ".sql")),
        }
    };
}

/// Pure-SQL `bqutil.fn.*` UDFs (ordered so helpers like `week_of_month` load before callers).
pub const SQL_UDFS: &[BundledUdf] = &[
    sql_udf!("url_parse"),
    sql_udf!("url_trim_query"),
    sql_udf!("json_typeof"),
    sql_udf!("percentage_change"),
    sql_udf!("percentage_difference"),
    sql_udf!("y4md_to_date"),
    sql_udf!("week_of_month"),
    sql_udf!("day_occurrence_of_month"),
    sql_udf!("find_in_set"),
    sql_udf!("get_value"),
    sql_udf!("median"),
    sql_udf!("from_binary"),
    sql_udf!("to_binary"),
    sql_udf!("to_hex"),
    sql_udf!("translate"),
    sql_udf!("zeronorm"),
    sql_udf!("meters_to_miles"),
    sql_udf!("miles_to_meters"),
    sql_udf!("knots_to_mph"),
    sql_udf!("mph_to_knots"),
    sql_udf!("cw_array_compact"),
    sql_udf!("cw_array_distinct"),
    sql_udf!("cw_array_max"),
    sql_udf!("cw_array_min"),
    sql_udf!("cw_array_overlap"),
    sql_udf!("cw_find_in_list"),
    sql_udf!("cw_initcap"),
    sql_udf!("cw_lower_case_ascii_only"),
    sql_udf!("cw_split_part_delimstr_idx"),
];

/// Self-contained JavaScript `bqutil.fn.*` UDFs (zero external `library=` dependencies).
#[cfg(feature = "js-udf")]
pub const JS_UDFS: &[BundledUdf] = &[
    js_udf!("json_extract_keys"),
    js_udf!("json_extract_values"),
    js_udf!("url_decode"),
    js_udf!("url_encode"),
    js_udf!("url_param"),
    js_udf!("url_keys"),
    js_udf!("cw_editdistance"),
    js_udf!("cw_url_decode"),
    js_udf!("cw_url_encode"),
    js_udf!("cw_substring_index"),
];

#[cfg(not(feature = "js-udf"))]
pub const JS_UDFS: &[BundledUdf] = &[];

/// Loads all curated `bqutil.fn.*` UDFs into `engine` inside an ephemeral
/// `bqutil.fn` dataset (not written to `--data-dir` snapshots).
///
/// Returns the total number of UDFs registered.
pub fn load_into(engine: &mut Engine) -> BqResult<usize> {
    let mut ds = DatasetMeta::new(BQUTIL_DATASET, "US");
    ds.ephemeral = true;
    engine
        .catalog_mut()
        .create_dataset(BQUTIL_PROJECT, ds, true)?;
    if let Ok(existing) = engine
        .catalog_mut()
        .get_dataset_mut(BQUTIL_PROJECT, BQUTIL_DATASET)
    {
        existing.ephemeral = true;
    }

    let mut loaded = 0usize;
    for udf in SQL_UDFS.iter().chain(JS_UDFS.iter()) {
        engine.exec(udf.sql).map_err(|err| {
            BqError::internal(format!(
                "Failed to load bundled bqutil UDF `bqutil.fn.{}` ({}): {}",
                udf.name, udf.path, err.message
            ))
        })?;
        loaded += 1;
    }
    Ok(loaded)
}
