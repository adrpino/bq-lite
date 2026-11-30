use bq_lite_core::types::{RangeElementType, StructField};
use bq_lite_core::BqType;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExpectedColumn {
    pub name: Option<String>,
    pub ty: ExpectedType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ExpectedType {
    Bq(BqType),
    OutOfScope(String),
}

#[derive(Debug, Clone)]
pub(super) enum AnalyzerExpected {
    QueryColumns(Vec<ExpectedColumn>),
    Error(String),
    NonQuery,
}

#[derive(Debug, Clone)]
pub(super) struct AnalyzerCase {
    pub sql: String,
    pub expected: AnalyzerExpected,
    pub raw_expected: String,
    pub language_features: String,
    pub skip_reason: Option<&'static str>,
}

#[derive(Debug, Default)]
struct FileDefaults {
    language_features: String,
    mode: Option<String>,
    use_database: Option<String>,
}

pub(super) fn parse_analyzer_file(content: &str) -> Vec<AnalyzerCase> {
    let mut cases = Vec::new();
    let mut defaults = FileDefaults::default();
    let mut prev_expected: Option<(AnalyzerExpected, String)> = None;

    for raw_sec in split_sections(content) {
        let parsed = parse_section(&raw_sec, &mut defaults, prev_expected.as_ref());
        if let Some((exp, raw)) = parsed.last_expected {
            prev_expected = Some((exp, raw));
        }
        cases.extend(parsed.cases);
    }
    cases
}

struct SectionResult {
    cases: Vec<AnalyzerCase>,
    last_expected: Option<(AnalyzerExpected, String)>,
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

struct SectionHeader {
    sql: String,
    language_features: String,
    skip_reason: Option<&'static str>,
    has_feature_alternation: bool,
}

fn parse_section(
    raw: &str,
    defaults: &mut FileDefaults,
    prev_expected: Option<&(AnalyzerExpected, String)>,
) -> SectionResult {
    let (input_part, rest_part) = split_first_dash_line(raw);
    let header = parse_input_header(input_part, defaults);
    if header.sql.is_empty() {
        return SectionResult {
            cases: Vec::new(),
            last_expected: None,
        };
    }
    let Some(expected_raw) = rest_part else {
        return SectionResult {
            cases: Vec::new(),
            last_expected: None,
        };
    };

    let expected_trimmed = expected_raw.trim();
    if expected_trimmed == "[SAME AS PREVIOUS]" {
        let Some((prev_exp, prev_raw)) = prev_expected else {
            return SectionResult {
                cases: Vec::new(),
                last_expected: None,
            };
        };
        return expand_single_expected(&header, prev_exp.clone(), prev_raw.clone());
    }

    if expected_trimmed.starts_with("ALTERNATION GROUP:") {
        return parse_alternation_groups(&header, expected_trimmed);
    }

    let expected = parse_expected_body(expected_trimmed);
    expand_single_expected(&header, expected, expected_trimmed.to_owned())
}

fn expand_single_expected(
    header: &SectionHeader,
    expected: AnalyzerExpected,
    raw_expected: String,
) -> SectionResult {
    let sql_variants = expand_alternations(&header.sql, 16);
    let cases = sql_variants
        .into_iter()
        .map(|sql| AnalyzerCase {
            sql,
            expected: expected.clone(),
            raw_expected: raw_expected.clone(),
            language_features: header.language_features.clone(),
            skip_reason: header.skip_reason,
        })
        .collect();
    SectionResult {
        cases,
        last_expected: Some((expected, raw_expected)),
    }
}

fn parse_alternation_groups(header: &SectionHeader, expected_trimmed: &str) -> SectionResult {
    let groups = split_alternation_groups(expected_trimmed);
    if groups.is_empty() {
        return SectionResult {
            cases: Vec::new(),
            last_expected: None,
        };
    }

    // If alternation is in [language_features=...], keep the enabled-feature group
    // (skip `<empty>` or `-FEATURE` groups that only test feature-flag gating).
    if header.has_feature_alternation && !header.sql.contains("{{") {
        let chosen = groups
            .iter()
            .find(|(lbl, _)| {
                let t = lbl.trim();
                t != "<empty>" && !t.starts_with('-')
            })
            .or_else(|| groups.last());
        if let Some((lbl, body)) = chosen {
            let exp = parse_expected_body(body);
            let mut h = SectionHeader {
                sql: header.sql.clone(),
                language_features: format!("{},{lbl}", header.language_features),
                skip_reason: header.skip_reason,
                has_feature_alternation: false,
            };
            if lbl.trim() == "<empty>" {
                h.skip_reason = Some("feature_flag_toggle");
            }
            return expand_single_expected(&h, exp, body.clone());
        }
    }

    // Otherwise skip complex multi-group alternations cleanly.
    SectionResult {
        cases: vec![AnalyzerCase {
            sql: header.sql.clone(),
            expected: AnalyzerExpected::NonQuery,
            raw_expected: expected_trimmed.to_owned(),
            language_features: header.language_features.clone(),
            skip_reason: Some("alternation_groups"),
        }],
        last_expected: None,
    }
}

fn split_alternation_groups(text: &str) -> Vec<(String, String)> {
    let mut groups = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while let Some(raw_line) = lines.get(i) {
        let line = raw_line.trim();
        if let Some(label) = line.strip_prefix("ALTERNATION GROUP:") {
            let lbl = label.trim().to_owned();
            i += 1;
            if lines.get(i).is_some_and(|l| l.trim() == "--") {
                i += 1;
            }
            let mut body = String::new();
            while let Some(cur) = lines.get(i) {
                if cur.trim() == "--"
                    && lines
                        .get(i + 1)
                        .is_some_and(|nx| nx.trim().starts_with("ALTERNATION GROUP:"))
                {
                    i += 1;
                    break;
                }
                body.push_str(cur);
                body.push('\n');
                i += 1;
            }
            groups.push((lbl, body.trim().to_owned()));
        } else {
            i += 1;
        }
    }
    groups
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

struct HeaderState {
    lang_features: String,
    mode: Option<String>,
    use_database: Option<String>,
    skip_reason: Option<&'static str>,
    has_feature_alternation: bool,
}

fn parse_input_header(input: &str, defaults: &mut FileDefaults) -> SectionHeader {
    let mut state = HeaderState {
        lang_features: defaults.language_features.clone(),
        mode: defaults.mode.clone(),
        use_database: defaults.use_database.clone(),
        skip_reason: None,
        has_feature_alternation: false,
    };
    let mut sql_lines = Vec::new();

    for line in input.lines() {
        let trimmed = line.trim();
        if sql_lines.is_empty() && (trimmed.is_empty() || trimmed.starts_with('#')) {
            continue;
        }
        if sql_lines.is_empty() && trimmed.starts_with('[') && trimmed.ends_with(']') {
            let inner = &trimmed[1..trimmed.len() - 1];
            apply_directive(inner, defaults, &mut state);
            continue;
        }
        sql_lines.push(line);
    }

    if state.mode.as_deref().is_some_and(|m| m != "statement") {
        state.skip_reason = Some("non_statement_mode");
    }
    if state.use_database.is_some() {
        state.skip_reason = Some("custom_database");
    }

    SectionHeader {
        sql: sql_lines.join("\n").trim().to_owned(),
        language_features: state.lang_features,
        skip_reason: state.skip_reason,
        has_feature_alternation: state.has_feature_alternation,
    }
}

fn apply_directive(inner: &str, defaults: &mut FileDefaults, state: &mut HeaderState) {
    if let Some(rest) = inner.strip_prefix("default ") {
        let rest = rest.trim();
        if let Some(val) = rest.strip_prefix("language_features=") {
            val.clone_into(&mut defaults.language_features);
            val.clone_into(&mut state.lang_features);
        } else if let Some(val) = rest.strip_prefix("mode=") {
            defaults.mode = Some(val.to_owned());
            state.mode = Some(val.to_owned());
        } else if let Some(val) = rest.strip_prefix("use_database=") {
            defaults.use_database = Some(val.to_owned());
            state.use_database = Some(val.to_owned());
        }
        return;
    }

    if let Some(val) = inner.strip_prefix("language_features=") {
        if val.contains("{{") {
            state.has_feature_alternation = true;
        }
        val.clone_into(&mut state.lang_features);
    } else if let Some(val) = inner.strip_prefix("mode=") {
        state.mode = Some(val.to_owned());
    } else if let Some(val) = inner.strip_prefix("use_database=") {
        state.use_database = Some(val.to_owned());
    } else if inner.starts_with("prepare_database")
        || inner.starts_with("allow_undeclared_parameters")
        || inner.starts_with("default_timezone")
    {
        state.skip_reason = Some("unsupported_directive");
    }
}

pub(super) fn expand_alternations(input: &str, limit: usize) -> Vec<String> {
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

pub(super) fn parse_expected_body(body: &str) -> AnalyzerExpected {
    let mut lines = body.lines().peekable();
    while let Some(line) = lines.peek() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('[') || t.starts_with("WARNING:") {
            lines.next();
            continue;
        }
        if let Some(err) = t.strip_prefix("ERROR:") {
            return AnalyzerExpected::Error(err.trim().to_owned());
        }
        if t == "QueryStmt" {
            lines.next();
            return parse_query_stmt_columns(lines);
        }
        return AnalyzerExpected::NonQuery;
    }
    AnalyzerExpected::NonQuery
}

fn parse_query_stmt_columns<'a, I>(mut lines: I) -> AnalyzerExpected
where
    I: Iterator<Item = &'a str>,
{
    let mut in_output_cols = false;
    let mut cols = Vec::new();
    for line in lines.by_ref() {
        let trimmed = line.trim();
        if trimmed == "+-output_column_list=" {
            in_output_cols = true;
            continue;
        }
        if !in_output_cols {
            if trimmed.starts_with("+-query=") {
                break;
            }
            continue;
        }
        if !trimmed.starts_with('|') {
            break;
        }
        if let Some(col) = parse_output_col_line(trimmed) {
            cols.push(col);
        }
    }
    AnalyzerExpected::QueryColumns(cols)
}

fn parse_output_col_line(line: &str) -> Option<ExpectedColumn> {
    // Format: `| +-KeyValue.Key#1 AS key [INT64]` or `| +-$query.$col1#3 AS `$col1` [INT64]`
    let as_pos = line.find(" AS ")?;
    let after_as = line[as_pos + 4..].trim();
    let bracket_start = find_trailing_type_bracket(after_as)?;
    let raw_name = after_as[..bracket_start].trim();
    let raw_type = after_as[bracket_start + 1..after_as.len() - 1].trim();

    let name = normalize_col_name(raw_name);
    let ty = parse_expected_type(raw_type);
    Some(ExpectedColumn { name, ty })
}

fn find_trailing_type_bracket(s: &str) -> Option<usize> {
    if !s.ends_with(']') {
        return None;
    }
    let bytes = s.as_bytes();
    let mut depth = 0_usize;
    let mut angle = 0_usize;
    for (i, &b) in bytes.iter().enumerate().rev() {
        match b {
            b']' => depth += 1,
            b'[' => {
                depth = depth.saturating_sub(1);
                if depth == 0 && angle == 0 {
                    return Some(i);
                }
            }
            b'>' => angle += 1,
            b'<' => angle = angle.saturating_sub(1),
            _ => {}
        }
    }
    None
}

fn normalize_col_name(raw: &str) -> Option<String> {
    let unquoted = raw
        .strip_prefix('`')
        .and_then(|s| s.strip_suffix('`'))
        .unwrap_or(raw);
    if unquoted.is_empty() || unquoted.starts_with('$') {
        None
    } else {
        Some(unquoted.to_owned())
    }
}

pub(super) fn parse_expected_type(raw: &str) -> ExpectedType {
    let t = raw.trim();
    match t {
        "INT64" => ExpectedType::Bq(BqType::Int64),
        "BOOL" => ExpectedType::Bq(BqType::Bool),
        "DOUBLE" | "FLOAT64" => ExpectedType::Bq(BqType::Float64),
        "STRING" => ExpectedType::Bq(BqType::String),
        "BYTES" => ExpectedType::Bq(BqType::Bytes),
        "DATE" => ExpectedType::Bq(BqType::Date),
        "TIME" => ExpectedType::Bq(BqType::Time),
        "DATETIME" => ExpectedType::Bq(BqType::Datetime),
        "TIMESTAMP" => ExpectedType::Bq(BqType::Timestamp),
        "NUMERIC" => ExpectedType::Bq(BqType::Numeric),
        "BIGNUMERIC" => ExpectedType::Bq(BqType::BigNumeric),
        "JSON" => ExpectedType::Bq(BqType::Json),
        "INTERVAL" => ExpectedType::Bq(BqType::Interval),
        "GEOGRAPHY" => ExpectedType::Bq(BqType::Geography),
        _ => parse_compound_expected_type(t),
    }
}

fn parse_compound_expected_type(t: &str) -> ExpectedType {
    if let Some(inner) = t.strip_prefix("ARRAY<").and_then(|s| s.strip_suffix('>')) {
        return match parse_expected_type(inner) {
            ExpectedType::Bq(elem) => ExpectedType::Bq(BqType::Array(Box::new(elem))),
            oos @ ExpectedType::OutOfScope(_) => oos,
        };
    }
    if let Some(inner) = t.strip_prefix("RANGE<").and_then(|s| s.strip_suffix('>')) {
        return match inner.trim() {
            "DATE" => ExpectedType::Bq(BqType::Range(RangeElementType::Date)),
            "DATETIME" => ExpectedType::Bq(BqType::Range(RangeElementType::Datetime)),
            "TIMESTAMP" => ExpectedType::Bq(BqType::Range(RangeElementType::Timestamp)),
            _ => ExpectedType::OutOfScope(t.to_owned()),
        };
    }
    if let Some(inner) = t.strip_prefix("STRUCT<").and_then(|s| s.strip_suffix('>')) {
        return parse_struct_expected_type(inner);
    }
    ExpectedType::OutOfScope(t.to_owned())
}

fn parse_struct_expected_type(inner: &str) -> ExpectedType {
    if inner.trim().is_empty() {
        return ExpectedType::Bq(BqType::Struct(Vec::new()));
    }
    let mut fields = Vec::new();
    for part in split_top_level_commas(inner) {
        let p = part.trim();
        let (fname, ftype_str) = split_struct_field(p);
        match parse_expected_type(ftype_str) {
            ExpectedType::Bq(ty) => fields.push(StructField { name: fname, ty }),
            oos @ ExpectedType::OutOfScope(_) => return oos,
        }
    }
    ExpectedType::Bq(BqType::Struct(fields))
}

fn split_struct_field(part: &str) -> (Option<String>, &str) {
    let trimmed = part.trim();
    if let Some(rest) = trimmed.strip_prefix('`') {
        if let Some(end_tick) = rest.find('`') {
            let name = &rest[..end_tick];
            let ty = rest[end_tick + 1..].trim();
            return (Some(name.to_owned()), ty);
        }
    }
    // Check if the first whitespace-delimited token is a field name (not a standalone type).
    if let Some(ws) = find_top_level_space(trimmed) {
        let first = trimmed[..ws].trim();
        let rest = trimmed[ws + 1..].trim();
        if !rest.is_empty() {
            return (Some(first.to_owned()), rest);
        }
    }
    (None, trimmed)
}

fn find_top_level_space(s: &str) -> Option<usize> {
    let mut angle = 0_usize;
    let mut in_ticks = false;
    for (i, ch) in s.char_indices() {
        match ch {
            '`' => in_ticks = !in_ticks,
            '<' if !in_ticks => angle += 1,
            '>' if !in_ticks => angle = angle.saturating_sub(1),
            ' ' if !in_ticks && angle == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut angle = 0_usize;
    let mut in_ticks = false;
    for (i, ch) in s.char_indices() {
        match ch {
            '`' => in_ticks = !in_ticks,
            '<' if !in_ticks => angle += 1,
            '>' if !in_ticks => angle = angle.saturating_sub(1),
            ',' if !in_ticks && angle == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}
