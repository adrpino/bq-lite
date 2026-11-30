use std::collections::BTreeMap;

use bq_lite_core::parser::{parse_expr, parse_script, parse_statement};

#[derive(Debug, Default)]
pub(super) struct ParserFileReport {
    pub file_name: String,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub failure_buckets: BTreeMap<String, usize>,
    pub sample_failures: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParseMode {
    Statement,
    Script,
    Expression,
    Unsupported,
}

#[derive(Debug, Clone)]
enum ExpectedOutcome {
    Ok,
    Error(String),
}

#[derive(Debug, Default)]
struct FileDefaults {
    mode: Option<ParseMode>,
    language_features: String,
}

const OUT_OF_SCOPE_FEATURES: &[&str] = &[
    "SQL_GRAPH",
    "MATCH_RECOGNIZE",
    "ANONYMIZATION",
    "DIFFERENTIAL_PRIVACY",
    "COLLATION_SUPPORT",
    "MAP_TYPE",
    "UUID_TYPE",
    "VECTOR_TYPE",
    "MEASURES",
    "ROW_TYPE",
    "VALUE_TABLES",
    "PROTO",
    "ENUM",
    "BRACED_CONSTRUCTORS",
    "CHAINED_FUNCTION_CALLS",
    "UNPACK_EXPRESSION",
    "PIPE_FORK",
    "PIPE_TEE",
    "PIPE_LOG",
    "PIPE_DESCRIBE",
    "MACRO",
    "LOCK_MODE",
    "TEST_ONLY",
    "CORRESPONDING_FULL",
    "LATERAL_COLUMN_ALIAS",
    "GENERALIZED_FIELD",
];

const OUT_OF_SCOPE_TOKENS: &[&str] = &[
    "GRAPH_TABLE",
    "MATCH_RECOGNIZE",
    "ANONYMIZATION",
    "DIFFERENTIAL_PRIVACY",
    "COLLATE",
    "STATIC_DESCRIBE",
    "DEFINE MACRO",
    "IMPORT MODULE",
    "CREATE PROPERTY GRAPH",
    "CREATE MODEL",
    "EXPORT MODEL",
    "CREATE INDEX",
    "CREATE SEQUENCE",
    "CREATE EXTERNAL SCHEMA",
    "FOR UPDATE",
    "INNER UNION",
    "LEFT UNION",
    "FULL UNION",
    "INNER INTERSECT",
    "LEFT INTERSECT",
    "FULL INTERSECT",
    "INNER EXCEPT",
    "LEFT EXCEPT",
    "FULL EXCEPT",
    "SELECT AS VALUE",
    "AS VALUE",
    "PROTO",
    "ENUM",
    "INT32",
    "UINT32",
    "UINT64",
    "FLOAT",
    "DOUBLE",
    "HASH JOIN",
    "LOOKUP JOIN",
    "NATURAL JOIN",
    "NATURAL LEFT",
    "NATURAL RIGHT",
    "NATURAL FULL",
    "NATURAL INNER",
    "FILL USING",
];

pub(super) fn run_parser_content(file_name: &str, content: &str) -> ParserFileReport {
    let mut report = ParserFileReport {
        file_name: file_name.to_owned(),
        ..ParserFileReport::default()
    };
    let mut defaults = FileDefaults::default();
    let mut prev_outcome: Option<ExpectedOutcome> = None;

    for raw_sec in split_sections(content) {
        process_section(&raw_sec, &mut defaults, &mut prev_outcome, &mut report);
    }
    report
}

fn split_sections(content: &str) -> Vec<String> {
    let mut sections = Vec::new();
    let mut cur = String::new();
    for line in content.lines() {
        if line.trim() == "==" {
            if !cur.trim().is_empty() {
                sections.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push_str(line);
            cur.push('\n');
        }
    }
    if !cur.trim().is_empty() {
        sections.push(cur);
    }
    sections
}

struct SectionMeta {
    sql: String,
    mode: ParseMode,
    language_features: String,
    skip: bool,
}

fn process_section(
    raw: &str,
    defaults: &mut FileDefaults,
    prev_outcome: &mut Option<ExpectedOutcome>,
    report: &mut ParserFileReport,
) {
    let (input_part, rest_part) = split_first_dash_line(raw);
    let meta = parse_header(input_part, defaults);
    if meta.sql.is_empty() {
        return;
    }
    let Some(expected_raw) = rest_part else {
        return;
    };
    let expected_trimmed = expected_raw.trim();

    if expected_trimmed.starts_with("ALTERNATION GROUP:") {
        report.skipped += 1;
        return;
    }

    let outcome = if expected_trimmed == "[SAME AS PREVIOUS]" {
        let Some(prev) = prev_outcome.clone() else {
            report.skipped += 1;
            return;
        };
        prev
    } else {
        let out = classify_expected(expected_trimmed);
        *prev_outcome = Some(out.clone());
        out
    };

    let variants = expand_alternations(&meta.sql, 12);
    for sql in variants {
        if meta.skip
            || meta.mode == ParseMode::Unsupported
            || should_skip_case(&sql, &meta.language_features, &outcome)
        {
            report.skipped += 1;
            continue;
        }
        evaluate_case(&sql, meta.mode, &outcome, report);
    }
}

fn evaluate_case(
    sql: &str,
    mode: ParseMode,
    expected: &ExpectedOutcome,
    report: &mut ParserFileReport,
) {
    let parse_res = match mode {
        ParseMode::Statement => parse_statement(sql).map(|_| ()),
        ParseMode::Script => parse_script(sql).map(|_| ()),
        ParseMode::Expression => parse_expr(sql).map(|_| ()),
        ParseMode::Unsupported => return,
    };

    match (expected, parse_res) {
        (ExpectedOutcome::Ok, Ok(())) | (ExpectedOutcome::Error(_), Err(_)) => {
            report.passed += 1;
        }
        (ExpectedOutcome::Ok, Err(err)) => {
            let bucket = format!("parse_err: {}", normalize_err_bucket(&err.message));
            record_failure(
                report,
                &bucket,
                format!(
                    "expected OK but got '{}' | SQL: {}",
                    truncate(&err.message, 80),
                    truncate_sql(sql)
                ),
            );
        }
        (ExpectedOutcome::Error(exp_msg), Ok(())) => {
            record_failure(
                report,
                "expected_syntax_error_but_parsed",
                format!(
                    "expected ERROR ({}) but parsed OK | SQL: {}",
                    truncate(exp_msg, 70),
                    truncate_sql(sql)
                ),
            );
        }
    }
}

fn parse_header(input: &str, defaults: &mut FileDefaults) -> SectionMeta {
    let mut mode = defaults.mode.unwrap_or(ParseMode::Statement);
    let mut lang_features = defaults.language_features.clone();
    let mut skip = false;
    let mut sql_lines = Vec::new();

    for line in input.lines() {
        let trimmed = line.trim();
        if sql_lines.is_empty() && (trimmed.is_empty() || trimmed.starts_with('#')) {
            continue;
        }
        if sql_lines.is_empty() && trimmed.starts_with('[') && trimmed.ends_with(']') {
            let inner = &trimmed[1..trimmed.len() - 1];
            apply_directive(inner, defaults, &mut mode, &mut lang_features, &mut skip);
            continue;
        }
        sql_lines.push(line);
    }

    SectionMeta {
        sql: sql_lines.join("\n").trim().to_owned(),
        mode,
        language_features: lang_features,
        skip,
    }
}

fn apply_directive(
    inner: &str,
    defaults: &mut FileDefaults,
    mode: &mut ParseMode,
    lang_features: &mut String,
    skip: &mut bool,
) {
    if let Some(rest) = inner.strip_prefix("default ") {
        let rest = rest.trim();
        if let Some(val) = rest.strip_prefix("mode=") {
            let parsed = parse_mode(val);
            defaults.mode = Some(parsed);
            *mode = parsed;
        } else if let Some(val) = rest.strip_prefix("language_features=") {
            val.clone_into(&mut defaults.language_features);
            val.clone_into(lang_features);
        }
        return;
    }
    if let Some(val) = inner.strip_prefix("mode=") {
        *mode = parse_mode(val);
    } else if let Some(val) = inner.strip_prefix("language_features=") {
        val.clone_into(lang_features);
    } else if inner.starts_with("macro_expansion_mode=") && !inner.ends_with("=none") {
        *skip = true;
    }
}

fn parse_mode(val: &str) -> ParseMode {
    match val.trim() {
        "statement" | "next_statement" => ParseMode::Statement,
        "script" => ParseMode::Script,
        "expression" => ParseMode::Expression,
        _ => ParseMode::Unsupported,
    }
}

fn classify_expected(body: &str) -> ExpectedOutcome {
    for line in body.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('[') {
            continue;
        }
        if let Some(err) = t.strip_prefix("ERROR:") {
            return ExpectedOutcome::Error(err.trim().to_owned());
        }
        return ExpectedOutcome::Ok;
    }
    ExpectedOutcome::Ok
}

fn should_skip_case(sql: &str, features: &str, expected: &ExpectedOutcome) -> bool {
    if sql.contains("@{") || sql.contains("::") {
        return true;
    }
    let feat_upper = features.to_ascii_uppercase();
    if OUT_OF_SCOPE_FEATURES.iter().any(|f| feat_upper.contains(f)) {
        return true;
    }
    let upper = sql.to_ascii_uppercase();
    if OUT_OF_SCOPE_TOKENS.iter().any(|tok| {
        if tok.contains(' ') {
            upper.contains(tok)
        } else {
            contains_word(&upper, tok)
        }
    }) {
        return true;
    }
    // Skip cases that only fail because a feature flag was explicitly disabled (`NONE` or `-FEAT`).
    if let ExpectedOutcome::Error(msg) = expected {
        let restricted = feat_upper.contains("NONE") || feat_upper.contains('-');
        let lower = msg.to_ascii_lowercase();
        if restricted
            && (lower.contains("not supported")
                || lower.contains("not enabled")
                || lower.contains("disabled"))
        {
            return true;
        }
    }
    false
}

fn split_first_dash_line(raw: &str) -> (&str, Option<&str>) {
    let mut offset = 0;
    for line in raw.split_inclusive('\n') {
        if line.trim() == "--" {
            return (&raw[..offset], Some(&raw[offset + line.len()..]));
        }
        offset += line.len();
    }
    (raw, None)
}

fn expand_alternations(input: &str, limit: usize) -> Vec<String> {
    let mut results = vec![input.to_owned()];
    while results.len() < limit {
        let Some(pos) = results.iter().position(|s| s.contains("{{")) else {
            break;
        };
        let cur = results.remove(pos);
        let Some((open, close)) = find_first_braces(&cur) else {
            results.insert(pos, cur);
            break;
        };
        let prefix = &cur[..open];
        let body = &cur[open + 2..close];
        let suffix = &cur[close + 2..];
        let mut added = 0;
        for opt in body.split('|') {
            if results.len() >= limit {
                break;
            }
            let mut next = String::with_capacity(prefix.len() + opt.len() + suffix.len());
            next.push_str(prefix);
            next.push_str(opt);
            next.push_str(suffix);
            results.push(next);
            added += 1;
        }
        if added == 0 {
            break;
        }
    }
    results
}

fn find_first_braces(s: &str) -> Option<(usize, usize)> {
    let open = s.find("{{")?;
    let rel_close = s[open + 2..].find("}}")?;
    Some((open, open + 2 + rel_close))
}

fn record_failure(report: &mut ParserFileReport, bucket: &str, sample: String) {
    report.failed += 1;
    *report.failure_buckets.entry(bucket.to_owned()).or_insert(0) += 1;
    if report.sample_failures.len() < 30 {
        report.sample_failures.push(sample);
    }
}

fn normalize_err_bucket(msg: &str) -> String {
    let head = msg.split(" at ").next().unwrap_or(msg);
    truncate(head, 48)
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
    truncate(&collapsed, 100)
}
