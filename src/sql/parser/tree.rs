//! What the grammar reads of expressions and queries, before `parse.rs` makes our syntax tree
//! of it. It only says what was written. What a name means, which functions there are and
//! what is not supported is decided there.

/// A name as it is meant: in lower case, unless it was in quotes.
#[derive(Clone, Debug, PartialEq)]
pub struct Name {
    pub value: String,
    pub quoted: bool,
}

impl Name {
    pub fn new(value: &str) -> Self {
        Self {
            value: value.to_owned(),
            quoted: false,
        }
    }

    /// Whether it is this word, written without quotes.
    pub fn is(&self, word: &str) -> bool {
        !self.quoted && self.value.eq_ignore_ascii_case(word)
    }
}

/// A name with those before it, such as `public.users`. Never empty.
pub type Path = Vec<Name>;

/// A path as it is shown in an error.
pub fn shown(path: &[Name]) -> String {
    let names: Vec<_> = path.iter().map(|name| name.value.as_str()).collect();
    names.join(".")
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Name(Name),
    /// Two names or more: `t.a`.
    Path(Path),
    Null,
    Boolean(bool),
    /// As it was written.
    Number(String),
    Text(String),
    /// The digits of `X'0aff'`.
    Hex(String),
    /// `?`, `?1` or `$1`.
    Parameter(String),
    /// In parentheses.
    Nested(Box<Expr>),
    Unary(Unary, Box<Expr>),
    Binary(Box<Expr>, Binary, Box<Expr>),
    IsNull(Box<Expr>),
    IsNotNull(Box<Expr>),
    IsDistinct {
        left: Box<Expr>,
        right: Box<Expr>,
        negated: bool,
    },
    Between {
        value: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    InList {
        value: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    InQuery {
        value: Box<Expr>,
        query: Box<Query>,
        negated: bool,
    },
    /// `LIKE` and `ILIKE`, as words.
    Like {
        value: Box<Expr>,
        pattern: Box<Expr>,
        escape: Option<Box<Expr>>,
        /// `LIKE ANY`.
        any: bool,
        ignores_case: bool,
        negated: bool,
    },
    /// `left = ANY (right)` or `left <> ALL (right)`.
    AnyOrAll {
        left: Box<Expr>,
        operator: Binary,
        right: Box<Expr>,
        is_all: bool,
    },
    Case {
        operand: Option<Box<Expr>>,
        /// Each `WHEN` and its `THEN`.
        branches: Vec<(Expr, Expr)>,
        otherwise: Option<Box<Expr>>,
    },
    /// `CAST(value AS type)` or `value::type`.
    Cast(Box<Expr>, Box<DataType>),
    /// `DATE '2026-12-31'`.
    TypedText(Box<DataType>, String),
    /// `INTERVAL '1 day'`, or `INTERVAL '1' DAY` with a unit.
    Interval {
        value: Box<Expr>,
        unit: Option<String>,
        /// With a precision or `TO`, which we do not have.
        has_more: bool,
    },
    Function(Box<Function>),
    /// `array[1]`, `(row).field` and the like: something, and what is taken of it, one after
    /// the other.
    Access(Box<Expr>, Vec<Access>),
    Substring {
        text: Box<Expr>,
        from: Option<Box<Expr>>,
        length: Option<Box<Expr>>,
    },
    Trim {
        side: Option<TrimSide>,
        /// The characters to take away.
        what: Option<Box<Expr>>,
        text: Box<Expr>,
    },
    /// `POSITION(wanted IN text)`.
    Position {
        wanted: Box<Expr>,
        text: Box<Expr>,
    },
    /// `EXTRACT(field FROM time)`.
    Extract {
        field: String,
        time: Box<Expr>,
    },
    Subquery(Box<Query>),
    Exists {
        query: Box<Query>,
        negated: bool,
    },
    /// `ARRAY[1, 2]`.
    Array(Vec<Expr>),
    /// `(1, 2)`.
    Row(Vec<Expr>),
    /// `value COLLATE name`.
    Collate(Box<Expr>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Access {
    /// `.name`
    Field(Name),
    /// `[index]`
    Index(Expr),
    /// `[from:to]`
    Slice,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrimSide {
    Both,
    Leading,
    Trailing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unary {
    Not,
    Minus,
    Plus,
    /// One that we do not have, as it was written.
    Other(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binary {
    And,
    Or,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Plus,
    Minus,
    Multiply,
    Divide,
    Modulo,
    StringConcat,
    BitwiseAnd,
    BitwiseOr,
    /// `~`, `~*`, `!~` and `!~*`.
    RegexMatch {
        negated: bool,
        ignores_case: bool,
    },
    /// `~~`, `~~*`, `!~~` and `!~~*`, which is how PostgreSQL shows `LIKE`.
    LikeMatch {
        negated: bool,
        ignores_case: bool,
    },
    Arrow,
    LongArrow,
    AtAt,
    /// One that we do not have, as it was written.
    Other(&'static str),
}

impl Binary {
    pub fn text(self) -> &'static str {
        match self {
            Binary::And => "AND",
            Binary::Or => "OR",
            Binary::Eq => "=",
            Binary::NotEq => "<>",
            Binary::Lt => "<",
            Binary::LtEq => "<=",
            Binary::Gt => ">",
            Binary::GtEq => ">=",
            Binary::Plus => "+",
            Binary::Minus => "-",
            Binary::Multiply => "*",
            Binary::Divide => "/",
            Binary::Modulo => "%",
            Binary::StringConcat => "||",
            Binary::BitwiseAnd => "&",
            Binary::BitwiseOr => "|",
            Binary::RegexMatch {
                negated,
                ignores_case,
            } => match (negated, ignores_case) {
                (false, false) => "~",
                (false, true) => "~*",
                (true, false) => "!~",
                (true, true) => "!~*",
            },
            Binary::LikeMatch {
                negated,
                ignores_case,
            } => match (negated, ignores_case) {
                (false, false) => "~~",
                (false, true) => "~~*",
                (true, false) => "!~~",
                (true, true) => "!~~*",
            },
            Binary::Arrow => "->",
            Binary::LongArrow => "->>",
            Binary::AtAt => "@@",
            Binary::Other(text) => text,
        }
    }
}

/// A call of a function, or a word that is one without parentheses, such as `CURRENT_DATE`.
#[derive(Clone, Debug, PartialEq)]
pub struct Function {
    pub name: Path,
    pub arguments: Arguments,
    /// `DISTINCT` before the arguments: `Some(true)`. `ALL`: `Some(false)`.
    pub distinct: Option<bool>,
    /// `ORDER BY` after the arguments.
    pub order: Vec<OrderBy>,
    pub over: Option<Window>,
    /// What we do not have of a call, if it has it: `FILTER`, `WITHIN GROUP`, a named
    /// argument and the like.
    pub other: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Arguments {
    /// No parentheses.
    None,
    List(Vec<Argument>),
    /// `ARRAY(SELECT ...)`.
    Query(Box<Query>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Argument {
    Value(Expr),
    /// `*`
    All,
    /// `t.*`
    AllOf,
}

/// `OVER (PARTITION BY ... ORDER BY ...)`.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub partition: Vec<Expr>,
    pub order: Vec<OrderBy>,
    /// A name or a frame, which we do not have.
    pub has_more: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OrderBy {
    pub value: Expr,
    /// `Some(true)` for DESC.
    pub descending: Option<bool>,
    pub nulls_first: Option<bool>,
    /// `USING operator`, which we do not have.
    pub has_using: bool,
}

/// The name of a type, as for a column or in a cast.
#[derive(Clone, Debug, PartialEq)]
pub struct DataType {
    /// In lower case, with one space between words: `double precision`, `int4`. Empty for an
    /// array.
    pub name: String,
    /// Whether the only word of the name was in quotes, such as `"char"`.
    pub quoted: bool,
    /// The schema before the name, such as `pg_catalog`.
    pub schema: Option<String>,
    /// What is in the parentheses after the name, each as it was written.
    pub modifiers: Vec<String>,
    /// `WITH TIME ZONE`: `Some(true)`. `WITHOUT TIME ZONE`: `Some(false)`.
    pub with_zone: Option<bool>,
    /// For `int[]` or `int ARRAY`, the type of an element.
    pub element: Option<Box<DataType>>,
    /// `int[3]`: an array with a size.
    pub has_size: bool,
    /// As it was written, for errors.
    pub text: String,
}

impl DataType {
    /// Whether it is the type with this name, in lower case, and nothing else: no array, and
    /// nothing in parentheses. It can be in the schema `pg_catalog`.
    pub fn is(&self, name: &str) -> bool {
        self.name == name
            && !self.quoted
            && self.modifiers.is_empty()
            && self.with_zone.is_none()
            && self
                .schema
                .as_ref()
                .is_none_or(|schema| schema == "pg_catalog")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub with: Option<With>,
    pub body: Body,
    pub order: Vec<OrderBy>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
    /// `OFFSET` was written before `LIMIT`.
    pub offset_first: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct With {
    pub recursive: bool,
    pub tables: Vec<Cte>,
}

/// One query of WITH.
#[derive(Clone, Debug, PartialEq)]
pub struct Cte {
    pub alias: Alias,
    pub query: Box<Query>,
    /// `MATERIALIZED` or `NOT MATERIALIZED`.
    pub has_materialized: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Select(Box<Select>),
    /// In parentheses.
    Query(Box<Query>),
    Combined {
        left: Box<Body>,
        operation: SetOperation,
        is_all: bool,
        right: Box<Body>,
    },
    Values(Vec<Vec<Expr>>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetOperation {
    Union,
    Except,
    Intersect,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Select {
    pub distinct: bool,
    /// `DISTINCT ON (...)`.
    pub distinct_on: Vec<Expr>,
    pub items: Vec<SelectItem>,
    pub from: Vec<TableWithJoins>,
    pub filter: Option<Expr>,
    pub group: Vec<Expr>,
    pub having: Option<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SelectItem {
    /// `*`
    All,
    /// `t.*`
    AllOf(Path),
    Value {
        value: Expr,
        alias: Option<Name>,
        /// The text of the item, which names its column if it has no alias. Empty in a
        /// query that `parse.rs` writes itself.
        text: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableWithJoins {
    pub table: TableFactor,
    pub joins: Vec<Join>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Join {
    pub table: TableFactor,
    pub kind: JoinKind,
    pub constraint: JoinConstraint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    /// `JOIN`, `INNER JOIN` and `CROSS JOIN`.
    Inner,
    Left,
    Right,
    Full,
}

#[derive(Clone, Debug, PartialEq)]
pub enum JoinConstraint {
    On(Expr),
    Using(Vec<Path>),
    /// `USING (...) AS name`.
    UsingAlias,
    Natural,
    None,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TableFactor {
    Table {
        name: Path,
        alias: Option<Alias>,
        /// For a function in FROM, such as `generate_series(1, 3)`.
        arguments: Option<Vec<Argument>>,
        with_ordinality: bool,
    },
    /// A query in parentheses.
    Derived {
        lateral: bool,
        query: Box<Query>,
        alias: Option<Alias>,
    },
    /// Tables in parentheses: `(a JOIN b ON ...)`.
    Nested(Box<TableWithJoins>, Option<Alias>),
}

/// `AS name (column, ...)`.
#[derive(Clone, Debug, PartialEq)]
pub struct Alias {
    pub name: Name,
    pub columns: Vec<Name>,
    /// A column has a type, as in `AS t(a int)`.
    pub has_types: bool,
}

/// A statement, as it was written.
#[derive(Debug)]
pub enum Statement {
    Query(Box<Query>),
    Insert(Box<Insert>),
    Update(Box<Update>),
    Delete(Box<Delete>),
    CreateTable(Box<CreateTable>),
    CreateIndex(Box<CreateIndex>),
    CreateView(CreateView),
    AlterTable(AlterTable),
    Drop {
        kind: DropKind,
        names: Vec<Path>,
        if_exists: bool,
        cascade: bool,
    },
    Copy(Copy),
    Take(Take),
    Explain(Box<Statement>),
    Begin,
    Commit,
    Rollback,
    RollbackTo(Name),
    Savepoint(Name),
    Release(Name),
}

/// `TAKE 10 FROM jobs FOR 5 MINUTES WAIT 20 SECONDS`.
#[derive(Debug)]
pub struct Take {
    pub table: Path,
    /// Without it, one.
    pub count: Option<u64>,
    /// In microseconds. Without it, as long as the queue says.
    pub lease: Option<i64>,
    /// For how long it waits for a message if there is none, in microseconds.
    pub wait: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropKind {
    Table,
    Index,
    View,
}

#[derive(Debug)]
pub struct Insert {
    pub table: Path,
    pub columns: Vec<Name>,
    pub source: Query,
    pub on_conflict: Option<OnConflict>,
    pub returning: Vec<SelectItem>,
}

#[derive(Debug)]
pub struct OnConflict {
    pub target: Option<ConflictTarget>,
    /// `None` for DO NOTHING.
    pub update: Option<ConflictUpdate>,
}

#[derive(Debug)]
pub enum ConflictTarget {
    Constraint(Name),
    Columns {
        parts: Vec<crate::relational::KeyPart>,
        condition: Option<Expr>,
    },
}

#[derive(Debug)]
pub struct ConflictUpdate {
    pub assignments: Vec<Assignment>,
    pub filter: Option<Expr>,
}

/// `column = value` after SET.
#[derive(Debug)]
pub struct Assignment {
    pub column: Path,
    pub value: Expr,
}

#[derive(Debug)]
pub struct Update {
    pub table: TableFactor,
    pub assignments: Vec<Assignment>,
    pub filter: Option<Expr>,
    pub returning: Vec<SelectItem>,
}

#[derive(Debug)]
pub struct Delete {
    pub table: TableFactor,
    pub filter: Option<Expr>,
    pub returning: Vec<SelectItem>,
}

#[derive(Debug)]
pub struct CreateTable {
    pub name: Path,
    pub if_not_exists: bool,
    pub columns: Vec<ColumnDef>,
    pub constraints: Vec<TableConstraint>,
    /// For CREATE TIMESERIES TABLE, what `SERIES (...)` and `KEEP` say.
    pub series: Option<crate::sql::syntax::SeriesDefinition>,
    /// For CREATE QUEUE TABLE, what `LEASE` and `RETRY` say.
    pub queue: Option<crate::sql::syntax::QueueDefinition>,
}

#[derive(Debug)]
pub struct ColumnDef {
    pub name: Name,
    pub data_type: DataType,
    pub options: Vec<ColumnOption>,
}

#[derive(Debug)]
pub enum ColumnOption {
    Null,
    NotNull,
    Default(Expr),
    /// `GENERATED ... AS IDENTITY`, with what is in the parentheses after it.
    Identity {
        always: bool,
        options: Option<crate::sql::sequence::Options>,
    },
    PrimaryKey,
    /// With the name after CONSTRAINT.
    Unique(Option<Name>),
    References(ForeignKey),
    Check(Check),
}

#[derive(Debug)]
pub enum TableConstraint {
    PrimaryKey(Vec<Name>),
    Unique {
        name: Option<Name>,
        columns: Vec<Name>,
    },
    ForeignKey(ForeignKey),
    Check(Check),
}

#[derive(Debug)]
pub struct ForeignKey {
    pub name: Option<Name>,
    /// Empty in the definition of a column.
    pub columns: Vec<Name>,
    pub parent: Path,
    pub parent_columns: Vec<Name>,
    pub on_delete: Option<Action>,
    pub on_update: Option<Action>,
}

/// What happens to the rows that refer to a row that is deleted or changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

#[derive(Debug)]
pub struct Check {
    pub name: Option<Name>,
    pub condition: Expr,
    /// The condition as it was written, which is what the table keeps.
    pub text: String,
}

#[derive(Debug)]
pub struct CreateIndex {
    pub name: Option<Path>,
    pub table: Path,
    pub unique: bool,
    pub if_not_exists: bool,
    /// After USING.
    pub method: Option<Name>,
    pub columns: Vec<IndexColumn>,
    /// After WHERE, with its text.
    pub condition: Option<(Expr, String)>,
}

#[derive(Debug)]
pub struct IndexColumn {
    pub value: Expr,
    /// As it was written, without parentheses around it.
    pub text: String,
    pub descending: bool,
    pub nulls_first: Option<bool>,
    /// The operator class, such as `text_pattern_ops`.
    pub class: Option<Path>,
}

#[derive(Debug)]
pub struct CreateView {
    pub name: Path,
    pub columns: Vec<Name>,
    /// The text of the query.
    pub query: String,
    pub if_not_exists: bool,
    pub or_replace: bool,
}

#[derive(Debug)]
pub struct AlterTable {
    pub name: Path,
    pub if_exists: bool,
    pub operations: Vec<AlterOperation>,
}

#[derive(Debug)]
pub enum AlterOperation {
    AddConstraint(TableConstraint),
    AddColumn {
        column: ColumnDef,
        if_not_exists: bool,
    },
    DropColumn {
        name: Name,
        if_exists: bool,
        cascade: bool,
    },
    RenameColumn {
        old: Name,
        new: Name,
    },
    RenameTable(Path),
    DropConstraint {
        name: Name,
        if_exists: bool,
    },
    RenameConstraint {
        old: Name,
        new: Name,
    },
    SetNotNull {
        column: Name,
        not_null: bool,
    },
    SetDefault {
        column: Name,
        default: Option<Expr>,
    },
    SetType {
        column: Name,
        data_type: DataType,
        using: Option<Expr>,
    },
    /// `KEEP 90 DAYS` of a time series. `None` for FOREVER.
    Keep(Option<crate::relational::series::Keep>),
    /// `LEASE 2 MINUTES` of a queue, in microseconds.
    Lease(i64),
    /// `RETRY 5` of a queue. `None` for FOREVER.
    Retry(Option<i64>),
    /// `OWNER TO`, which changes nothing, as tables have no owner.
    Nothing,
}

#[derive(Debug)]
pub struct Copy {
    pub table: Path,
    pub columns: Vec<Name>,
    pub options: Vec<CopyOption>,
}

#[derive(Debug)]
pub enum CopyOption {
    Format(String),
    Delimiter(char),
    Null(String),
    Header(bool),
    Quote(char),
    Escape(char),
    Encoding(String),
    /// One that we do not have, as it was written.
    Other(String),
}
