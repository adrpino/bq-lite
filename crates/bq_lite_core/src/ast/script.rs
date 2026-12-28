use serde::{Deserialize, Serialize};

use crate::error::{BqError, SourceSpan};

use super::{DataTypeAst, Expr, Ident, ObjectName, Statement};

/// 1-based source location and trimmed SQL text for a parsed script statement.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatementSpan {
    pub start_line: usize,
    pub start_column: usize,
    pub end_line: usize,
    pub end_column: usize,
    pub text: String,
}

/// A parsed `GoogleSQL` statement paired with its source span in the script.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "StoredStatement")]
pub struct SpannedStatement {
    pub stmt: Statement,
    pub span: StatementSpan,
}

/// Procedures saved by older versions hold their statements without a span.
#[derive(Deserialize)]
#[serde(untagged)]
enum StoredStatement {
    Spanned {
        stmt: Box<Statement>,
        span: StatementSpan,
    },
    Plain(Box<Statement>),
}

impl From<StoredStatement> for SpannedStatement {
    fn from(stored: StoredStatement) -> Self {
        match stored {
            StoredStatement::Spanned { stmt, span } => Self { stmt: *stmt, span },
            StoredStatement::Plain(stmt) => Self {
                stmt: *stmt,
                span: StatementSpan::default(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeclareStmt {
    pub vars: Vec<Ident>,
    pub ty: Option<DataTypeAst>,
    pub default_expr: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetStmt {
    pub targets: Vec<Ident>,
    pub parenthesized: bool,
    pub value: Expr,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IfBranch {
    pub condition: Expr,
    pub body: Vec<SpannedStatement>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IfStmt {
    pub branches: Vec<IfBranch>,
    pub else_body: Option<Vec<SpannedStatement>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaseStmtBranch {
    pub condition: Expr,
    pub body: Vec<SpannedStatement>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaseStmt {
    pub operand: Option<Expr>,
    pub branches: Vec<CaseStmtBranch>,
    pub else_body: Option<Vec<SpannedStatement>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WhileStmt {
    pub condition: Expr,
    pub body: Vec<SpannedStatement>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepeatStmt {
    pub body: Vec<SpannedStatement>,
    pub until: Expr,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForInStmt {
    pub var: Ident,
    pub query: Box<super::Query>,
    pub body: Vec<SpannedStatement>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BeginEndBlock {
    pub body: Vec<SpannedStatement>,
    pub exception_body: Option<Vec<SpannedStatement>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecuteImmediateStmt {
    pub sql: Expr,
    pub into: Vec<Ident>,
    pub using: Vec<(Expr, Option<Ident>)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallStmt {
    pub name: ObjectName,
    pub args: Vec<Expr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RaiseStmt {
    pub message: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssertStmt {
    pub condition: Expr,
    pub description: Option<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransactionStmt {
    Begin,
    Commit,
    Rollback,
}

/// A statement whose syntax is right but that `BigQuery` rejects before it runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvalidStmt {
    pub message: String,
    pub span: Option<SourceSpan>,
}

impl InvalidStmt {
    #[must_use]
    pub fn new(error: &BqError) -> Self {
        Self {
            message: error.message.clone(),
            span: error.span,
        }
    }

    #[must_use]
    pub fn to_error(&self) -> Box<BqError> {
        let mut error = BqError::query(self.message.clone());
        error.span = self.span;
        error
    }
}
