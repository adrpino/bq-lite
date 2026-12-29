use serde::{Deserialize, Serialize};

pub mod common;
pub mod ddl;
pub mod dml;
pub mod expr;
pub mod query;
pub mod script;

pub use common::{
    Collation, DataTypeAst, Ident, NamedWindowDef, ObjectName, OptionEntry, OrderByExpr,
    StructFieldAst, WindowFrame, WindowFrameBound, WindowFrameUnit, WindowSpec,
};
pub use ddl::{
    AlterSchemaStmt, AlterTableAction, AlterTableStmt, AlterViewStmt, ColumnDef,
    CreateConstantStmt, CreateFunctionStmt, CreateProcedureStmt, CreateRowAccessPolicyStmt,
    CreateSchemaStmt, CreateTableKind, CreateTableStmt, CreateViewStmt, DropObjectKind, DropStmt,
    ExportDataStmt, FunctionBody, FunctionKind, LoadDataStmt, ParamMode, RoutineParam,
    TableConstraint,
};
pub use dml::{
    DeleteStmt, InsertMode, InsertSource, InsertStmt, MergeAction, MergeClause, MergeConditionKind,
    MergeStmt, TruncateStmt, UpdateAssignment, UpdatePathStep, UpdateStmt,
};
pub use expr::{
    ArrayAccessKind, BinaryOp, Expr, FunctionArg, FunctionCall, HavingKind, InTarget, IsTest,
    LikeQuantifier, Literal, NullHandling, StructFieldExpr, UnaryOp, WhenBranch,
};
pub use query::{
    Cte, CteDepthSpec, GroupByClause, GroupByItem, Join, JoinConstraint, JoinKind, PipeGroupByItem,
    PipeOp, PipeOrderDir, PipeOrderedItem, PivotSpec, Query, ReplaceItem, Select, SelectAsKind,
    SelectItem, SetColumnMatchMode, SetCorrespondence, SetExpr, SetOpKind, SetQuantifier,
    TableFactor, TableWithJoins, UnpivotSpec, WithClause,
};
pub use script::{
    AssertStmt, BeginEndBlock, CallStmt, CaseStmt, CaseStmtBranch, DeclareStmt,
    ExecuteImmediateStmt, ForInStmt, IfBranch, IfStmt, InvalidStmt, RaiseStmt, RepeatStmt, SetStmt,
    SpannedStatement, StatementSpan, TransactionStmt, WhileStmt,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Statement {
    Query(Box<Query>),
    Insert(Box<InsertStmt>),
    Update(Box<UpdateStmt>),
    Delete(Box<DeleteStmt>),
    Merge(Box<MergeStmt>),
    Truncate(TruncateStmt),
    CreateTable(Box<CreateTableStmt>),
    AlterTable(Box<AlterTableStmt>),
    AlterSchema(AlterSchemaStmt),
    AlterView(Box<AlterViewStmt>),
    Drop(DropStmt),
    CreateSchema(CreateSchemaStmt),
    CreateConstant(Box<CreateConstantStmt>),
    CreateView(Box<CreateViewStmt>),
    CreateFunction(Box<CreateFunctionStmt>),
    CreateProcedure(Box<CreateProcedureStmt>),
    CreateRowAccessPolicy(Box<CreateRowAccessPolicyStmt>),
    ExportData(Box<ExportDataStmt>),
    LoadData(Box<LoadDataStmt>),
    Declare(Box<DeclareStmt>),
    Set(Box<SetStmt>),
    If(Box<IfStmt>),
    Case(Box<CaseStmt>),
    Loop(Vec<SpannedStatement>),
    While(Box<WhileStmt>),
    Repeat(Box<RepeatStmt>),
    ForIn(Box<ForInStmt>),
    BeginEnd(Box<BeginEndBlock>),
    ExecuteImmediate(Box<ExecuteImmediateStmt>),
    Call(CallStmt),
    Raise(Box<RaiseStmt>),
    Assert(Box<AssertStmt>),
    Transaction(TransactionStmt),
    Break,
    Continue,
    Return,
    /// Fails when it runs, see [`InvalidStmt`].
    Invalid(InvalidStmt),
}
