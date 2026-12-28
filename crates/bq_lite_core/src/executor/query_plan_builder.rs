//! AST-based execution plan builder for `statistics.query.queryPlan`.

use crate::ast::{
    CreateTableKind, Expr, JoinKind, ObjectName, Query, Select, SelectItem, SetExpr, Statement,
    TableFactor,
};

use super::query_plan::{PlanStage, PlanStageStatus, PlanStep, StageKind};

fn fmt_name(name: &ObjectName) -> String {
    name.normalized_parts().join(".")
}

fn make_write_stage(substep: String) -> Vec<PlanStage> {
    vec![make_stage(
        0,
        StageKind::Write,
        "S00: Output",
        Vec::new(),
        vec![PlanStep {
            kind: "WRITE".to_owned(),
            substeps: vec![substep],
        }],
    )]
}

pub(super) fn build_stages_for_statement(stmt: &Statement) -> Option<Vec<PlanStage>> {
    match stmt {
        Statement::Query(q) => Some(build_stages_for_query(q, None)),
        Statement::CreateTable(ct)
            if ct.kind == CreateTableKind::Table && ct.as_query.is_some() =>
        {
            ct.as_query
                .as_ref()
                .map(|q| build_stages_for_query(q, Some(format!("WRITE {}", fmt_name(&ct.name)))))
        }
        Statement::Insert(ins) => Some(make_write_stage(format!("WRITE {}", fmt_name(&ins.table)))),
        Statement::Update(upd) => {
            Some(make_write_stage(format!("UPDATE {}", fmt_name(&upd.table))))
        }
        Statement::Delete(del) => {
            Some(make_write_stage(format!("DELETE {}", fmt_name(&del.table))))
        }
        Statement::Merge(m) => Some(make_write_stage(format!("MERGE {}", fmt_name(&m.target)))),
        Statement::Truncate(_)
        | Statement::CreateTable(_)
        | Statement::AlterTable(_)
        | Statement::AlterSchema(_)
        | Statement::AlterView(_)
        | Statement::Drop(_)
        | Statement::CreateSchema(_)
        | Statement::CreateConstant(_)
        | Statement::CreateView(_)
        | Statement::CreateFunction(_)
        | Statement::CreateProcedure(_)
        | Statement::CreateRowAccessPolicy(_)
        | Statement::ExportData(_)
        | Statement::LoadData(_)
        | Statement::Declare(_)
        | Statement::Set(_)
        | Statement::If(_)
        | Statement::Case(_)
        | Statement::Loop(_)
        | Statement::While(_)
        | Statement::Repeat(_)
        | Statement::ForIn(_)
        | Statement::BeginEnd(_)
        | Statement::ExecuteImmediate(_)
        | Statement::Call(_)
        | Statement::Raise(_)
        | Statement::Assert(_)
        | Statement::Transaction(_)
        | Statement::Break
        | Statement::Continue
        | Statement::Return
        | Statement::Invalid(_) => None,
    }
}

fn push_stage(stages: &mut Vec<PlanStage>, kind: StageKind, label: &str, steps: Vec<PlanStep>) {
    let id = u64::try_from(stages.len()).unwrap_or(0);
    let input_stages = if id == 0 { Vec::new() } else { vec![id - 1] };
    let name = format!("S{id:02}: {label}");
    stages.push(make_stage(id, kind, &name, input_stages, steps));
}

fn append_select_stages(stages: &mut Vec<PlanStage>, sel: &Select) {
    if !sel.from.is_empty() {
        let mut input_steps = vec![PlanStep {
            kind: "READ".to_owned(),
            substeps: describe_from_sources(sel),
        }];
        if sel.where_clause.is_some() {
            input_steps.push(PlanStep {
                kind: "FILTER".to_owned(),
                substeps: vec!["WHERE predicate".to_owned()],
            });
        }
        push_stage(stages, StageKind::Input, "Input", input_steps);
    }

    let join_substeps = describe_joins(sel);
    if !join_substeps.is_empty() {
        push_stage(
            stages,
            StageKind::Join,
            "Join+",
            vec![PlanStep {
                kind: "JOIN".to_owned(),
                substeps: join_substeps,
            }],
        );
    }

    if select_has_aggregate(sel) {
        let mut substeps = Vec::new();
        if sel.group_by.is_some() {
            substeps.push("GROUP BY".to_owned());
        }
        if sel.distinct {
            substeps.push("DISTINCT".to_owned());
        }
        if substeps.is_empty() {
            substeps.push("AGGREGATE".to_owned());
        }
        push_stage(
            stages,
            StageKind::Aggregate,
            "Aggregate",
            vec![PlanStep {
                kind: "AGGREGATE".to_owned(),
                substeps,
            }],
        );
    }

    if select_has_window(sel) {
        push_stage(
            stages,
            StageKind::Window,
            "Analytic",
            vec![PlanStep {
                kind: "ANALYTIC_FUNCTION".to_owned(),
                substeps: vec!["WINDOW".to_owned()],
            }],
        );
    }
}

fn build_stages_for_query(query: &Query, write_target: Option<String>) -> Vec<PlanStage> {
    let mut stages: Vec<PlanStage> = Vec::new();
    if let SetExpr::Select(ref sel) = query.body {
        append_select_stages(&mut stages, sel);
    } else {
        push_stage(
            &mut stages,
            StageKind::Input,
            "Input",
            vec![PlanStep {
                kind: "READ".to_owned(),
                substeps: vec!["SET OPERATION".to_owned()],
            }],
        );
    }

    if !query.order_by.is_empty() || query.limit.is_some() {
        let mut substeps = Vec::new();
        if !query.order_by.is_empty() {
            substeps.push(format!("ORDER BY ({} keys)", query.order_by.len()));
        }
        if query.limit.is_some() {
            substeps.push("LIMIT".to_owned());
        }
        push_stage(
            &mut stages,
            StageKind::Sort,
            "Sort+",
            vec![PlanStep {
                kind: "SORT".to_owned(),
                substeps,
            }],
        );
    }

    let out_steps = vec![
        PlanStep {
            kind: "COMPUTE".to_owned(),
            substeps: vec!["PROJECT output columns".to_owned()],
        },
        PlanStep {
            kind: "WRITE".to_owned(),
            substeps: vec![write_target.unwrap_or_else(|| "__output".to_owned())],
        },
    ];
    push_stage(&mut stages, StageKind::Output, "Output", out_steps);
    stages
}

fn make_stage(
    id: u64,
    kind: StageKind,
    name: &str,
    input_stages: Vec<u64>,
    steps: Vec<PlanStep>,
) -> PlanStage {
    PlanStage {
        id,
        kind,
        name: name.to_owned(),
        input_stages,
        status: PlanStageStatus::Pending,
        start_ms: None,
        end_ms: None,
        parallel_inputs: 1,
        completed_parallel_inputs: 0,
        records_read: 0,
        records_written: 0,
        slot_ms: 0,
        shuffle_output_bytes: 0,
        steps,
    }
}

fn describe_from_sources(sel: &Select) -> Vec<String> {
    let mut out = Vec::new();
    for twj in &sel.from {
        out.push(describe_table_factor(&twj.relation));
    }
    out
}

fn describe_table_factor(tf: &TableFactor) -> String {
    match tf {
        TableFactor::Table { name, .. } => format!("FROM {}", fmt_name(name)),
        TableFactor::Unnest { .. } => "FROM UNNEST(...)".to_owned(),
        TableFactor::Derived { .. } => "FROM (SUBQUERY)".to_owned(),
        TableFactor::TableFunction { name, .. } => format!("FROM {}(...)", fmt_name(name)),
        TableFactor::Pivot { .. } => "FROM PIVOT".to_owned(),
        TableFactor::Unpivot { .. } => "FROM UNPIVOT".to_owned(),
        TableFactor::TableSample { .. } => "FROM TABLESAMPLE".to_owned(),
        TableFactor::NestedJoin(_) => "FROM (JOIN)".to_owned(),
    }
}

fn describe_joins(sel: &Select) -> Vec<String> {
    let mut out = Vec::new();
    for twj in &sel.from {
        for join in &twj.joins {
            let kind = match join.kind {
                JoinKind::Inner => "INNER JOIN",
                JoinKind::Left => "LEFT JOIN",
                JoinKind::Right => "RIGHT JOIN",
                JoinKind::Full => "FULL JOIN",
                JoinKind::Cross => "CROSS JOIN",
            };
            out.push(format!("{kind} {}", describe_table_factor(&join.relation)));
        }
    }
    out
}

fn select_has_aggregate(sel: &Select) -> bool {
    if sel.group_by.is_some() || sel.having.is_some() || sel.distinct {
        return true;
    }
    sel.projection.iter().any(|item| match item {
        SelectItem::Expr { expr, .. } => expr_looks_aggregate(expr),
        SelectItem::Wildcard { .. } => false,
    })
}

fn expr_looks_aggregate(expr: &Expr) -> bool {
    if let Expr::Function(f) = expr {
        if f.over.is_none() {
            let upper = fmt_name(&f.name).to_ascii_uppercase();
            return matches!(
                upper.as_str(),
                "COUNT"
                    | "COUNTIF"
                    | "SUM"
                    | "AVG"
                    | "MIN"
                    | "MAX"
                    | "ARRAY_AGG"
                    | "STRING_AGG"
                    | "ANY_VALUE"
                    | "APPROX_COUNT_DISTINCT"
            ) || f.args.iter().any(|a| expr_looks_aggregate(&a.expr));
        }
    }
    if let Expr::Binary { left, right, .. } = expr {
        return expr_looks_aggregate(left) || expr_looks_aggregate(right);
    }
    if let Expr::Unary { expr, .. } | Expr::Cast { expr, .. } = expr {
        return expr_looks_aggregate(expr);
    }
    false
}

fn select_has_window(sel: &Select) -> bool {
    sel.qualify.is_some()
        || !sel.window.is_empty()
        || sel.projection.iter().any(|item| match item {
            SelectItem::Expr { expr, .. } => expr_has_over(expr),
            SelectItem::Wildcard { .. } => false,
        })
}

fn expr_has_over(expr: &Expr) -> bool {
    if let Expr::Function(f) = expr {
        return f.over.is_some();
    }
    if let Expr::Binary { left, right, .. } = expr {
        return expr_has_over(left) || expr_has_over(right);
    }
    if let Expr::Unary { expr, .. } | Expr::Cast { expr, .. } = expr {
        return expr_has_over(expr);
    }
    false
}
