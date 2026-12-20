//! What a SQL statement says, before we know whether it makes sense.

use crate::relational::{Numbering, OnDelete, Type, Value};

/// Deepest expression. Builds without optimization need about 10 KB of stack for
/// each level, and threads usually have 2 MB.
pub const MAX_DEPTH: usize = 100;

#[derive(Debug, PartialEq)]
pub enum Statement {
    CreateTable(CreateTable),
    CreateIndex(CreateIndex),
    DropTable(Drop),
    DropIndex(Drop),
    Insert(Insert),
    Update(Update),
    Delete(Delete),
    Select(Select),
    /// Describe how the rows for a statement would be found.
    Explain(Box<Statement>),
    Begin,
    Commit,
    Rollback,
}

#[derive(Debug, PartialEq)]
pub struct Parsed {
    pub statement: Statement,
    /// All queries inside expressions. Each one comes after those inside of it.
    pub subqueries: Vec<Subquery>,
    /// The number of parameters.
    pub parameters: usize,
}

#[derive(Debug, PartialEq)]
pub struct Subquery {
    pub select: Select,
    pub wanted: Wanted,
    /// The subquery around this one, if it is not directly in the statement.
    pub parent: Option<usize>,
}

/// What a statement needs from a subquery.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Wanted {
    /// The value of the only row, or NULL without one.
    Value,
    /// All values of the only column.
    List,
    /// Whether there is a row.
    Exists,
}

#[derive(Debug, PartialEq)]
pub struct CreateTable {
    pub name: String,
    pub if_not_exists: bool,
    pub columns: Vec<ColumnDefinition>,
    /// Empty if there is none.
    pub primary_key: Vec<String>,
    pub unique: Vec<Unique>,
    pub foreign_keys: Vec<ForeignKeyDefinition>,
}

#[derive(Debug, PartialEq)]
pub struct ForeignKeyDefinition {
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub parent: String,
    /// Empty for the primary key.
    pub parent_columns: Vec<String>,
    pub on_delete: OnDelete,
}

#[derive(Debug, PartialEq)]
pub struct ColumnDefinition {
    pub name: String,
    pub column_type: Type,
    pub max_length: Option<u32>,
    pub not_null: bool,
    pub default: Option<Expression>,
    pub numbering: Numbering,
}

#[derive(Debug, PartialEq)]
pub struct Unique {
    pub name: Option<String>,
    pub columns: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub struct CreateIndex {
    pub name: String,
    pub table: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub if_not_exists: bool,
}

#[derive(Debug, PartialEq)]
pub struct Drop {
    pub names: Vec<String>,
    pub if_exists: bool,
    /// Also drop the foreign keys of other tables that need this.
    pub cascade: bool,
}

#[derive(Debug, PartialEq)]
pub struct Insert {
    pub table: String,
    /// `None` means all columns, in the order of the table.
    pub columns: Option<Vec<String>>,
    pub source: InsertSource,
    /// What to return for each new row.
    pub returning: Vec<SelectItem>,
}

#[derive(Debug, PartialEq)]
pub enum InsertSource {
    Values(Vec<Vec<Expression>>),
    Query(Box<Select>),
}

#[derive(Debug, PartialEq)]
pub struct Update {
    pub table: TableReference,
    /// The new value for each column that changes.
    pub assignments: Vec<(String, Expression)>,
    pub filter: Option<Expression>,
}

#[derive(Debug, PartialEq)]
pub struct Delete {
    pub table: TableReference,
    pub filter: Option<Expression>,
}

#[derive(Debug, PartialEq)]
pub struct Select {
    /// Return equal rows only once.
    pub distinct: bool,
    pub items: Vec<SelectItem>,
    pub from: Vec<FromTable>,
    pub filter: Option<Expression>,
    pub group: Vec<Expression>,
    /// Which groups to return.
    pub having: Option<Expression>,
    pub order: Vec<OrderTerm>,
    pub limit: Option<Expression>,
    pub offset: Option<Expression>,
}

/// A table in FROM. It is joined with all tables before it.
#[derive(Clone, Debug, PartialEq)]
pub struct FromTable {
    pub table: TableReference,
    /// LEFT JOIN: rows without a match are returned too, with NULL for this table.
    pub is_left: bool,
    pub on: Option<Expression>,
}

#[derive(Debug, PartialEq)]
pub struct OrderTerm {
    pub expression: Expression,
    pub direction: Direction,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Direction {
    pub descending: bool,
    pub nulls_first: bool,
}

#[derive(Debug, PartialEq)]
pub enum SelectItem {
    All,
    /// All columns of the table with this name.
    AllOf(String),
    Expression {
        expression: Expression,
        /// How the column is called in the result, unless it is just a column.
        name: String,
        has_alias: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableReference {
    pub name: String,
    pub alias: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expression {
    Constant(Value),
    /// A value that is passed next to the SQL text, counted from 0.
    Parameter(usize),
    Column {
        table: Option<String>,
        name: String,
    },
    Not(Box<Expression>),
    /// A `+` without effect, which still needs a number.
    Plus(Box<Expression>),
    Negate(Box<Expression>),
    IsNull(Box<Expression>),
    /// All of them. These are lists, because there can be hundreds, which would
    /// make a very deep tree.
    And(Vec<Expression>),
    Or(Vec<Expression>),
    Compare(Comparison, Box<Expression>, Box<Expression>),
    Arithmetic(Arithmetic, Box<Expression>, Box<Expression>),
    /// A value, the smallest and the largest one that it may have. The value is not
    /// copied into two comparisons, as that would double it for each nested one.
    Between(Box<Expression>, Box<Expression>, Box<Expression>),
    In(Box<Expression>, Vec<Expression>),
    /// The value as another type, and the most characters if that is a limited text.
    Cast(Box<Expression>, Type, Option<u32>),
    Case {
        /// What to compare with each `WHEN`. Without it, those are conditions.
        operand: Option<Box<Expression>>,
        /// Each `WHEN` and its `THEN`.
        branches: Vec<(Expression, Expression)>,
        otherwise: Option<Box<Expression>>,
    },
    /// The first one that is not NULL.
    Coalesce(Vec<Expression>),
    /// The first one, or NULL if both are equal.
    NullIf(Box<Expression>, Box<Expression>),
    Absolute(Box<Expression>),
    /// The result of a subquery, by its position in `Parsed::subqueries`.
    Subquery(usize),
    /// Whether the value is in the result of a subquery.
    InSubquery(Box<Expression>, usize),
    /// Calculated from all rows of a group.
    Aggregate {
        function: Function,
        /// `None` for `COUNT(*)`.
        argument: Option<Box<Expression>>,
        distinct: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Function {
    Count,
    Sum,
    Average,
    Min,
    Max,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Comparison {
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Arithmetic {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
}
