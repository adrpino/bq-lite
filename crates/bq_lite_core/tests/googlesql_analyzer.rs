mod googlesql_analyzer {
    mod catalog;
    mod parser;
    mod runner;

    use std::collections::BTreeMap;
    use std::io::Write;
    use std::path::PathBuf;

    use runner::{run_analyzer_content, AnalyzerFileReport};
    use serde::{Deserialize, Serialize};

    const ANALYZER_FILES: &[&str] = &[
        // Scoping, aliasing, strict mode
        "scoping.test",
        "alias_ambiguity.test",
        "duplicate_alias.test",
        "strict_mode.test",
        // UNNEST & Joins
        "unnest.test",
        "unnest_single_path.test",
        "array_join_with_position.test",
        "join.test",
        "join_parenthesized.test",
        "join_using.test",
        // Core SELECT, projections, CTEs, subqueries
        "basics.test",
        "select_star.test",
        "select_dotstar.test",
        "select_as_struct.test",
        "with.test",
        "with_recursive.test",
        "table_subquery.test",
        "expr_subquery.test",
        "correlated_expr_subquery.test",
        "correlated_aggr_subquery.test",
        // Aggregation, grouping, ordering, QUALIFY, LIMIT
        "aggregation.test",
        "group_by_all.test",
        "group_by_order_by.test",
        "rollup.test",
        "having.test",
        "orderby.test",
        "qualify.test",
        "limit.test",
        // Set operations, PIVOT/UNPIVOT
        "set_operation.test",
        "corresponding.test",
        "pivot.test",
        "unpivot.test",
        // Types, Structs, Arrays, JSON, INTERVAL, SAFE, IN
        "struct_construction.test",
        "struct_coercion.test",
        "array_construction.test",
        "array_functions.test",
        "in.test",
        "json.test",
        "interval.test",
        "safe_function.test",
        // Analytic / Window functions
        "analytic_functions.test",
        "analytic_function_named_window.test",
        "analytic_function_partitionby_orderby.test",
        "analytic_function_window_frame.test",
        // Pipe syntax
        "pipe_query.test",
        "pipe_select.test",
        "pipe_where.test",
        "pipe_extend.test",
        "pipe_set.test",
        "pipe_drop.test",
        "pipe_rename.test",
        "pipe_as.test",
        "pipe_distinct.test",
        "pipe_order_by.test",
        "pipe_join.test",
        "pipe_aggregate.test",
        "pipe_window.test",
        "pipe_set_operation.test",
    ];

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct BaselineEntry {
        passed: usize,
        failed: usize,
        skipped: usize,
    }

    #[test]
    fn analyzer_harness_self_test_runs_offline() {
        let sample = r"
[default language_features=MAXIMUM]
select {{key | keyvalue.key}}
from keyvalue
order by key
--
QueryStmt
+-output_column_list=
| +-KeyValue.Key#1 AS key [INT64]
+-query=
  +-OrderByScan
==

select value from KeyValue kv1, KeyValue kv2
--
ERROR: Column name value is ambiguous [at 1:8]
==

# Issue #26 regression pattern: UNNEST range variable shadows joined table column.
select value, kv.key
from KeyValue kv
cross join unnest([10, 20]) as value
where value > 10
--
QueryStmt
+-output_column_list=
| +-$array.value#3 AS value [INT64]
| +-KeyValue.Key#1 AS key [INT64]
+-query=
  +-ProjectScan
==

select value, kv.key
from KeyValue kv
join unnest([10, 20]) as value on value = kv.key
--
[SAME AS PREVIOUS]
==

select 1, struct(1 as a, 'x' as b) as s
--
QueryStmt
+-output_column_list=
| +-$query.$col1#1 AS `$col1` [INT64]
| +-$query.s#2 AS s [STRUCT<a INT64, b STRING>]
+-query=
  +-ProjectScan
==

# Out-of-scope INT32 / Proto must be skipped cleanly.
select cast(1 as int32) as i32
--
QueryStmt
+-output_column_list=
| +-$query.i32#1 AS i32 [INT32]
+-query=
  +-ProjectScan
==

[language_features=NONE]
select 1 from KeyValue
--
ERROR: Feature is not supported when disabled
==
";
        let report = run_analyzer_content("self_test.test", sample);
        assert_eq!(
            report.failed, 0,
            "analyzer self_test failures: {:?}",
            report.sample_failures
        );
        // 2 variants from {{key | keyvalue.key}} + 1 error + 2 unnest + 1 struct = 6 passed
        assert_eq!(report.passed, 6);
        // 1 INT32 + 1 feature-gating error = 2 skipped
        assert_eq!(report.skipped, 2);
    }

    #[test]
    fn googlesql_analyzer_compliance_ratchet() {
        let Ok(testdata_dir) = std::env::var("BQ_LITE_GOOGLESQL_ANALYZER_DIR") else {
            return;
        };
        let root = PathBuf::from(testdata_dir);
        assert!(
            root.is_dir(),
            "BQ_LITE_GOOGLESQL_ANALYZER_DIR '{}' does not exist",
            root.display()
        );

        let filter = std::env::var("BQ_LITE_ANALYZER_FILTER").ok();
        let reports: Vec<AnalyzerFileReport> = ANALYZER_FILES
            .iter()
            .filter(|fname| {
                filter
                    .as_deref()
                    .is_none_or(|f| f.split(',').any(|pat| fname.contains(pat)))
            })
            .map(|&fname| {
                let p = root.join(fname);
                assert!(
                    p.is_file(),
                    "Required analyzer test file '{}' is missing",
                    p.display()
                );
                let content = std::fs::read_to_string(&p).unwrap();
                run_analyzer_content(fname, &content)
            })
            .collect();

        print_scorecard(&reports);
        if filter.is_some() {
            print_filtered_failures(&reports);
            return;
        }

        let baseline_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/googlesql_analyzer/baseline.json");
        if std::env::var("BQ_LITE_UPDATE_ANALYZER_BASELINE").as_deref() == Ok("1") {
            let map: BTreeMap<String, BaselineEntry> = reports
                .iter()
                .map(|r| {
                    (
                        r.file_name.clone(),
                        BaselineEntry {
                            passed: r.passed,
                            failed: r.failed,
                            skipped: r.skipped,
                        },
                    )
                })
                .collect();
            let json = serde_json::to_string_pretty(&map).unwrap();
            std::fs::write(&baseline_path, format!("{json}\n")).unwrap();
            println!("Updated analyzer baseline at {}", baseline_path.display());
            return;
        }

        if baseline_path.exists() {
            let raw = std::fs::read_to_string(&baseline_path).unwrap();
            let baseline: BTreeMap<String, BaselineEntry> = serde_json::from_str(&raw).unwrap();
            let mut regressions = Vec::new();
            for r in &reports {
                if let Some(prev) = baseline.get(&r.file_name) {
                    if r.passed < prev.passed {
                        regressions.push(format!(
                            "{}: passed dropped {} -> {} (samples: {:?})",
                            r.file_name, prev.passed, r.passed, r.sample_failures
                        ));
                    }
                }
            }
            assert!(
                regressions.is_empty(),
                "GoogleSQL analyzer regressions detected:\n{}",
                regressions.join("\n")
            );
        }
    }

    fn print_filtered_failures(reports: &[AnalyzerFileReport]) {
        let mut out = std::io::stdout();
        for r in reports {
            if !r.sample_failures.is_empty() {
                let _ = writeln!(out, "\n--- Failures in {} ---", r.file_name);
                for s in &r.sample_failures {
                    let _ = writeln!(out, "  {s}");
                }
            }
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "Scorecard percentage display only"
    )]
    fn print_scorecard(reports: &[AnalyzerFileReport]) {
        let mut out = std::io::stdout();
        let mut tot_pass = 0_usize;
        let mut tot_fail = 0_usize;
        let mut tot_skip = 0_usize;
        let mut all_buckets: BTreeMap<String, usize> = BTreeMap::new();

        let _ = writeln!(
            out,
            "\n=== GoogleSQL Analyzer Scoping & Type-Resolution Scorecard ==="
        );
        for r in reports {
            tot_pass += r.passed;
            tot_fail += r.failed;
            tot_skip += r.skipped;
            for (k, v) in &r.failure_buckets {
                *all_buckets.entry(k.clone()).or_insert(0) += v;
            }
            let run = r.passed + r.failed;
            let pct = if run == 0 {
                100.0
            } else {
                (r.passed as f64) * 100.0 / (run as f64)
            };
            let _ = writeln!(
                out,
                "  {:46} {:4}/{:<4} ({:5.1}%)  [skip {:3}]",
                r.file_name, r.passed, run, pct, r.skipped
            );
        }

        let tot_run = tot_pass + tot_fail;
        let tot_pct = if tot_run == 0 {
            100.0
        } else {
            (tot_pass as f64) * 100.0 / (tot_run as f64)
        };
        let _ = writeln!(
            out,
            "\nTOTAL: {tot_pass}/{tot_run} passed ({tot_pct:.1}%), {tot_fail} failed, {tot_skip} skipped across {} files",
            reports.len()
        );

        let mut sorted_buckets: Vec<(String, usize)> = all_buckets.into_iter().collect();
        sorted_buckets.sort_by_key(|a| std::cmp::Reverse(a.1));
        let _ = writeln!(out, "\nTop Failure Root Causes:");
        for (bucket, cnt) in sorted_buckets.into_iter().take(15) {
            let _ = writeln!(out, "  {cnt:5}  {bucket}");
        }
    }
}
