//! What a SQL statement says, before we know whether it makes sense.

use super::{
    branch::BranchStatement, copy::Copy, like::Like, pg::Level, pg::functions::PgFunction,
    scalar::ScalarFunction, search::SearchFunction, sequence::SequenceStatement,
    text::TextFunction, time::TimeFunction, trigger::TriggerStatement,
};
use crate::{
    btree::Order,
    relational::{KeyPart, Numbering, OnDelete, Size, Type, Value, series::Keep},
};

/// Deepest expression. Builds without optimization need about 10 KB of stack for
/// each level, and threads usually have 2 MB.
pub const MAX_DEPTH: usize = 100;

#[derive(Clone, Debug, PartialEq)]
pub enum Statement {
    CreateTable(CreateTable),
    AlterTable(AlterTable),
    CreateIndex(CreateIndex),
    DropTable(Drop),
    DropIndex(Drop),
    CreateView(CreateView),
    DropView(Drop),
    Insert(Insert),
    Copy(Copy),
    Update(Update),
    Delete(Delete),
    Take(Take),
    Select(Select),
    /// Describe how the rows for a statement would be found.
    Explain(Box<Statement>),
    Begin,
    Commit,
    Rollback,
    /// SAVEPOINT, RELEASE and ROLLBACK TO, with the name of the savepoint.
    Savepoint(String),
    Release(String),
    RollbackTo(String),
    Branch(BranchStatement),
    Sequence(SequenceStatement),
    Trigger(TriggerStatement),
    /// COMMENT ON, which changes nothing.
    Comment,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Parsed {
    pub statement: Statement,
    /// All queries inside expressions. Each one comes after those inside of it.
    pub subqueries: Vec<Subquery>,
    /// The number of parameters.
    pub parameters: usize,
    /// It uses a function for sizes, so these have to be found before it runs.
    pub uses_sizes: bool,
    /// It reads the catalog, or uses a function that does.
    pub uses_catalog: bool,
    /// The parameters that are arrays, such as in `= ANY($1)` or `$1::int[]`, with the type
    /// of their elements if the statement says it. An array is a text, as PostgreSQL writes it.
    pub arrays: Vec<(usize, Option<Type>)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Subquery {
    /// Empty if this combines others.
    pub select: Select,
    /// The queries whose rows this combines, one after the other.
    pub combined: Vec<Combined>,
    pub wanted: Wanted,
    /// The subquery around this one, if it is not directly in the statement.
    pub parent: Option<usize>,
    /// How a query in FROM is called. Can be empty.
    pub name: String,
    /// Other names for the first columns of a query in FROM.
    pub columns: Vec<String>,
    /// This is the query of a view, which can only use its own tables.
    pub is_view: bool,
    /// A function in FROM, such as `unnest(i.indkey)`, which can use the tables before it in
    /// FROM, as in PostgreSQL.
    pub is_lateral: bool,
}

impl Statement {
    /// Who may run this. A new kind of statement has to say it here, so there is no `_`.
    pub fn level(&self) -> Level {
        match self {
            Statement::Select(_)
            | Statement::Explain(_)
            | Statement::Begin
            | Statement::Commit
            | Statement::Rollback
            | Statement::Savepoint(_)
            | Statement::Release(_)
            | Statement::RollbackTo(_)
            | Statement::Branch(BranchStatement::Show | BranchStatement::Use(_)) => Level::Reader,
            // It changes what everyone sees, and drops what others did since.
            Statement::Branch(BranchStatement::Restore { .. }) => Level::Admin,
            Statement::Branch(BranchStatement::Create { .. } | BranchStatement::Drop(_))
            | Statement::CreateTable(_)
            | Statement::AlterTable(_)
            | Statement::CreateIndex(_)
            | Statement::DropTable(_)
            | Statement::DropIndex(_)
            | Statement::CreateView(_)
            | Statement::DropView(_)
            | Statement::Insert(_)
            | Statement::Copy(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Take(_)
            | Statement::Sequence(_)
            | Statement::Trigger(_)
            | Statement::Comment => Level::Editor,
        }
    }

    /// Returns whether this can take long, or change a lot, so that it should have a
    /// transaction without a time limit.
    pub fn is_long(&self) -> bool {
        match self {
            Statement::CreateIndex(_) | Statement::DropTable(_) | Statement::DropIndex(_) => true,
            Statement::AlterTable(alter) => {
                let mut changes = alter.changes.iter();
                changes.any(|change| match change {
                    TableChange::AddConstraint(_)
                    | TableChange::DropColumn { .. }
                    | TableChange::SetType { .. }
                    | TableChange::SetNotNull { not_null: true, .. }
                    | TableChange::DropConstraint { .. } => true,
                    TableChange::AddColumn { checks, .. } => !checks.is_empty(),
                    TableChange::RenameColumn { .. }
                    | TableChange::RenameTable(_)
                    | TableChange::SetNotNull { .. }
                    | TableChange::SetDefault { .. }
                    | TableChange::Keep(_)
                    | TableChange::Lease(_)
                    | TableChange::Retry(_)
                    | TableChange::RenameConstraint { .. } => false,
                })
            }
            _ => false,
        }
    }
}

/// One of the queries of a UNION, EXCEPT or INTERSECT.
#[derive(Clone, Debug, PartialEq)]
pub struct Combined {
    /// Its position in `Parsed::subqueries`.
    pub query: usize,
    /// How to combine it with everything before it. Has no meaning for the first one.
    pub operation: Operation,
    /// Keeps duplicates.
    pub is_all: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Operation {
    Union,
    Except,
    Intersect,
}

impl Operation {
    pub fn name(self) -> &'static str {
        match self {
            Operation::Union => "UNION",
            Operation::Except => "EXCEPT",
            Operation::Intersect => "INTERSECT",
        }
    }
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
    /// All rows, for a query in FROM.
    Rows,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CreateTable {
    pub name: String,
    pub if_not_exists: bool,
    pub columns: Vec<ColumnDefinition>,
    /// Empty if there is none.
    pub primary_key: Vec<String>,
    pub unique: Vec<Unique>,
    pub foreign_keys: Vec<ForeignKeyDefinition>,
    pub checks: Vec<CheckDefinition>,
    /// For `CREATE TIMESERIES TABLE`.
    pub series: Option<SeriesDefinition>,
    /// For `CREATE QUEUE TABLE`.
    pub queue: Option<QueueDefinition>,
}

/// `LEASE 30 SECONDS RETRY 5` in `CREATE QUEUE TABLE`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct QueueDefinition {
    /// How long a message that was taken is held, in microseconds. Without it, 30 seconds.
    pub lease: Option<i64>,
    /// How many times a message can be taken, or `Some(None)` for `FOREVER`. Without it, any
    /// number of times.
    pub retry: Option<Option<i64>>,
}

/// `TAKE 10 FROM jobs FOR 5 MINUTES`: takes messages from a queue.
#[derive(Clone, Debug, PartialEq)]
pub struct Take {
    pub table: String,
    pub count: u64,
    /// For how long they are held, in microseconds. Without it, as long as the queue says.
    pub lease: Option<i64>,
    /// For how long it waits for a message if there is none, in microseconds. Only a
    /// connection with a timer can do that: see `Connection::run_with_timer`.
    pub wait: Option<i64>,
}

/// `SERIES (device_id, time)` in `CREATE TIMESERIES TABLE`.
#[derive(Clone, Debug, PartialEq)]
pub struct SeriesDefinition {
    /// The columns that say what a row belongs to.
    pub columns: Vec<String>,
    /// The column with the time of a row.
    pub time: String,
    /// `KEEP 30 DAYS`: how long rows are kept. Without it, forever.
    pub keep: Option<Keep>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AlterTable {
    pub name: String,
    pub if_exists: bool,
    /// Made one after the other.
    pub changes: Vec<TableChange>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TableChange {
    /// `KEEP 90 DAYS` or `KEEP FOREVER`, for a time series.
    Keep(Option<Keep>),
    /// `LEASE 2 MINUTES`, for a queue, in microseconds.
    Lease(i64),
    /// `RETRY 5` or `RETRY FOREVER`, for a queue.
    Retry(Option<i64>),
    AddColumn {
        column: ColumnDefinition,
        if_not_exists: bool,
        checks: Vec<CheckDefinition>,
    },
    AddConstraint(Constraint),
    DropColumn {
        name: String,
        if_exists: bool,
        cascade: bool,
    },
    RenameColumn {
        old: String,
        new: String,
    },
    RenameTable(String),
    SetNotNull {
        column: String,
        not_null: bool,
    },
    /// Without a default, it is NULL.
    SetDefault {
        column: String,
        default: Option<Expression>,
    },
    SetType {
        column: String,
        column_type: Type,
        size: Size,
        /// What each row gets, from its old values. Without it, the old value as the new type.
        using: Option<Expression>,
    },
    DropConstraint {
        name: String,
        if_exists: bool,
    },
    RenameConstraint {
        old: String,
        new: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Constraint {
    /// The names of its columns.
    PrimaryKey(Vec<String>),
    Unique(Unique),
    ForeignKey(ForeignKeyDefinition),
    Check(CheckDefinition),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CheckDefinition {
    pub name: Option<String>,
    pub condition: Expression,
    /// The text of the condition, which `parse_condition` reads.
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ForeignKeyDefinition {
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub parent: String,
    /// Empty for the primary key.
    pub parent_columns: Vec<String>,
    pub on_delete: OnDelete,
    pub on_update: OnDelete,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnDefinition {
    pub name: String,
    pub column_type: Type,
    pub size: Size,
    pub not_null: bool,
    pub default: Option<Expression>,
    pub numbering: Numbering,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Unique {
    pub name: Option<String>,
    pub columns: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CreateIndex {
    /// Without a name, it gets one like in PostgreSQL.
    pub name: Option<String>,
    pub table: String,
    pub columns: Vec<(KeyPart, Order)>,
    /// The text of the condition of a partial index.
    pub condition: Option<String>,
    pub unique: bool,
    pub if_not_exists: bool,
    /// `USING gin`: a full-text index. Its only column is `to_tsvector(...)`.
    pub is_full_text: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Drop {
    pub names: Vec<String>,
    pub if_exists: bool,
    /// Also drop the foreign keys of other tables that need this.
    pub cascade: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CreateView {
    pub name: String,
    /// The names of its columns. If there are none, they are those of the query.
    pub columns: Vec<String>,
    /// The text of the query.
    pub query: String,
    pub if_not_exists: bool,
    pub or_replace: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Insert {
    pub table: String,
    /// `None` means all columns, in the order of the table.
    pub columns: Option<Vec<String>>,
    pub source: InsertSource,
    pub on_conflict: Option<OnConflict>,
    /// What to return for each new row.
    pub returning: Vec<SelectItem>,
}

/// What to do if there already is a row with the same values in a unique index.
#[derive(Clone, Debug, PartialEq)]
pub struct OnConflict {
    /// Without this, any unique index counts.
    pub target: Option<ConflictTarget>,
    /// Without this, the new row is left out.
    pub update: Option<ConflictUpdate>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ConflictTarget {
    /// What a unique index has. The condition is for a partial one.
    Columns {
        parts: Vec<KeyPart>,
        condition: Option<Expression>,
    },
    /// The name of a unique index or primary key.
    Constraint(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ConflictUpdate {
    /// The new value for each column that changes.
    pub assignments: Vec<(String, Expression)>,
    /// If this is not true, the old row stays as it is.
    pub filter: Option<Expression>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum InsertSource {
    /// `None` is DEFAULT. Rows can be shorter than the columns of the table.
    Values(Vec<Vec<Option<Expression>>>),
    Query(Box<Select>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub table: TableReference,
    /// The new value for each column that changes.
    pub assignments: Vec<(String, Expression)>,
    pub filter: Option<Expression>,
    /// What to return of each changed row, as it is afterwards.
    pub returning: Vec<SelectItem>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Delete {
    pub table: TableReference,
    pub filter: Option<Expression>,
    /// What to return of each deleted row.
    pub returning: Vec<SelectItem>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Select {
    /// Return equal rows only once.
    pub distinct: bool,
    /// `DISTINCT ON (...)`: of the rows with equal values of these, only the first in the
    /// order of ORDER BY.
    pub distinct_on: Vec<Expression>,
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
    /// For a query, this only has the alias.
    pub table: TableReference,
    /// The position of the query in `Parsed::subqueries`, if it is not a table.
    pub query: Option<usize>,
    /// LEFT JOIN: rows without a match are returned too, with NULL for this table.
    pub is_left: bool,
    pub on: Option<Expression>,
    /// `JOIN ... USING (a, b)`: columns that are equal to those of the same names in the
    /// tables before. A name without its table finds the one before.
    pub using: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OrderTerm {
    pub expression: Expression,
    pub direction: Direction,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Direction {
    pub descending: bool,
    pub nulls_first: bool,
}

#[derive(Clone, Debug, PartialEq)]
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
    /// The time when the transaction started.
    Now,
    RandomUuid,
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
    /// A text and a pattern.
    Like(Box<Expression>, Box<Expression>, Like),
    /// The value as another type, and the most characters if that is a limited text.
    Cast(Box<Expression>, Type, Size),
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
    /// A calculation with one time, see `time.rs`.
    Time(TimeFunction, Box<Expression>),
    /// `||` or a function for texts.
    Text(TextFunction, Vec<Expression>),
    /// A function for numbers or for the parts of a time, or `greatest` or `least`.
    Scalar(ScalarFunction, Vec<Expression>),
    /// A function of PostgreSQL for its catalog, or one that reads it.
    Pg(PgFunction, Vec<Expression>),
    /// A function of full-text search, or `@@`.
    Search(SearchFunction, Vec<Expression>),
    /// The size in bytes of the database, or of what the argument names.
    Size(SizeFunction, Box<Expression>),
    /// A member of a JSON object or array: `->`.
    Member(Box<Expression>, Box<Expression>),
    /// The same as a text: `->>`.
    MemberText(Box<Expression>, Box<Expression>),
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
        /// For `string_agg`: what is put between the texts.
        separator: Option<String>,
        /// ORDER BY inside the parentheses: the order in which the values are taken.
        order: Vec<OrderTerm>,
    },
    /// `row_number() OVER (PARTITION BY ... ORDER BY ...)`: the number of the row among those
    /// with the same values of `partition`. Only as a whole column of the result.
    RowNumber {
        partition: Vec<Expression>,
        order: Vec<OrderTerm>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizeFunction {
    /// `pg_database_size`.
    Database,
    /// `pg_table_size`: the rows, overflow pages included, but not the indexes.
    Table,
    /// `pg_indexes_size`: all indexes of a table.
    Indexes,
    /// `pg_relation_size`: a table without its indexes, or an index.
    Relation,
    /// `pg_total_relation_size`: a table with its indexes.
    TotalRelation,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Function {
    Count,
    Sum,
    Average,
    Min,
    Max,
    /// `string_agg(text, separator)`, in the order of the rows.
    StringAgg,
    /// `array_agg(value)`: the values, NULL too, as an array written as a text, such as
    /// `{a,b}`.
    ArrayAgg,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Comparison {
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    /// `IS DISTINCT FROM`: like `NotEqual`, but NULL is a value like any other, so this is never
    /// NULL.
    Distinct,
    NotDistinct,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Arithmetic {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    /// `&` and `|` of integers.
    BitAnd,
    BitOr,
}

impl Expression {
    /// Calls `visit` for the position of each subquery.
    fn for_each_query(&mut self, visit: &mut dyn FnMut(&mut usize)) {
        match self {
            Expression::Constant(_)
            | Expression::Parameter(_)
            | Expression::Now
            | Expression::RandomUuid
            | Expression::Column { .. } => {}
            Expression::Subquery(query) => visit(query),
            Expression::InSubquery(value, query) => {
                value.for_each_query(visit);
                visit(query);
            }
            Expression::Not(value)
            | Expression::Plus(value)
            | Expression::Negate(value)
            | Expression::IsNull(value)
            | Expression::Absolute(value)
            | Expression::Time(_, value)
            | Expression::Size(_, value)
            | Expression::Cast(value, ..) => value.for_each_query(visit),
            Expression::And(all)
            | Expression::Or(all)
            | Expression::Coalesce(all)
            | Expression::Text(_, all)
            | Expression::Scalar(_, all)
            | Expression::Search(_, all)
            | Expression::Pg(_, all) => {
                all.iter_mut().for_each(|each| each.for_each_query(visit));
            }
            Expression::Compare(_, left, right)
            | Expression::Arithmetic(_, left, right)
            | Expression::Member(left, right)
            | Expression::MemberText(left, right)
            | Expression::Like(left, right, _)
            | Expression::NullIf(left, right) => {
                left.for_each_query(visit);
                right.for_each_query(visit);
            }
            Expression::Between(value, low, high) => {
                for each in [value, low, high] {
                    each.for_each_query(visit);
                }
            }
            Expression::In(value, list) => {
                value.for_each_query(visit);
                list.iter_mut().for_each(|each| each.for_each_query(visit));
            }
            Expression::Case {
                operand,
                branches,
                otherwise,
            } => {
                for each in operand.iter_mut().chain(otherwise) {
                    each.for_each_query(visit);
                }
                for (when, then) in branches {
                    when.for_each_query(visit);
                    then.for_each_query(visit);
                }
            }
            Expression::Aggregate {
                argument, order, ..
            } => {
                if let Some(each) = argument {
                    each.for_each_query(visit);
                }
                for term in order {
                    term.expression.for_each_query(visit);
                }
            }
            Expression::RowNumber { partition, order } => {
                let order = order.iter_mut().map(|term| &mut term.expression);
                partition
                    .iter_mut()
                    .chain(order)
                    .for_each(|each| each.for_each_query(visit));
            }
        }
    }
}

impl SelectItem {
    fn for_each_query(&mut self, visit: &mut dyn FnMut(&mut usize)) {
        if let SelectItem::Expression { expression, .. } = self {
            expression.for_each_query(visit);
        }
    }
}

impl Select {
    /// The `row_number()` columns: what they are numbered by, and in which order.
    pub fn row_numbers(&self) -> impl Iterator<Item = (&[Expression], &[OrderTerm])> {
        self.items.iter().filter_map(|item| match item {
            SelectItem::Expression {
                expression: Expression::RowNumber { partition, order },
                ..
            } => Some((&partition[..], &order[..])),
            _ => None,
        })
    }

    /// Calls `visit` for the position of each query directly in this one.
    pub fn for_each_query(&mut self, visit: &mut dyn FnMut(&mut usize)) {
        for item in &mut self.items {
            item.for_each_query(visit);
        }
        for from in &mut self.from {
            from.query.iter_mut().for_each(&mut *visit);
            from.on.iter_mut().for_each(|on| on.for_each_query(visit));
        }
        let order = self.order.iter_mut().map(|term| &mut term.expression);
        let parts = self.filter.iter_mut().chain(&mut self.group);
        let parts = parts.chain(&mut self.distinct_on);
        let parts = parts.chain(&mut self.having).chain(order);
        for part in parts.chain(&mut self.limit).chain(&mut self.offset) {
            part.for_each_query(visit);
        }
    }
}

impl Subquery {
    /// Like `Select::for_each_query`.
    pub fn for_each_query(&mut self, visit: &mut dyn FnMut(&mut usize)) {
        self.select.for_each_query(visit);
        for part in &mut self.combined {
            visit(&mut part.query);
        }
    }
}

impl Statement {
    fn for_each_query(&mut self, visit: &mut dyn FnMut(&mut usize)) {
        match self {
            Statement::Select(select) => select.for_each_query(visit),
            Statement::Explain(statement) => statement.for_each_query(visit),
            Statement::Insert(insert) => {
                match &mut insert.source {
                    InsertSource::Query(select) => select.for_each_query(visit),
                    InsertSource::Values(rows) => {
                        let values = rows.iter_mut().flatten().flatten();
                        values.for_each(|value| value.for_each_query(visit));
                    }
                }
                if let Some(OnConflict { target, update }) = &mut insert.on_conflict {
                    if let Some(ConflictTarget::Columns { condition, .. }) = target {
                        let condition = condition.iter_mut();
                        condition.for_each(|each| each.for_each_query(visit));
                    }
                    if let Some(ConflictUpdate {
                        assignments,
                        filter,
                    }) = update
                    {
                        let values = assignments.iter_mut().map(|(_, value)| value);
                        let values = values.chain(filter);
                        values.for_each(|value| value.for_each_query(visit));
                    }
                }
                let returning = insert.returning.iter_mut();
                returning.for_each(|item| item.for_each_query(visit));
            }
            Statement::Update(update) => {
                let values = update.assignments.iter_mut().map(|(_, value)| value);
                let values = values.chain(&mut update.filter);
                values.for_each(|value| value.for_each_query(visit));
                update
                    .returning
                    .iter_mut()
                    .for_each(|item| item.for_each_query(visit));
            }
            Statement::Delete(delete) => {
                let filter = delete.filter.iter_mut();
                filter.for_each(|filter| filter.for_each_query(visit));
                delete
                    .returning
                    .iter_mut()
                    .for_each(|item| item.for_each_query(visit));
            }
            _ => {}
        }
    }
}

impl Parsed {
    /// Sorts the subqueries so that each one comes after all that have to be known before:
    /// those inside of it, and the queries in FROM of the queries around it.
    pub fn arrange(&mut self) {
        let count = self.subqueries.len();
        // The queries in each one, and at the end those directly in the statement.
        let mut inside = vec![Vec::new(); count + 1];
        for is_table in [true, false] {
            for (position, subquery) in self.subqueries.iter().enumerate() {
                if (subquery.wanted == Wanted::Rows) == is_table {
                    inside[subquery.parent.unwrap_or(count)].push(position);
                }
            }
        }
        let mut new_positions = vec![0; count];
        let mut next = 0;
        let mut open = vec![(count, 0)];
        while let Some((query, done)) = open.last_mut() {
            match inside[*query].get(*done) {
                Some(inner) => {
                    *done += 1;
                    open.push((*inner, 0));
                }
                None => {
                    if let Some(position) = new_positions.get_mut(*query) {
                        *position = next;
                        next += 1;
                    }
                    open.pop();
                }
            }
        }

        let renumber = &mut |query: &mut usize| *query = new_positions[*query];
        self.statement.for_each_query(renumber);
        let mut arranged: Vec<_> = self.subqueries.drain(..).enumerate().collect();
        arranged.sort_by_key(|(position, _)| new_positions[*position]);
        for (_, mut subquery) in arranged {
            subquery.for_each_query(renumber);
            subquery.parent.iter_mut().for_each(&mut *renumber);
            self.subqueries.push(subquery);
        }
    }
}
