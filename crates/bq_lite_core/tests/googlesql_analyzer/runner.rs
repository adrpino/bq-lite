use std::collections::BTreeMap;

use bq_lite_core::executor::QueryColumn;
use bq_lite_core::types::StructField;
use bq_lite_core::{BqError, BqType, Engine};

use super::catalog::new_analyzer_engine;
use super::parser::{
    parse_analyzer_file, AnalyzerCase, AnalyzerExpected, ExpectedColumn, ExpectedType,
};

#[derive(Debug, Default)]
pub(super) struct AnalyzerFileReport {
    pub file_name: String,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub failure_buckets: BTreeMap<String, usize>,
    pub sample_failures: Vec<String>,
}

const OUT_OF_SCOPE_FEATURES: &[&str] = &[
    "COLLATION_SUPPORT",
    "SQL_GRAPH",
    "ANONYMIZATION",
    "DIFFERENTIAL_PRIVACY",
    "MAP_TYPE",
    "UUID_TYPE",
    "VECTOR_TYPE",
    "MEASURES",
    "MATCH_RECOGNIZE",
    "ARRAY_OF_ARRAY",
    "VALUE_TABLES",
    "ROW_TYPE",
    "NAMED_ARGUMENTS",
    "PROTO",
    "ENUM",
    "ENCRYPTION",
    "TIMESTAMP_NANOS",
    "TIMESTAMP_PICOS",
    "TEST_ONLY",
    "BRACED_CONSTRUCTORS",
    "CHAINED_FUNCTION_CALLS",
    "UNPACK_EXPRESSION",
    "LATERAL_COLUMN_ALIAS",
    "PIPE_FORK",
    "PIPE_TEE",
];

const OUT_OF_SCOPE_TABLES: &[&str] = &[
    "TESTTABLE",
    "TESTEXTRAVALUETABLE",
    "COMPLEXTYPES",
    "ENUMTABLE",
    "KITCHENSINKVALUETABLE",
    "INT32VALUETABLE",
    "INT64VALUETABLE",
    "TESTSTRUCTVALUETABLE",
    "TESTNESTEDSTRUCTVALUETABLE",
    "STRUCTWITHKITCHENSINKTABLE",
    "RECURSIVEPBTABLE",
    "COLLATEDTABLE",
    "COMPLEXCOLLATEDTABLE",
    "VARIANTTABLE",
    "MAPTABLE",
    "CIVILTIMETESTTABLE",
    "SIMPLETYPESWITHSTRUCT",
    "ARRAYTABLEORCATALOG",
    "ANNOTATEDTABLE",
    "MEASURETABLE",
    "TABLEWITHTWOANONYMOUSCOLUMNS",
    "TABLEWITHANONYMOUSANDDUPLICATEDCOLUMNNAMES",
    "KITCHENSINK",
    "TESTENUM",
    "TESTEXTRAPB",
    "GOOGLESQL_TEST",
    "CUSTOMER",
    "NATION",
    "ORDERS",
    "LINEITEM",
    "REGION",
    "PART",
    "PARTSUPP",
    "SUPPLIER",
    "VALUE_TABLE",
    "STRUCTWITHONEFIELDVALUETABLE",
    "TABLEWITHDEFAULTCOLUMN",
    "TABLEWITHGENERATEDCOLUMN",
    "VERSIONEDTABLE",
    "NESTEDVERSIONEDTABLE",
];

const NON_BQ_SQL_WORDS: &[&str] = &[
    "INT32",
    "UINT32",
    "UINT64",
    "FLOAT",
    "PROTO",
    "ENUM",
    "MAP",
    "UUID",
    "VARIANT",
    "COLLATE",
    "GRAPH_TABLE",
    "MATCH_RECOGNIZE",
    "ANONYMIZATION",
    "DIFFERENTIAL_PRIVACY",
    "FOR SYSTEM_TIME",
    "SELECT AS VALUE",
    "WITH ANONYMIZATION",
    "STATIC_DESCRIBE",
    "INT32ARRAY",
    "UINT32ARRAY",
    "UINT64ARRAY",
    "FLOATARRAY",
    "PROTOARRAY",
    "AFN_AGG",
    "AFN_ORDER",
    "AFN_NULL_HANDLING",
    "TESTCONSTANTINT64",
    "INNER UNION",
    "LEFT UNION",
    "FULL UNION",
    "INNER INTERSECT",
    "LEFT INTERSECT",
    "FULL INTERSECT",
    "INNER EXCEPT",
    "LEFT EXCEPT",
    "FULL EXCEPT",
];

pub(super) fn run_analyzer_content(file_name: &str, content: &str) -> AnalyzerFileReport {
    let cases = parse_analyzer_file(content);
    let mut report = AnalyzerFileReport {
        file_name: file_name.to_owned(),
        ..AnalyzerFileReport::default()
    };
    let seeded_engine = new_analyzer_engine(true);
    let empty_engine = new_analyzer_engine(false);

    for case in &cases {
        if should_skip_case(case) {
            report.skipped += 1;
            continue;
        }
        run_single_case(&seeded_engine, &empty_engine, case, &mut report);
    }
    report
}

fn should_skip_case(case: &AnalyzerCase) -> bool {
    if case.skip_reason.is_some() {
        return true;
    }
    if matches!(case.expected, AnalyzerExpected::NonQuery) {
        return true;
    }
    if has_out_of_scope_feature(&case.language_features) {
        return true;
    }
    if has_out_of_scope_sql(&case.sql) {
        return true;
    }
    if has_out_of_scope_expected(case) {
        return true;
    }
    false
}

fn has_out_of_scope_feature(features: &str) -> bool {
    let upper = features.to_ascii_uppercase();
    OUT_OF_SCOPE_FEATURES.iter().any(|f| upper.contains(f))
}

fn has_out_of_scope_sql(sql: &str) -> bool {
    // Query parameters (`@p` or `?`) and SQL comments/hints not supported in static catalog.
    if sql.contains('@') || sql.contains('?') {
        return true;
    }
    let upper = sql.to_ascii_uppercase();
    if NON_BQ_SQL_WORDS.iter().any(|w| {
        if w.contains(' ') {
            upper.contains(w)
        } else {
            contains_word(&upper, w)
        }
    }) {
        return true;
    }
    if OUT_OF_SCOPE_TABLES.iter().any(|t| contains_word(&upper, t)) {
        return true;
    }
    // GoogleSQL sample catalog TVFs / custom UDFs.
    if upper.contains("TVF(") || upper.contains("ONEARG") || upper.contains("TWOARG") {
        return true;
    }
    false
}

fn has_out_of_scope_expected(case: &AnalyzerCase) -> bool {
    let raw_upper = case.raw_expected.to_ascii_uppercase();
    if raw_upper.contains("PROTO<")
        || raw_upper.contains("ENUM<")
        || raw_upper.contains("GOOGLESQL_TEST.")
        || raw_upper.contains("TVFSCAN")
        || raw_upper.contains("VALUE_TABLE")
        || raw_upper.contains("COLLATE")
        || OUT_OF_SCOPE_TABLES
            .iter()
            .any(|t| contains_word(&raw_upper, t))
    {
        return true;
    }
    match &case.expected {
        AnalyzerExpected::QueryColumns(cols) => {
            cols.is_empty()
                || cols
                    .iter()
                    .any(|c| matches!(c.ty, ExpectedType::OutOfScope(_)))
        }
        AnalyzerExpected::Error(msg) => is_feature_gating_error(case, msg),
        AnalyzerExpected::NonQuery => true,
    }
}

fn is_feature_gating_error(case: &AnalyzerCase, msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    let feat_upper = case.language_features.to_ascii_uppercase();
    let restricted_features =
        feat_upper.contains("NONE") || feat_upper.contains("V_1_") || feat_upper.contains('-');
    if restricted_features
        && (lower.contains("not supported")
            || lower.contains("not enabled")
            || lower.contains("is disabled")
            || lower.contains("cannot be used"))
    {
        return true;
    }
    // Skip errors expecting BigQuery-valid syntax to fail under legacy/strict feature flags.
    if lower.contains("function not found:") && lower.contains("test") {
        return true;
    }
    false
}

fn run_single_case(
    seeded_engine: &Engine,
    empty_engine: &Engine,
    case: &AnalyzerCase,
    report: &mut AnalyzerFileReport,
) {
    match &case.expected {
        AnalyzerExpected::Error(expected_msg) => match seeded_engine.query(&case.sql) {
            Err(_) => report.passed += 1,
            Ok(_) => {
                record_failure(
                    report,
                    "expected_error_but_succeeded",
                    format!(
                        "expected ERROR ({}) but succeeded | SQL: {}",
                        truncate(expected_msg, 70),
                        truncate_sql(&case.sql)
                    ),
                );
            }
        },
        AnalyzerExpected::QueryColumns(expected_cols) => {
            let res = match seeded_engine.query(&case.sql) {
                Ok(qr) => Ok(qr),
                Err(err) if is_runtime_value_error(&err) => empty_engine.query(&case.sql),
                Err(err) => Err(err),
            };
            match res {
                Ok(qr) => match compare_columns(&qr.columns, expected_cols) {
                    Ok(()) => report.passed += 1,
                    Err((bucket, detail)) => {
                        record_failure(
                            report,
                            bucket,
                            format!("{detail} | SQL: {}", truncate_sql(&case.sql)),
                        );
                    }
                },
                Err(err) => {
                    let bucket = classify_error(&err);
                    record_failure(
                        report,
                        bucket,
                        format!(
                            "unexpected err: {} | SQL: {}",
                            truncate(&err.message, 90),
                            truncate_sql(&case.sql)
                        ),
                    );
                }
            }
        }
        AnalyzerExpected::NonQuery => report.skipped += 1,
    }
}

fn is_runtime_value_error(err: &BqError) -> bool {
    let lower = err.message.to_ascii_lowercase();
    lower.contains("division by zero")
        || lower.contains("out of range")
        || lower.contains("overflow")
        || lower.contains("scalar subquery produced more than one")
        || lower.contains("array index")
        || lower.contains("negative limit")
        || lower.contains("negative offset")
        || lower.contains("invalid cast")
}

fn compare_columns(
    actual: &[QueryColumn],
    expected: &[ExpectedColumn],
) -> Result<(), (&'static str, String)> {
    if actual.len() != expected.len() {
        return Err((
            "col_count_mismatch",
            format!(
                "col count: actual {} != expected {}",
                actual.len(),
                expected.len()
            ),
        ));
    }
    for (idx, (act, exp)) in actual.iter().zip(expected.iter()).enumerate() {
        if let Some(exp_name) = &exp.name {
            if !act.name.eq_ignore_ascii_case(exp_name) {
                return Err((
                    "col_name_mismatch",
                    format!(
                        "col[{idx}] name: actual '{}' != expected '{exp_name}'",
                        act.name
                    ),
                ));
            }
        }
        if let ExpectedType::Bq(exp_ty) = &exp.ty {
            if !types_compatible(&act.ty, exp_ty) {
                return Err((
                    "col_type_mismatch",
                    format!(
                        "col[{idx}] type: actual '{}' != expected '{exp_ty}'",
                        act.ty
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn types_compatible(actual: &BqType, expected: &BqType) -> bool {
    if matches!(actual, BqType::UntypedNull) {
        return true;
    }
    match (actual, expected) {
        (BqType::Array(a), BqType::Array(e)) => types_compatible(a, e),
        (BqType::Struct(a_fields), BqType::Struct(e_fields)) => {
            struct_fields_compatible(a_fields, e_fields)
        }
        _ => actual == expected,
    }
}

fn struct_fields_compatible(actual: &[StructField], expected: &[StructField]) -> bool {
    if actual.len() != expected.len() {
        return false;
    }
    actual.iter().zip(expected.iter()).all(|(a, e)| {
        let name_ok = match (&a.name, &e.name) {
            (Some(an), Some(en)) => an.eq_ignore_ascii_case(en),
            (_, None) => true,
            (None, Some(_)) => false,
        };
        name_ok && types_compatible(&a.ty, &e.ty)
    })
}

fn classify_error(err: &BqError) -> &'static str {
    let lower = err.message.to_ascii_lowercase();
    if lower.contains("parse error")
        || lower.contains("unexpected token")
        || lower.contains("expected ")
    {
        "parse_error"
    } else if lower.contains("ambiguous") {
        "ambiguous_error"
    } else if lower.contains("unrecognized name") || lower.contains("column") {
        "column_resolve_error"
    } else if lower.contains("table") && lower.contains("not found") {
        "table_not_found"
    } else if lower.contains("function") && lower.contains("not found") {
        "function_not_found"
    } else if lower.contains("not supported") || lower.contains("unsupported") {
        "unsupported_feature"
    } else {
        "execution_error"
    }
}

fn record_failure(report: &mut AnalyzerFileReport, bucket: &str, sample: String) {
    report.failed += 1;
    *report.failure_buckets.entry(bucket.to_owned()).or_insert(0) += 1;
    if report.sample_failures.len() < 50 {
        report.sample_failures.push(sample);
    }
}

fn contains_word(haystack: &str, word: &str) -> bool {
    let bytes = haystack.as_bytes();
    let wlen = word.len();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(word) {
        let idx = start + rel;
        let before_ok = idx == 0
            || !bytes
                .get(idx - 1)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
        let after_idx = idx + wlen;
        let after_ok = after_idx >= bytes.len()
            || !bytes
                .get(after_idx)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
        if before_ok && after_ok {
            return true;
        }
        start = idx + wlen;
    }
    false
}

fn truncate(s: &str, max: usize) -> String {
    let flat: String = s.chars().map(|c| if c == '\n' { ' ' } else { c }).collect();
    if flat.chars().count() <= max {
        flat
    } else {
        let mut out: String = flat.chars().take(max).collect();
        out.push_str("...");
        out
    }
}

fn truncate_sql(sql: &str) -> String {
    let collapsed = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate(&collapsed, 110)
}
