mod googlesql_parser {
    mod runner;

    use std::collections::BTreeMap;
    use std::io::Write;
    use std::path::PathBuf;

    use runner::{run_parser_content, ParserFileReport};
    use serde::{Deserialize, Serialize};

    const PARSER_FILES: &[&str] = &[
        // Queries, expressions, literals
        "aggregation.test",
        "analytic_functions.test",
        "arrays.test",
        "between.test",
        "bitwise_operators.test",
        "case.test",
        "cast.test",
        "constructors.test",
        "expression_subquery.test",
        "field_access.test",
        "floating_point_literals.test",
        "from.test",
        "group_by_all.test",
        "in.test",
        "is_distinct.test",
        "lambda.test",
        "like.test",
        "limit.test",
        "literal_concatenation.test",
        "literals.test",
        "literals_structurally_invalid.test",
        "normalize.test",
        "operator_precedence.test",
        "orderby.test",
        "parameters.test",
        "parenthesized_query.test",
        "pivot.test",
        "qualify.test",
        "rollup.test",
        "select_as_distinct_all.test",
        "set_operation.test",
        "set_operation_corresponding.test",
        "star.test",
        "string_literal_errors.test",
        "struct.test",
        "tablesample.test",
        "time_travel.test",
        "unnest.test",
        "unpivot.test",
        "whitespace.test",
        "with.test",
        "with_offset.test",
        // DDL & DML
        "alter_column_set_drop_default.test",
        "alter_column_type.test",
        "alter_set_options.test",
        "alter_table_add_column.test",
        "alter_table_drop_column.test",
        "alter_table_rename_to.test",
        "create_function.test",
        "create_materialized_view.test",
        "create_procedure.test",
        "create_row_access_policy.test",
        "create_schema.test",
        "create_sql_function.test",
        "create_table_as_select.test",
        "create_view.test",
        "dml_delete.test",
        "dml_insert.test",
        "dml_merge.test",
        "dml_update.test",
        "drop.test",
        "drop_function.test",
        "drop_row_access_policy.test",
        "export_data.test",
        "returning.test",
        "truncate.test",
        // Scripting
        "assert.test",
        "begin.test",
        "break_continue.test",
        "call.test",
        "exception_handler.test",
        "execute_immediate.test",
        "loop.test",
        "raise.test",
        "script.test",
        "set.test",
        "transaction.test",
        "variable_declarations.test",
        // Pipe SQL
        "pipe_query.test",
        "pipe_from_query.test",
        "pipe_aggregate.test",
        "pipe_aggregate_group_by_aliases.test",
        "pipe_aggregate_with_order.test",
        "pipe_as.test",
        "pipe_distinct.test",
        "pipe_drop.test",
        "pipe_join.test",
        "pipe_order_by.test",
        "pipe_pivot.test",
        "pipe_rename.test",
        "pipe_set.test",
        "pipe_set_operation.test",
        "pipe_tablesample.test",
        "pipe_unpivot.test",
        "pipe_window.test",
        "pipe_with.test",
    ];

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct BaselineEntry {
        passed: usize,
        failed: usize,
        skipped: usize,
    }

    #[test]
    fn parser_harness_self_test_runs_offline() {
        let sample = r"
select f1, f2 from T where f1 = f2 group by f1
--
QueryStatement [0-46]
==

select from
--
ERROR: Syntax error: Unexpected keyword FROM
==

[mode=script]
begin
  declare x int64 default 1;
  select x;
end;
--
Script [0-40]
==

[mode=expression]
1 + 2 * 3
--
BinaryExpression(+)
==
";
        let report = run_parser_content("self_test.test", sample);
        assert_eq!(
            report.failed, 0,
            "parser self_test failures: {:?}",
            report.sample_failures
        );
        assert_eq!(report.passed, 4);
        assert_eq!(report.skipped, 0);
    }

    #[test]
    fn googlesql_parser_compliance_ratchet() {
        let Ok(testdata_dir) = std::env::var("BQ_LITE_GOOGLESQL_PARSER_DIR") else {
            return;
        };
        let root = PathBuf::from(testdata_dir);
        assert!(
            root.is_dir(),
            "BQ_LITE_GOOGLESQL_PARSER_DIR '{}' does not exist",
            root.display()
        );

        let filter = std::env::var("BQ_LITE_PARSER_FILTER").ok();
        let reports: Vec<ParserFileReport> = PARSER_FILES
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
                    "Required parser test file '{}' is missing",
                    p.display()
                );
                let raw_bytes = std::fs::read(&p).unwrap();
                let content = String::from_utf8_lossy(&raw_bytes);
                run_parser_content(fname, &content)
            })
            .collect();

        print_scorecard(&reports);
        if filter.is_some() {
            print_filtered_failures(&reports);
            return;
        }

        let baseline_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/googlesql_parser/baseline.json");
        if std::env::var("BQ_LITE_UPDATE_PARSER_BASELINE").as_deref() == Ok("1") {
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
            println!("Updated parser baseline at {}", baseline_path.display());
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
                "GoogleSQL parser regressions detected:\n{}",
                regressions.join("\n")
            );
        }
    }

    fn print_filtered_failures(reports: &[ParserFileReport]) {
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
    fn print_scorecard(reports: &[ParserFileReport]) {
        let mut out = std::io::stdout();
        let mut tot_pass = 0_usize;
        let mut tot_fail = 0_usize;
        let mut tot_skip = 0_usize;
        let mut all_buckets: BTreeMap<String, usize> = BTreeMap::new();

        let _ = writeln!(out, "\n=== GoogleSQL Parser Grammar & Syntax Scorecard ===");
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
        let _ = writeln!(out, "\nTop 15 Parser Failure Root Causes:");
        for (bucket, cnt) in sorted_buckets.into_iter().take(15) {
            let _ = writeln!(out, "  {cnt:5}  {bucket}");
        }
    }
}
