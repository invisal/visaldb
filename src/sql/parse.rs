//! Turns SQL text into our syntax tree.
//!
//! The grammar in [`parser`](super::parser) reads what was written, and this decides what it
//! means: what a name stands for, which functions there are, and what we do not have. Nothing
//! that is written is ignored: the grammar fails for what it does not know, and everything in
//! its tree is either used here or an error.

use super::branch;
use super::copy::{Copy, Format};
use super::like::Like;
use super::parser::{
    Parser,
    tree::{self as ast, Expr, Name},
};
use super::pg::{self, functions::PgFunction};
use super::scalar::{Part, ScalarFunction};
use super::search::SearchFunction;
use super::sequence;
use super::syntax::{
    AlterTable, Arithmetic, CheckDefinition, ColumnDefinition, Combined, Comparison,
    ConflictTarget, ConflictUpdate, Constraint, CreateIndex, CreateTable, CreateView, Delete,
    Direction, Drop, Expression, ForeignKeyDefinition, FromTable, Function, Insert, InsertSource,
    MAX_DEPTH, OnConflict, Operation, OrderTerm, Parsed, Select, SelectItem, SizeFunction,
    Statement, Subquery, TableChange, TableReference, Take, Unique, Update, Wanted,
};
use super::text::{Side, TextFunction};
use super::time::{self, TimeFunction};
use super::token::{Place, Symbol, Token, tokens};
use super::trigger;
use crate::{
    Error, Result,
    btree::Order,
    relational::{Decimal, KeyPart, MAX_DIGITS, Numbering, OnDelete, Size, Type, Value, series},
};

/// Most tokens in one part of a statement, where commas separate parts. Each could
/// make the tree one level deeper, and a very deep one would overflow the stack.
const MAX_TOKENS: usize = 4_000;

/// Parses one statement.
pub fn parse(sql: &str) -> Result<Parsed> {
    parse_tokens(sql, &read_tokens(sql)?)
}

/// Parses one statement, and returns it with its shape: see [`shape`](super::shape()). Both
/// are made from the same tokens, so the shape costs little more.
pub fn parse_with_shape(sql: &str) -> Result<(Parsed, String)> {
    let tokens = read_tokens(sql)?;
    let parsed = parse_tokens(sql, &tokens)?;
    Ok((parsed, super::shape::of(sql, &tokens)))
}

fn read_tokens(sql: &str) -> Result<Vec<Place<'_>>> {
    let tokens = tokens(sql)?;
    check_length(&tokens)?;
    Ok(tokens)
}

fn parse_tokens(sql: &str, tokens: &[Place<'_>]) -> Result<Parsed> {
    if let Some(statement) = other_statement(sql, tokens)? {
        return Ok(Parsed {
            statement,
            subqueries: Vec::new(),
            parameters: 0,
            uses_sizes: false,
            uses_catalog: false,
            arrays: Vec::new(),
        });
    }
    let mut parser = Parser::new(sql, tokens);
    let statement = parser.statement()?;
    parser.end()?;
    let mut converter = Converter {
        start: parser.start(),
        ..Converter::default()
    };
    let statement = converter.statement(statement)?;
    if let (Statement::CreateTable(_), [_, ..]) = (&statement, &converter.subqueries[..]) {
        return unsupported("a query inside CREATE TABLE");
    }
    let mut parsed = Parsed {
        statement,
        subqueries: converter.subqueries,
        parameters: converter.parameters,
        uses_sizes: converter.uses_sizes,
        uses_catalog: converter.uses_catalog,
        arrays: converter.arrays,
    };
    if parsed
        .subqueries
        .iter()
        .any(|each| each.wanted == Wanted::Rows)
    {
        parsed.arrange();
    }
    Ok(parsed)
}

/// Reads the condition of a CHECK or of a partial index.
pub fn parse_condition(text: &str) -> Result<Expression> {
    let tokens = read_tokens(text)?;
    let mut parser = Parser::new(text, &tokens);
    let condition = parser.expression()?;
    parser.end()?;
    Converter::default().condition(condition)
}

/// Reads the name of a type, as for a column.
pub fn parse_type(text: &str) -> Result<(Type, Size)> {
    let tokens = read_tokens(text)?;
    let mut parser = Parser::new(text, &tokens);
    let data_type = parser.data_type()?;
    match parser.is_at_end() {
        true => column_type(&data_type),
        false => Err(Error::Syntax(format!("{text} is not a type"))),
    }
}

/// Returns whether an argument of `unnest` is a column of the catalog with an array of
/// numbers, such as `conkey`, whose elements are numbers then.
fn is_number_array(argument: &Expr) -> bool {
    const NUMBERS: [&str; 8] = [
        "conkey",
        "confkey",
        "conpfeqop",
        "indkey",
        "indoption",
        "indclass",
        "indcollation",
        "partattrs",
    ];
    let name = match argument {
        Expr::Name(name) => name,
        Expr::Path(names) => match names.last() {
            Some(name) => name,
            None => return false,
        },
        _ => return false,
    };
    NUMBERS.contains(&name.value.to_ascii_lowercase().as_str())
}

/// Fails for options of an identity column of CREATE TABLE that it cannot have: only those
/// that PostgreSQL would choose anyway are possible.
fn identity(table: &str, column: &ColumnDefinition, options: &sequence::Options) -> Result<()> {
    let default_name = format!("{table}_{}_seq", column.name);
    if options
        .name
        .as_ref()
        .is_some_and(|name| *name != default_name)
    {
        return unsupported(format!(
            "another name for the sequence than {default_name:?}"
        ));
    }
    if options.start != 1 {
        return unsupported("START WITH in CREATE TABLE");
    }
    options.check_max(column.column_type)
}

/// Reads the statements that have no expressions, which have parsers of their own.
fn other_statement(sql: &str, tokens: &[Place<'_>]) -> Result<Option<Statement>> {
    // All of them start with a word, and most statements are none of them.
    const STARTS: [&str; 9] = [
        "CREATE", "ALTER", "DROP", "SELECT", "SHOW", "USE", "RESTORE", "COMMENT", "CALL",
    ];
    let is_possible = tokens
        .first()
        .is_some_and(|first| STARTS.iter().any(|start| first.token.is(start)));
    if !is_possible {
        return Ok(None);
    }
    if let Some(statement) = branch::parse(sql, tokens)? {
        return Ok(Some(Statement::Branch(statement)));
    }
    if let Some(statement) = sequence::parse(sql, tokens)? {
        return Ok(Some(Statement::Sequence(statement)));
    }
    if let Some(statement) = trigger::parse(sql, tokens)? {
        return Ok(Some(Statement::Trigger(statement)));
    }
    if sequence::is_comment(sql, tokens)? || sequence::is_public_schema(sql, tokens)? {
        return Ok(Some(Statement::Comment));
    }
    Ok(None)
}

fn check_length(tokens: &[Place<'_>]) -> Result<()> {
    // The number of tokens since the last comma, for each open parenthesis.
    let mut counts = vec![0];
    let mut total = 0;
    for place in tokens {
        match place.token {
            Token::Symbol(Symbol::LParen) => counts.push(0),
            Token::Symbol(Symbol::RParen) if counts.len() > 1 => {
                total -= counts.pop().unwrap_or(0);
            }
            Token::Symbol(Symbol::Comma) => total -= counts.last_mut().map_or(0, std::mem::take),
            _ => {}
        }
        if let Some(count) = counts.last_mut() {
            *count += 1;
            total += 1;
        }
        if total > MAX_TOKENS {
            let reason = "a part of the statement is too long: it has more than 4000 words \
                          and signs without a comma between them";
            return Err(Error::Syntax(reason.into()));
        }
    }
    Ok(())
}

/// There is no type for it, so it cannot be a value.
const INTERVAL_ALONE: &str =
    "an interval that is not added to a time, taken from one, or the width of time_bucket";

fn unsupported<T>(what: impl ToString) -> Result<T> {
    Err(Error::Unsupported(what.to_string()))
}

/// What the definition of a column says about its table.
#[derive(Debug, Default, PartialEq)]
struct ColumnConstraints {
    is_primary_key: bool,
    /// What `AS IDENTITY (...)` says, which is checked once the name of the table is known.
    identity: Option<sequence::Options>,
    unique: Vec<Unique>,
    foreign_keys: Vec<ForeignKeyDefinition>,
    checks: Vec<CheckDefinition>,
}

#[derive(Default)]
struct Converter {
    /// The first words of the statement.
    start: String,
    subqueries: Vec<Subquery>,
    /// Number of parameters found so far.
    parameters: usize,
    /// How often the current time was used so far.
    times: usize,
    /// How often there was a random value so far.
    randoms: usize,
    /// Whether there was a function for sizes.
    uses_sizes: bool,
    /// Whether the statement reads the catalog.
    uses_catalog: bool,
    /// The parameters that are arrays, with the type of their elements if it is known.
    arrays: Vec<(usize, Option<Type>)>,
    /// Set by the first parameter: whether they have numbers.
    numbered: Option<bool>,
    /// Number of expressions around the current one.
    depth: usize,
}

fn names(names: Vec<Name>) -> Vec<String> {
    names.into_iter().map(|name| name.value).collect()
}

impl Converter {
    fn statement(&mut self, statement: ast::Statement) -> Result<Statement> {
        Ok(match statement {
            ast::Statement::CreateTable(create) => {
                Statement::CreateTable(self.create_table(*create)?)
            }
            ast::Statement::CreateIndex(create) => {
                Statement::CreateIndex(self.create_index(*create)?)
            }
            ast::Statement::AlterTable(alter) => Statement::AlterTable(self.alter_table(alter)?),
            ast::Statement::CreateView(create) => Statement::CreateView(create_view(create)?),
            ast::Statement::Drop {
                kind,
                names,
                if_exists,
                cascade,
            } => {
                let names = names.into_iter().map(table_name);
                let drop = Drop {
                    names: names.collect::<Result<_>>()?,
                    if_exists,
                    cascade,
                };
                match kind {
                    ast::DropKind::Table => Statement::DropTable(drop),
                    ast::DropKind::Index if !cascade => Statement::DropIndex(drop),
                    ast::DropKind::View if !cascade => Statement::DropView(drop),
                    _ => return unsupported(format!("{} with CASCADE", self.start)),
                }
            }
            ast::Statement::Insert(insert) => Statement::Insert(self.insert(*insert)?),
            ast::Statement::Copy(copy) => Statement::Copy(Copy {
                table: table_name(copy.table)?,
                columns: names(copy.columns),
                format: copy_format(copy.options)?,
            }),
            ast::Statement::Take(take) => Statement::Take(Take {
                table: table_name(take.table)?,
                count: take.count.unwrap_or(1),
                lease: take.lease,
                wait: take.wait,
            }),
            ast::Statement::Update(update) => Statement::Update(self.update(*update)?),
            ast::Statement::Delete(delete) => Statement::Delete(self.delete(*delete)?),
            ast::Statement::Query(query) => Statement::Select(self.query(*query)?),
            ast::Statement::Explain(statement) => match self.statement(*statement)? {
                statement
                @ (Statement::Select(_) | Statement::Update(_) | Statement::Delete(_)) => {
                    Statement::Explain(Box::new(statement))
                }
                _ => return unsupported("EXPLAIN for this statement"),
            },
            ast::Statement::Begin => Statement::Begin,
            ast::Statement::Commit => Statement::Commit,
            ast::Statement::Rollback => Statement::Rollback,
            ast::Statement::RollbackTo(name) => Statement::RollbackTo(name.value),
            ast::Statement::Savepoint(name) => Statement::Savepoint(name.value),
            ast::Statement::Release(name) => Statement::Release(name.value),
        })
    }

    fn create_table(&mut self, create: ast::CreateTable) -> Result<CreateTable> {
        let mut table = CreateTable {
            name: table_name(create.name)?,
            if_not_exists: create.if_not_exists,
            columns: Vec::new(),
            primary_key: Vec::new(),
            unique: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            series: create.series,
            queue: create.queue,
        };
        let mut has_primary_key = false;
        let mut set_primary_key = |table: &mut CreateTable, columns| {
            if std::mem::replace(&mut has_primary_key, true) {
                let reason = "there is more than one primary key";
                return Err(Error::InvalidTable(reason.into()));
            }
            table.primary_key = columns;
            Ok(())
        };
        for column in create.columns {
            let (definition, constraints) = self.column(column)?;
            if let Some(options) = &constraints.identity {
                identity(&table.name, &definition, options)?;
            }
            if constraints.is_primary_key {
                set_primary_key(&mut table, vec![definition.name.clone()])?;
            }
            table.unique.extend(constraints.unique);
            table.foreign_keys.extend(constraints.foreign_keys);
            table.checks.extend(constraints.checks);
            table.columns.push(definition);
        }
        for each in create.constraints {
            match self.constraint(each)? {
                Constraint::PrimaryKey(columns) => set_primary_key(&mut table, columns)?,
                Constraint::Unique(unique) => table.unique.push(unique),
                Constraint::ForeignKey(key) => table.foreign_keys.push(key),
                Constraint::Check(check) => table.checks.push(check),
            }
        }
        if table.queue.is_some() {
            let reason = match () {
                () if has_primary_key => "a primary key: its key is its own",
                () if !table.unique.is_empty() => "anything unique",
                () if !table.foreign_keys.is_empty() => "a foreign key",
                () => "",
            };
            if !reason.is_empty() {
                return Err(Error::InvalidTable(format!("a queue cannot have {reason}")));
            }
        }
        if table.series.is_some() {
            if has_primary_key || !table.unique.is_empty() {
                return Err(Error::InvalidTable(series::NO_DUPLICATES.into()));
            }
            if !table.foreign_keys.is_empty() {
                let reason = "a time series cannot have a foreign key. A JOIN works without one";
                return Err(Error::InvalidTable(reason.into()));
            }
        }
        Ok(table)
    }

    /// Returns a column, and what it says about the table.
    fn column(&mut self, column: ast::ColumnDef) -> Result<(ColumnDefinition, ColumnConstraints)> {
        let mut constraints = ColumnConstraints::default();
        let name = column.name.value;
        let serial = serial_type(&column.data_type);
        let is_serial = serial.is_some();
        let (column_type, size) = match serial {
            Some(serial) => (serial, Size::Any),
            None => column_type(&column.data_type)?,
        };
        let mut definition = ColumnDefinition {
            name: name.clone(),
            column_type,
            size,
            not_null: is_serial,
            default: None,
            numbering: match is_serial {
                true => Numbering::Serial,
                false => Numbering::None,
            },
        };
        for option in column.options {
            match option {
                ast::ColumnOption::Null => definition.not_null = false,
                ast::ColumnOption::NotNull => definition.not_null = true,
                ast::ColumnOption::Default(value) => {
                    let times = self.times;
                    let default = self.expression(value)?;
                    // A column with dates only takes the day of the time.
                    let default = match column_type {
                        Type::Date if default == today() => Expression::Now,
                        _ if default == local_now() => Expression::Now,
                        _ => default,
                    };
                    if self.times > times && default != Expression::Now {
                        return unsupported("a calculation with the time in DEFAULT");
                    }
                    definition.default = Some(default);
                }
                ast::ColumnOption::Identity { always, options } => {
                    definition.numbering = match always {
                        true => Numbering::Always,
                        false => Numbering::IfMissing,
                    };
                    constraints.identity = options;
                }
                ast::ColumnOption::PrimaryKey => {
                    if std::mem::replace(&mut constraints.is_primary_key, true) {
                        let reason = "there is more than one primary key";
                        return Err(Error::InvalidTable(reason.into()));
                    }
                }
                ast::ColumnOption::Unique(constraint) => constraints.unique.push(Unique {
                    name: constraint.map(|name| name.value),
                    columns: vec![name.clone()],
                }),
                ast::ColumnOption::References(key) => {
                    let mut key = foreign_key(key)?;
                    key.columns = vec![name.clone()];
                    constraints.foreign_keys.push(key);
                }
                ast::ColumnOption::Check(check) => constraints.checks.push(self.check(check)?),
            }
        }
        Ok((definition, constraints))
    }

    fn constraint(&mut self, added: ast::TableConstraint) -> Result<Constraint> {
        Ok(match added {
            ast::TableConstraint::Check(check) => Constraint::Check(self.check(check)?),
            // We have no use for its name, and nothing can refer to it.
            ast::TableConstraint::PrimaryKey(columns) => Constraint::PrimaryKey(names(columns)),
            ast::TableConstraint::Unique { name, columns } => Constraint::Unique(Unique {
                name: name.map(|name| name.value),
                columns: names(columns),
            }),
            ast::TableConstraint::ForeignKey(key) => Constraint::ForeignKey(foreign_key(key)?),
        })
    }

    fn check(&mut self, check: ast::Check) -> Result<CheckDefinition> {
        Ok(CheckDefinition {
            name: check.name.map(|name| name.value),
            condition: self.condition(check.condition)?,
            text: check.text,
        })
    }

    /// Converts a condition or an expression that a table keeps. Nothing would run a query
    /// in it, or have a value for a parameter.
    fn condition(&mut self, condition: Expr) -> Result<Expression> {
        let before = (self.subqueries.len(), self.parameters);
        let condition = self.expression(condition)?;
        if before != (self.subqueries.len(), self.parameters) {
            return unsupported("a query or a parameter in a condition of a table");
        }
        Ok(condition)
    }

    fn create_index(&mut self, create: ast::CreateIndex) -> Result<CreateIndex> {
        let mut index = CreateIndex {
            name: create.name.map(single_name).transpose()?,
            table: table_name(create.table)?,
            columns: Vec::new(),
            condition: None,
            unique: create.unique,
            if_not_exists: create.if_not_exists,
            is_full_text: false,
        };
        match create.method.as_ref().map(|method| method.value.as_str()) {
            // This is how all our indexes work, and `pg_dump` always writes it.
            None | Some("btree") => {}
            // A full-text index.
            Some("gin") => index.is_full_text = true,
            Some(other) => return unsupported(format!("an index USING {other}")),
        }
        let before = (self.times, self.randoms);
        for column in create.columns {
            let order = column_order(&column)?;
            let mut value = column.value;
            // As in PostgreSQL, so that what comes after it cannot be a part of it.
            let is_whole = matches!(
                value,
                Expr::Nested(_) | Expr::Subquery(_) | Expr::Function(_) | Expr::Name(_)
            );
            if !is_whole {
                let reason = "an expression in an index without parentheses around it";
                return unsupported(reason);
            }
            while let Expr::Nested(inner) = value {
                value = *inner;
            }
            let part = match value {
                Expr::Name(name) => KeyPart::Column(name.value),
                value => {
                    self.condition(value)?;
                    KeyPart::Expression(column.text)
                }
            };
            index.columns.push((part, order));
        }
        if let Some((condition, text)) = create.condition {
            self.condition(condition)?;
            index.condition = Some(text);
        }
        if before != (self.times, self.randoms) {
            let reason = "an index cannot depend on the time or a random value";
            return Err(Error::InvalidTable(reason.into()));
        }
        let is_plain = index.columns.len() == 1 && !index.unique && index.condition.is_none();
        if index.is_full_text && !is_plain {
            return unsupported(
                "a full-text index that is unique, has a condition or has several columns",
            );
        }
        Ok(index)
    }

    fn alter_table(&mut self, alter: ast::AlterTable) -> Result<AlterTable> {
        use ast::AlterOperation as Operation;

        let mut changes = Vec::new();
        for operation in alter.operations {
            changes.push(match operation {
                Operation::AddConstraint(added) => {
                    TableChange::AddConstraint(self.constraint(added)?)
                }
                Operation::AddColumn {
                    column,
                    if_not_exists,
                } => {
                    let (column, mut constraints) = self.column(column)?;
                    let checks = std::mem::take(&mut constraints.checks);
                    if constraints != ColumnConstraints::default() {
                        return unsupported("PRIMARY KEY, UNIQUE or REFERENCES in ADD COLUMN");
                    }
                    if column.numbering != Numbering::None {
                        return unsupported("numbers in ADD COLUMN");
                    }
                    TableChange::AddColumn {
                        column,
                        if_not_exists,
                        checks,
                    }
                }
                Operation::DropColumn {
                    name,
                    if_exists,
                    cascade,
                } => TableChange::DropColumn {
                    name: name.value,
                    if_exists,
                    cascade,
                },
                Operation::RenameColumn { old, new } => TableChange::RenameColumn {
                    old: old.value,
                    new: new.value,
                },
                Operation::RenameTable(name) => TableChange::RenameTable(table_name(name)?),
                Operation::DropConstraint { name, if_exists } => TableChange::DropConstraint {
                    name: name.value,
                    if_exists,
                },
                Operation::RenameConstraint { old, new } => TableChange::RenameConstraint {
                    old: old.value,
                    new: new.value,
                },
                Operation::SetNotNull { column, not_null } => TableChange::SetNotNull {
                    column: column.value,
                    not_null,
                },
                Operation::SetDefault { column, default } => {
                    let times = self.times;
                    let default = default.map(|value| self.expression(value)).transpose()?;
                    let default =
                        default.map(
                            |default| match default == today() || default == local_now() {
                                true => Expression::Now,
                                false => default,
                            },
                        );
                    if self.times > times && default != Some(Expression::Now) {
                        return unsupported("a calculation with the time in DEFAULT");
                    }
                    TableChange::SetDefault {
                        column: column.value,
                        default,
                    }
                }
                Operation::SetType {
                    column,
                    data_type,
                    using,
                } => {
                    let (column_type, size) = column_type(&data_type)?;
                    let using = using.map(|using| self.using(using)).transpose()?;
                    TableChange::SetType {
                        column: column.value,
                        column_type,
                        size,
                        using,
                    }
                }
                Operation::Keep(keep) => TableChange::Keep(keep),
                Operation::Lease(lease) => TableChange::Lease(lease),
                Operation::Retry(retry) => TableChange::Retry(retry),
                Operation::Nothing => continue,
            });
        }
        Ok(AlterTable {
            name: table_name(alter.name)?,
            if_exists: alter.if_exists,
            changes,
        })
    }

    /// Reads the USING of ALTER COLUMN ... TYPE, which can only use the row.
    fn using(&mut self, using: Expr) -> Result<Expression> {
        let (subqueries, parameters) = (self.subqueries.len(), self.parameters);
        let using = self.expression(using)?;
        if self.subqueries.len() != subqueries || self.parameters != parameters {
            return unsupported("a query or a parameter in USING");
        }
        Ok(using)
    }

    fn insert(&mut self, insert: ast::Insert) -> Result<Insert> {
        let source = match &insert.source.body {
            ast::Body::Values(_) => {
                let ast::Body::Values(rows) = query_body(insert.source)? else {
                    unreachable!("was checked above");
                };
                let rows = rows.into_iter().map(|row| {
                    let value = |value| match value {
                        Expr::Name(name) if name.is("default") => Ok(None),
                        value => self.expression(value).map(Some),
                    };
                    row.into_iter().map(value).collect()
                });
                InsertSource::Values(rows.collect::<Result<_>>()?)
            }
            _ => InsertSource::Query(Box::new(self.query(insert.source)?)),
        };
        let columns = names(insert.columns);
        let on_conflict = insert.on_conflict;
        Ok(Insert {
            table: table_name(insert.table)?,
            columns: (!columns.is_empty()).then_some(columns),
            source,
            // After the source, as these also number the parameters.
            on_conflict: (on_conflict.map(|conflict| self.on_conflict(conflict))).transpose()?,
            returning: (insert.returning.into_iter())
                .map(|item| self.select_item(item))
                .collect::<Result<_>>()?,
        })
    }

    fn on_conflict(&mut self, conflict: ast::OnConflict) -> Result<OnConflict> {
        let target = match conflict.target {
            None => None,
            Some(ast::ConflictTarget::Constraint(name)) => {
                Some(ConflictTarget::Constraint(name.value))
            }
            Some(ast::ConflictTarget::Columns { parts, condition }) => {
                let condition = condition.map(|condition| self.expression(condition));
                Some(ConflictTarget::Columns {
                    parts,
                    condition: condition.transpose()?,
                })
            }
        };
        let update = match conflict.update {
            None => None,
            Some(_) if target.is_none() => {
                let reason = "ON CONFLICT DO UPDATE needs the columns of a unique index";
                return Err(Error::Syntax(reason.into()));
            }
            Some(update) => Some(ConflictUpdate {
                assignments: self.assignments(update.assignments)?,
                filter: (update.filter)
                    .map(|filter| self.expression(filter))
                    .transpose()?,
            }),
        };
        Ok(OnConflict { target, update })
    }

    fn assignments(
        &mut self,
        assignments: Vec<ast::Assignment>,
    ) -> Result<Vec<(String, Expression)>> {
        let assignments = assignments.into_iter().map(|assignment| {
            Ok((
                single_name(assignment.column)?,
                self.expression(assignment.value)?,
            ))
        });
        assignments.collect()
    }

    fn update(&mut self, update: ast::Update) -> Result<Update> {
        Ok(Update {
            assignments: self.assignments(update.assignments)?,
            table: table_reference(update.table)?,
            filter: (update.filter)
                .map(|filter| self.expression(filter))
                .transpose()?,
            returning: (update.returning.into_iter())
                .map(|item| self.select_item(item))
                .collect::<Result<_>>()?,
        })
    }

    fn delete(&mut self, delete: ast::Delete) -> Result<Delete> {
        Ok(Delete {
            table: table_reference(delete.table)?,
            filter: (delete.filter)
                .map(|filter| self.expression(filter))
                .transpose()?,
            returning: (delete.returning.into_iter())
                .map(|item| self.select_item(item))
                .collect::<Result<_>>()?,
        })
    }

    fn query(&mut self, mut query: ast::Query) -> Result<Select> {
        let order = std::mem::take(&mut query.order);
        let (limit, offset) = (query.limit.take(), query.offset.take());
        let has_more = !order.is_empty() || limit.is_some() || offset.is_some();
        let offset_first = query.offset_first;
        let mut select = match query_body(query)? {
            // These also have an order and a limit of their own.
            ast::Body::Query(query) if !has_more => {
                return self.nested_query(*query);
            }
            ast::Body::Query(query) => {
                let inner = self.add_query(|this| this.nested_query(*query), Wanted::Rows)?;
                all_of_query(inner)
            }
            body => self.body(body)?,
        };
        if !order.is_empty() {
            select.order = self.order(order)?;
        }
        // In the order of the text, as this also numbers the parameters.
        let mut convert = |part: Option<Expr>| part.map(|e| self.expression(e)).transpose();
        if has_more && offset_first {
            select.offset = convert(offset)?;
            select.limit = convert(limit)?;
        } else if has_more {
            select.limit = convert(limit)?;
            select.offset = convert(offset)?;
        }
        Ok(select)
    }

    fn nested_query(&mut self, query: ast::Query) -> Result<Select> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(Error::InvalidQuery("queries are nested too deeply".into()));
        }
        let select = self.query(query);
        self.depth -= 1;
        select
    }

    /// Converts the part of a query before ORDER BY.
    fn body(&mut self, body: ast::Body) -> Result<Select> {
        match body {
            ast::Body::Select(select) => self.select(*select),
            ast::Body::Query(query) => self.nested_query(*query),
            ast::Body::Combined { .. } => self.combined(body),
            ast::Body::Values(_) => unsupported("VALUES as a query of its own"),
        }
    }

    /// Like `body`, for a part of UNION and the others. That can also be one row of VALUES,
    /// such as in `... UNION ALL VALUES (1, 2)`, which psql writes.
    fn combined_part(&mut self, body: ast::Body) -> Result<Select> {
        let ast::Body::Values(mut rows) = body else {
            return self.body(body);
        };
        let (Some(row), true) = (rows.pop(), rows.is_empty()) else {
            return unsupported("VALUES with more than one row here");
        };
        let items = row
            .into_iter()
            .enumerate()
            .map(|(position, value)| ast::SelectItem::Value {
                value: Expr::Nested(Box::new(value)),
                alias: Some(Name::new(&format!("column{}", position + 1))),
                text: String::new(),
            });
        self.select(ast::Select {
            items: items.collect(),
            ..ast::Select::default()
        })
    }

    /// Converts UNION, EXCEPT and INTERSECT to a query of all rows that they return.
    fn combined(&mut self, mut body: ast::Body) -> Result<Select> {
        // `a UNION b UNION c` is `(a UNION b) UNION c`. This is one list, as there can be
        // hundreds, which would be a very deep tree.
        let mut parts = Vec::new();
        while let ast::Body::Combined {
            left,
            operation,
            is_all,
            right,
        } = body
        {
            let operation = match operation {
                ast::SetOperation::Union => Operation::Union,
                ast::SetOperation::Except => Operation::Except,
                ast::SetOperation::Intersect => Operation::Intersect,
            };
            parts.push((operation, is_all, *right));
            body = *left;
        }
        parts.push((Operation::Union, true, body));

        let first = self.subqueries.len();
        let mut combined = Vec::new();
        for (operation, is_all, body) in parts.into_iter().rev() {
            combined.push(Combined {
                query: self.add_query(|this| this.combined_part(body), Wanted::Rows)?,
                operation,
                is_all,
            });
        }
        let position = self.subqueries.len();
        for part in &combined {
            self.subqueries[part.query].parent = Some(position);
        }
        debug_assert!(
            self.subqueries[first..]
                .iter()
                .all(|each| each.parent.is_some())
        );
        self.subqueries.push(Subquery {
            combined,
            name: "the combined rows".to_owned(),
            ..Subquery::new(Select::default(), Wanted::Rows)
        });
        Ok(all_of_query(position))
    }

    /// Converts a query inside an expression, and returns its position in the list.
    fn subquery(&mut self, query: ast::Query, wanted: Wanted) -> Result<usize> {
        self.add_query(|this| this.query(query), wanted)
    }

    /// Adds a query to the list, after those inside of it.
    fn add_query(
        &mut self,
        convert: impl FnOnce(&mut Self) -> Result<Select>,
        wanted: Wanted,
    ) -> Result<usize> {
        let first = self.subqueries.len();
        let select = convert(self)?;
        let position = self.subqueries.len();
        for inner in &mut self.subqueries[first..] {
            inner.parent.get_or_insert(position);
        }
        self.subqueries.push(Subquery::new(select, wanted));
        Ok(position)
    }

    fn order(&mut self, order: Vec<ast::OrderBy>) -> Result<Vec<OrderTerm>> {
        let terms = order.into_iter().map(|term| {
            if term.has_using {
                return unsupported("ORDER BY USING");
            }
            let descending = term.descending.unwrap_or(false);
            let direction = Direction {
                descending,
                // NULL is the smallest value, unless the query says otherwise.
                nulls_first: term.nulls_first.unwrap_or(!descending),
            };
            Ok(OrderTerm {
                expression: self.expression(term.value)?,
                direction,
            })
        });
        terms.collect()
    }

    fn select(&mut self, select: ast::Select) -> Result<Select> {
        let ast::Select {
            distinct,
            distinct_on,
            mut items,
            mut from,
            filter,
            group,
            having,
        } = select;
        if let Some(functions) = set_functions_in_items(&mut items)? {
            from.push(functions);
        }
        // Before the items, as it comes before them, for the numbers of parameters.
        let distinct_on = distinct_on.into_iter().map(|key| self.expression(key));
        let distinct_on = distinct_on.collect::<Result<Vec<_>>>()?;
        let items = items.into_iter().map(|item| self.select_item(item));
        let items = items.collect::<Result<_>>()?;
        Ok(Select {
            distinct,
            distinct_on,
            items,
            from: self.from(from)?,
            filter: filter.map(|filter| self.expression(filter)).transpose()?,
            group: (group.into_iter())
                .map(|key| self.expression(key))
                .collect::<Result<_>>()?,
            having: having.map(|having| self.expression(having)).transpose()?,
            order: Vec::new(),
            limit: None,
            offset: None,
        })
    }

    fn from(&mut self, from: Vec<ast::TableWithJoins>) -> Result<Vec<FromTable>> {
        let mut tables = Vec::new();
        for first in from {
            self.joined_tables(first, &mut tables)?;
        }
        Ok(tables)
    }

    fn joined_tables(
        &mut self,
        first: ast::TableWithJoins,
        tables: &mut Vec<FromTable>,
    ) -> Result<()> {
        self.table_or_query(first.table, tables)?;
        for join in first.joins {
            self.join(join, tables)?;
        }
        Ok(())
    }

    /// Adds one table, or all that are in parentheses.
    fn table_or_query(
        &mut self,
        relation: ast::TableFactor,
        tables: &mut Vec<FromTable>,
    ) -> Result<()> {
        let is_function = matches!(
            &relation,
            ast::TableFactor::Table {
                arguments: Some(_),
                ..
            }
        );
        let relation = set_function(relation)?;
        let (table, query) = match relation {
            ast::TableFactor::Nested(table_with_joins, None) => {
                self.depth += 1;
                if self.depth > MAX_DEPTH {
                    return Err(Error::InvalidQuery("FROM is nested too deeply".into()));
                }
                self.joined_tables(*table_with_joins, tables)?;
                self.depth -= 1;
                return Ok(());
            }
            ast::TableFactor::Derived {
                lateral,
                query,
                alias,
            } => {
                let query = self.subquery(*query, Wanted::Rows)?;
                self.subqueries[query].is_lateral = is_function || lateral;
                let mut name = None;
                if let Some(alias) = alias {
                    if alias.has_types {
                        return unsupported("types for the columns of a query in FROM");
                    }
                    let subquery = &mut self.subqueries[query];
                    subquery.columns = names(alias.columns);
                    subquery.name.clone_from(&alias.name.value);
                    name = Some(alias.name.value);
                }
                let table = TableReference {
                    name: String::new(),
                    alias: name,
                };
                (table, Some(query))
            }
            relation => {
                let table = table_reference(relation)?;
                if pg::catalog::table_name(&table.name).is_some() {
                    self.uses_catalog = true;
                }
                (table, None)
            }
        };
        tables.push(FromTable {
            table,
            query,
            is_left: false,
            on: None,
            using: Vec::new(),
        });
        Ok(())
    }

    fn join(&mut self, join: ast::Join, tables: &mut Vec<FromTable>) -> Result<()> {
        use ast::JoinConstraint;

        let is_left = match join.kind {
            ast::JoinKind::Inner => false,
            ast::JoinKind::Left => true,
            ast::JoinKind::Right => return unsupported("RIGHT JOIN"),
            ast::JoinKind::Full => return unsupported("FULL JOIN"),
        };
        let first = tables.len();
        self.table_or_query(join.table, tables)?;
        let mut using = Vec::new();
        let on = match join.constraint {
            JoinConstraint::On(on) => Some(self.expression(on)?),
            JoinConstraint::Using(names) => {
                for name in names {
                    match &name[..] {
                        [only] => using.push(only.value.clone()),
                        _ => return Err(Error::Syntax(format!("{} in USING", ast::shown(&name)))),
                    }
                }
                None
            }
            JoinConstraint::None if is_left => {
                return Err(Error::Syntax("LEFT JOIN needs ON".into()));
            }
            JoinConstraint::None => None,
            JoinConstraint::Natural => return unsupported("NATURAL JOIN"),
            JoinConstraint::UsingAlias => return unsupported("USING (...) AS"),
        };
        if !using.is_empty() && tables.len() - first != 1 {
            return unsupported("USING with several tables in parentheses");
        }
        match &mut tables[first..] {
            [table] => {
                table.is_left = is_left;
                table.on = on;
                table.using = using;
            }
            _ if is_left => return unsupported("LEFT JOIN with several tables in parentheses"),
            [.., last] => match (last.on.take(), on) {
                (inner, None) => last.on = inner,
                // That ON only decides which rows match.
                (Some(_), Some(_)) if last.is_left => {
                    return unsupported("ON after a LEFT JOIN in parentheses");
                }
                (None, on) => last.on = on,
                (Some(inner), Some(on)) => last.on = Some(Expression::And(vec![inner, on])),
            },
            [] => {}
        }
        Ok(())
    }

    fn select_item(&mut self, item: ast::SelectItem) -> Result<SelectItem> {
        Ok(match item {
            ast::SelectItem::Value {
                value,
                alias: None,
                text,
            } => SelectItem::Expression {
                name: text,
                expression: self.expression(value)?,
                has_alias: false,
            },
            ast::SelectItem::Value {
                value,
                alias: Some(alias),
                ..
            } => SelectItem::Expression {
                expression: self.expression(value)?,
                name: alias.value,
                has_alias: true,
            },
            ast::SelectItem::All => SelectItem::All,
            ast::SelectItem::AllOf(name) => SelectItem::AllOf(table_name(name)?),
        })
    }

    fn expression(&mut self, expression: Expr) -> Result<Expression> {
        if self.depth == MAX_DEPTH {
            return Err(Error::Syntax("an expression is nested too deeply".into()));
        }
        self.depth += 1;
        let result = self.nested_expression(expression);
        self.depth -= 1;
        result
    }

    fn nested_expression(&mut self, expression: Expr) -> Result<Expression> {
        let boxed = |converter: &mut Self, expression: Box<Expr>| {
            converter.expression(*expression).map(Box::new)
        };
        let not = |expression, negated| match negated {
            true => Expression::Not(Box::new(expression)),
            false => expression,
        };
        Ok(match expression {
            // Functions without parentheses, as in standard SQL.
            Expr::Name(name)
                if !name.quoted
                    && ["session_user", "current_user", "current_role"]
                        .contains(&name.value.as_str()) =>
            {
                Expression::Pg(PgFunction::User, Vec::new())
            }
            Expr::Name(name) => Expression::Column {
                table: None,
                name: name.value,
            },
            Expr::Path(mut parts)
                if parts.len() == 2 || parts.len() == 3 && is_public(&parts[0]) =>
            {
                let name = parts.pop().map(|part| part.value).unwrap_or_default();
                let table = parts.pop().map(|part| part.value);
                Expression::Column { table, name }
            }
            Expr::Path(parts) => return unsupported(format!("name {}", ast::shown(&parts))),
            Expr::Null => Expression::Constant(Value::Null),
            Expr::Boolean(value) => Expression::Constant(Value::Boolean(value)),
            Expr::Text(text) => Expression::Constant(Value::Text(text)),
            Expr::Hex(digits) => Expression::Constant(Value::Blob(decode_hex(&digits)?)),
            Expr::Number(digits) => Expression::Constant(number(&digits)?),
            Expr::Parameter(name) => self.parameter(&name)?,
            Expr::Nested(inner) => self.expression(*inner)?,
            Expr::IsNull(value) => Expression::IsNull(boxed(self, value)?),
            Expr::IsDistinct {
                left,
                right,
                negated,
            } => {
                let (left, right) = (boxed(self, left)?, boxed(self, right)?);
                let comparison = match negated {
                    true => Comparison::NotDistinct,
                    false => Comparison::Distinct,
                };
                Expression::Compare(comparison, left, right)
            }
            Expr::IsNotNull(value) => not(Expression::IsNull(boxed(self, value)?), true),
            Expr::Unary(op, expr) => match (op, *expr) {
                (ast::Unary::Not, expr) => not(self.expression(expr)?, true),
                // The smallest integer only fits together with its sign.
                (ast::Unary::Minus, Expr::Number(digits)) => {
                    Expression::Constant(number(&format!("-{digits}"))?)
                }
                (ast::Unary::Minus, expr) => Expression::Negate(Box::new(self.expression(expr)?)),
                (ast::Unary::Plus, expr) => Expression::Plus(Box::new(self.expression(expr)?)),
                (ast::Unary::Other(op), _) => return unsupported(format!("operator {op}")),
            },
            Expr::Between {
                value,
                low,
                high,
                negated,
            } => {
                let value = boxed(self, value)?;
                let (low, high) = (boxed(self, low)?, boxed(self, high)?);
                not(Expression::Between(value, low, high), negated)
            }
            Expr::InList {
                value,
                list,
                negated,
            } => {
                let value = boxed(self, value)?;
                let list = list.into_iter().map(|item| self.expression(item));
                not(Expression::In(value, list.collect::<Result<_>>()?), negated)
            }
            Expr::Binary(left, op, right) => self.binary(*left, op, *right)?,
            Expr::Substring { text, from, length } => {
                let mut arguments = vec![self.expression(*text)?];
                arguments.push(match from {
                    Some(start) => self.expression(*start)?,
                    None => Expression::Constant(Value::Integer(1)),
                });
                if let Some(length) = length {
                    arguments.push(self.expression(*length)?);
                }
                Expression::Text(TextFunction::Substring, arguments)
            }
            Expr::Trim { side, what, text } => {
                let side = match side {
                    None | Some(ast::TrimSide::Both) => Side::Both,
                    Some(ast::TrimSide::Leading) => Side::Start,
                    Some(ast::TrimSide::Trailing) => Side::End,
                };
                // It is written first.
                let what = what.map(|what| self.expression(*what)).transpose()?;
                let mut arguments = vec![self.expression(*text)?];
                arguments.extend(what);
                Expression::Text(TextFunction::Trim(side), arguments)
            }
            Expr::Position { wanted, text } => {
                let wanted = self.expression(*wanted)?;
                let text = self.expression(*text)?;
                Expression::Text(TextFunction::Position, vec![text, wanted])
            }
            Expr::AnyOrAll {
                left,
                operator,
                right,
                is_all,
            } => self.any_or_all(*left, operator, *right, is_all)?,
            Expr::Like {
                value,
                pattern,
                escape,
                any,
                ignores_case,
                negated,
            } => self.like(*value, *pattern, escape, any, (ignores_case, negated))?,
            Expr::Case {
                operand,
                branches,
                otherwise,
            } => {
                // In the order of the text, as this also numbers the parameters.
                let operand = operand.map(|operand| boxed(self, operand)).transpose()?;
                let branches = branches.into_iter().map(|(when, then)| {
                    let when = self.expression(when)?;
                    Ok((when, self.expression(then)?))
                });
                let branches = branches.collect::<Result<_>>()?;
                let otherwise = otherwise.map(|result| boxed(self, result)).transpose()?;
                Expression::Case {
                    operand,
                    branches,
                    otherwise,
                }
            }
            Expr::Cast(expr, data_type) => self.cast(*expr, &data_type)?,
            Expr::TypedText(data_type, text) => {
                let is_time = !data_type.quoted
                    && ["timestamp", "timestamptz", "date"].contains(&data_type.name.as_str());
                if !is_time {
                    return unsupported(format!("a text after {}", data_type.text));
                }
                let (to, size) = column_type(&data_type)?;
                let text = Expression::Constant(Value::Text(text));
                Expression::Cast(Box::new(text), to, size)
            }
            Expr::Collate(_) => return unsupported("COLLATE"),
            Expr::Function(function) => self.function(*function)?,
            Expr::Access(root, access) => self.access(*root, access)?,
            Expr::InQuery {
                value,
                query,
                negated,
            } => {
                let value = boxed(self, value)?;
                let subquery = self.subquery(*query, Wanted::List)?;
                not(Expression::InSubquery(value, subquery), negated)
            }
            Expr::Subquery(query) => Expression::Subquery(self.subquery(*query, Wanted::Value)?),
            Expr::Exists { query, negated } => {
                let subquery = self.subquery(*query, Wanted::Exists)?;
                not(Expression::Subquery(subquery), negated)
            }
            Expr::Interval { .. } => return unsupported(INTERVAL_ALONE),
            Expr::Extract { field, time } => {
                let Some(part) = Part::named(&field) else {
                    return unsupported(format!("EXTRACT of {}", field.to_ascii_lowercase()));
                };
                let function = ScalarFunction::Part(part, true);
                Expression::Scalar(function, vec![self.expression(*time)?])
            }
            Expr::Array(_) => return unsupported("an array as a value, except after ANY or ALL"),
            Expr::Row(_) => return unsupported("several values in parentheses as one value"),
        })
    }

    /// `left = ANY (right)` and the like.
    fn any_or_all(
        &mut self,
        left: Expr,
        operator: ast::Binary,
        right: Expr,
        is_all: bool,
    ) -> Result<Expression> {
        Ok(match (operator, is_all) {
            // An array in a column of the catalog, or a parameter, as a text.
            (ast::Binary::Eq, false)
                if matches!(right, Expr::Name(_) | Expr::Path(_)) || is_array_parameter(&right) =>
            {
                let value = self.expression(left)?;
                let array = self.expression(right)?;
                if let Expression::Parameter(position) = array {
                    self.arrays.push((position, None));
                }
                Expression::Pg(PgFunction::ArrayContains, vec![value, array])
            }
            // This is how PostgreSQL shows `a IN (1, 2)`.
            (ast::Binary::Eq, false) => {
                let value = Box::new(self.expression(left)?);
                Expression::In(value, self.array(right)?)
            }
            (ast::Binary::NotEq, true) => {
                let value = Box::new(self.expression(left)?);
                Expression::Not(Box::new(Expression::In(value, self.array(right)?)))
            }
            (operator, is_all) => {
                let like = like_operator(operator)?;
                let value = self.expression(left)?;
                let each = self.like_each(value, right, like)?;
                match is_all {
                    true => Expression::And(each),
                    false => Expression::Or(each),
                }
            }
        })
    }

    /// `CAST(value AS type)` and `value::type`.
    fn cast(&mut self, expr: Expr, data_type: &ast::DataType) -> Result<Expression> {
        // `$1::int[]`: an array of integers.
        if let Some(element) = array_element(data_type)
            && matches!(expr, Expr::Parameter(_))
            && (catalog_type(element).is_some() || cast_type(element).is_ok())
        {
            let parameter = self.expression(expr)?;
            if let Expression::Parameter(position) = parameter {
                let element = match catalog_type(element) {
                    Some(CatalogType::Same(found)) => Some(found),
                    _ => cast_type(element).ok().map(|(found, _)| found),
                };
                self.arrays.push((position, element));
            }
            return Ok(Expression::Cast(Box::new(parameter), Type::Text, Size::Any));
        }
        // A `tsvector` or a `tsquery` that is written as PostgreSQL shows them.
        if let Some(function) = search_cast(data_type) {
            return Ok(Expression::Search(function, vec![self.expression(expr)?]));
        }
        if let Some(found) = type_oids(&expr, data_type) {
            return Ok(Expression::Constant(found?));
        }
        Ok(match catalog_type(data_type) {
            Some(CatalogType::Relation) => {
                let function = match &expr {
                    Expr::Text(_) => PgFunction::RelationOid,
                    _ => PgFunction::RelationName,
                };
                self.uses_catalog = true;
                Expression::Pg(function, vec![self.expression(expr)?])
            }
            Some(CatalogType::Function(function)) => {
                Expression::Pg(function, vec![self.expression(expr)?])
            }
            Some(CatalogType::Procedure { has_arguments }) => match expr {
                // Only names of functions, which are compared with others.
                Expr::Text(name) => {
                    let name = name.strip_prefix("pg_catalog.").unwrap_or(&name);
                    Expression::Constant(Value::Text(name.to_owned()))
                }
                other => {
                    self.uses_catalog = true;
                    let function = PgFunction::FunctionName { has_arguments };
                    Expression::Pg(function, vec![self.expression(other)?])
                }
            },
            Some(CatalogType::Same(to)) => {
                Expression::Cast(Box::new(self.expression(expr)?), to, Size::Any)
            }
            None => {
                let (to, size) = cast_type(data_type)?;
                Expression::Cast(Box::new(self.expression(expr)?), to, size)
            }
        })
    }

    /// `indkey[0]`, for the arrays of numbers in the catalog, and `(keys).n`, where `keys` is
    /// from `_pg_expandarray`.
    fn access(&mut self, root: Expr, mut access: Vec<ast::Access>) -> Result<Expression> {
        match (access.pop(), access.is_empty()) {
            (Some(ast::Access::Index(index)), true) => {
                let element = match is_schemas(&root) {
                    true => PgFunction::Element,
                    false => PgFunction::ArrayElement,
                };
                let arguments = vec![self.expression(root)?, self.expression(index)?];
                Ok(Expression::Pg(element, arguments))
            }
            (Some(ast::Access::Field(name)), true)
                if matches!(root, Expr::Nested(_))
                    && let Some(field) = expanded_field(&name) =>
            {
                Ok(Expression::Pg(field, vec![self.expression(root)?]))
            }
            (Some(ast::Access::Slice), _) => unsupported("a part of an array, such as a[1:2]"),
            _ => unsupported("a field of a value, such as (a).b"),
        }
    }

    /// `date_trunc('hour', time)` and `time_bucket('1 hour', time)`.
    fn time_function(&mut self, name: &str, function: ast::Function) -> Result<Expression> {
        let arguments = plain_arguments(function, name)?;
        let Ok([first, time]) = <[Expr; 2]>::try_from(arguments) else {
            let reason = match name {
                "date_trunc" => "date_trunc needs a unit and a time",
                _ => "time_bucket needs a width and a time",
            };
            return Err(Error::InvalidQuery(reason.into()));
        };
        let function = match name {
            "date_trunc" => TimeFunction::Truncate(time::unit(&first)?),
            _ => TimeFunction::Bucket(time::width(&first)?),
        };
        Ok(Expression::Time(function, Box::new(self.expression(time)?)))
    }

    /// Converts a function of full-text search. The configuration, such as `'english'`, comes
    /// first if there is one, and must be written as a text.
    fn search_call(
        &mut self,
        name: &str,
        found: SearchFunction,
        function: ast::Function,
    ) -> Result<Expression> {
        let mut arguments = plain_arguments(function, name)?;
        // How many arguments there can be without a configuration.
        let (least, most) = match found {
            SearchFunction::Rank | SearchFunction::Headline(_) => (2, 3),
            _ => (1, 1),
        };
        let has_config = match found {
            SearchFunction::Rank => false,
            // With three arguments, the last can be the options, or the first the
            // configuration. PostgreSQL knows it from their types.
            SearchFunction::Headline(_) if arguments.len() == most => {
                is_search_config(&arguments[0]) && !is_search_query(&arguments[1])
            }
            _ => arguments.len() == most + 1,
        };
        let mut found = found;
        if has_config {
            found = found.with(search_config(&arguments.remove(0))?);
        }
        if !(least..=most).contains(&arguments.len()) {
            let reason = format!("{name} has the wrong number of arguments");
            return Err(Error::InvalidQuery(reason));
        }
        let arguments = arguments.into_iter().map(|each| self.expression(each));
        Ok(Expression::Search(found, arguments.collect::<Result<_>>()?))
    }

    fn function(&mut self, function: ast::Function) -> Result<Expression> {
        use ast::{Argument, Arguments};

        let name = ast::shown(&function.name);
        // PostgreSQL shows some names in quotes, such as `"left"`.
        let lower_name = match &function.name[..] {
            [name] => name.value.to_ascii_lowercase(),
            [schema, name] if schema.value.eq_ignore_ascii_case("pg_catalog") => {
                name.value.to_ascii_lowercase()
            }
            _ => name.to_ascii_lowercase(),
        };
        if let Some(found) = pg::functions::find(&lower_name) {
            return self.pg_call(function, found);
        }
        if let Some(found) = SearchFunction::named(&lower_name) {
            return self.search_call(&name, found, function);
        }
        if lower_name == "row_number" {
            return self.row_number(function);
        }
        if ["date_trunc", "time_bucket"].contains(&lower_name.as_str()) {
            return self.time_function(&lower_name, function);
        }
        if lower_name == "array"
            && let Arguments::Query(_) = &function.arguments
        {
            return self.array_of_rows(function);
        }
        // Nothing but the name, and parentheses with nothing in them or none.
        let is_alone =
            function.distinct.is_none() && function.order.is_empty() && function.over.is_none();
        let is_call = matches!(&function.arguments, Arguments::List(list) if list.is_empty());
        let is_word = function.arguments == Arguments::None;
        if ["current_timestamp", "localtimestamp", "now"].contains(&lower_name.as_str()) {
            // With an argument, it would have fewer digits.
            let is_right = match lower_name.as_str() {
                "now" => is_call,
                _ => is_word,
            };
            if !is_alone || !is_right {
                return unsupported(format!("this use of {name}"));
            }
            self.times += 1;
            return Ok(match lower_name.as_str() {
                "localtimestamp" => local_now(),
                _ => Expression::Now,
            });
        }
        // The second one is of the extension uuid-ossp.
        let unqualified = lower_name.strip_prefix("public.").unwrap_or(&lower_name);
        if ["gen_random_uuid", "uuid_generate_v4"].contains(&unqualified) && is_alone && is_call {
            self.randoms += 1;
            return Ok(Expression::RandomUuid);
        }
        if lower_name == "current_date" {
            if !is_alone || !is_word {
                return unsupported(format!("this use of {name}"));
            }
            self.times += 1;
            return Ok(today());
        }
        let found = match lower_name.as_str() {
            "count" => Some(Function::Count),
            "sum" => Some(Function::Sum),
            "avg" => Some(Function::Average),
            "min" => Some(Function::Min),
            "max" => Some(Function::Max),
            "string_agg" => Some(Function::StringAgg),
            "array_agg" => Some(Function::ArrayAgg),
            "coalesce" | "nullif" | "abs" | "mod" | "date_part" => None,
            name if ScalarFunction::named(name).is_some() => None,
            name if text_function(name).is_some() || size_function(name).is_some() => None,
            _ => return unsupported(format!("function {name}")),
        };
        let Some(found) = found else {
            return self.scalar_call(&name, &lower_name, function);
        };
        let ast::Function {
            arguments: Arguments::List(mut list),
            distinct,
            order,
            over: None,
            ..
        } = function
        else {
            return unsupported(format!("this use of {name}"));
        };
        let mut separator = None;
        if found == Function::StringAgg {
            let Some(Argument::Value(Expr::Text(text))) = list.pop() else {
                return unsupported(format!("{name} without a text in quotes after the value"));
            };
            separator = Some(text);
        }
        let argument = match (list.pop(), list.is_empty()) {
            (Some(argument), true) => argument,
            _ => return unsupported(format!("{name} without exactly one argument")),
        };
        let order = self.order(order)?;
        let argument = match argument {
            Argument::Value(argument) => Some(Box::new(self.expression(argument)?)),
            Argument::All if found == Function::Count && distinct.is_none() => None,
            _ => return unsupported(format!("this argument of {name}")),
        };
        Ok(Expression::Aggregate {
            function: found,
            argument,
            distinct: distinct == Some(true),
            separator,
            order,
        })
    }

    /// Converts the call of a function that is no aggregate.
    fn scalar_call(
        &mut self,
        name: &str,
        lower_name: &str,
        function: ast::Function,
    ) -> Result<Expression> {
        let is_size = size_function(lower_name).is_some();
        let arguments = plain_arguments(function, name)?;
        let arguments = arguments.into_iter().map(|argument| match argument {
            // A name of a table as PostgreSQL has it: 'users'::regclass.
            Expr::Cast(expr, data_type) if is_size && data_type.is("regclass") => {
                self.expression(*expr)
            }
            argument => self.expression(argument),
        });
        let mut arguments: Vec<_> = arguments.collect::<Result<_>>()?;
        let wrong_count = || {
            let reason = format!("{name} has the wrong number of arguments");
            Error::InvalidQuery(reason)
        };
        if let Some(function) = size_function(lower_name) {
            let (Some(argument), true) = (arguments.pop(), arguments.is_empty()) else {
                return Err(wrong_count());
            };
            self.uses_sizes = true;
            return Ok(Expression::Size(function, Box::new(argument)));
        }
        if let Some(function) = text_function(lower_name) {
            return match function.arguments(arguments.len()) {
                Some(_) => Ok(Expression::Text(function, arguments)),
                None => Err(wrong_count()),
            };
        }
        if lower_name == "mod" {
            let (Some(right), Some(left), true) =
                (arguments.pop(), arguments.pop(), arguments.is_empty())
            else {
                return Err(wrong_count());
            };
            let (left, right) = (Box::new(left), Box::new(right));
            return Ok(Expression::Arithmetic(Arithmetic::Remainder, left, right));
        }
        if lower_name == "date_part" {
            let (Some(time), Some(Expression::Constant(Value::Text(part))), true) =
                (arguments.pop(), arguments.pop(), arguments.is_empty())
            else {
                let reason = "date_part needs a part that is written in the statement, \
                              such as 'year', and a time";
                return Err(Error::InvalidQuery(reason.into()));
            };
            let Some(part) = Part::named(&part) else {
                return unsupported(format!("date_part of {part}"));
            };
            return Ok(Expression::Scalar(
                ScalarFunction::Part(part, false),
                vec![time],
            ));
        }
        if let Some(function) = ScalarFunction::named(lower_name) {
            if !function.takes(arguments.len()) {
                return Err(wrong_count());
            }
            if function == ScalarFunction::Random {
                self.randoms += 1;
            }
            return Ok(Expression::Scalar(function, arguments));
        }
        let last = arguments.pop().map(Box::new);
        match (lower_name, last, arguments.pop(), arguments.is_empty()) {
            ("abs", Some(value), None, _) => Ok(Expression::Absolute(value)),
            ("nullif", Some(other), Some(value), true) => {
                Ok(Expression::NullIf(Box::new(value), other))
            }
            ("coalesce", Some(last), before, _) => {
                arguments.extend(before);
                arguments.push(*last);
                Ok(Expression::Coalesce(arguments))
            }
            _ => Err(wrong_count()),
        }
    }

    fn row_number(&mut self, function: ast::Function) -> Result<Expression> {
        const NAME: &str = "row_number";

        let is_plain = matches!(&function.arguments, ast::Arguments::List(list) if list.is_empty())
            && function.distinct.is_none()
            && function.order.is_empty();
        if !is_plain {
            return unsupported(format!("this use of {NAME}"));
        }
        let Some(ast::Window {
            partition,
            order,
            has_more: false,
        }) = function.over
        else {
            return unsupported(format!(
                "{NAME} without OVER (PARTITION BY ... ORDER BY ...)"
            ));
        };
        let partition = partition.into_iter().map(|key| self.expression(key));
        Ok(Expression::RowNumber {
            partition: partition.collect::<Result<_>>()?,
            order: self.order(order)?,
        })
    }

    /// `array(SELECT ...)`: the values of the rows as an array, written as PostgreSQL writes it,
    /// such as `{a,b}`.
    fn array_of_rows(&mut self, function: ast::Function) -> Result<Expression> {
        let ast::Arguments::Query(mut query) = function.arguments else {
            return unsupported("this use of array");
        };
        let ast::Body::Select(select) = &mut query.body else {
            return unsupported("array with something else than a SELECT");
        };
        let [ast::SelectItem::Value { .. }] = select.items.as_slice() else {
            return unsupported("array of a query without exactly one value");
        };
        let Some(ast::SelectItem::Value { value, .. }) = select.items.pop() else {
            unreachable!("was matched above");
        };
        select.items.push(ast::SelectItem::Value {
            value,
            alias: Some(Name {
                value: "element".to_owned(),
                quoted: true,
            }),
            text: String::new(),
        });
        let sql = "SELECT '{' || COALESCE(string_agg(CAST(element AS TEXT), ','), '') || '}' \
                   FROM (SELECT 1) AS elements";
        let mut template = template_query(sql)?;
        let ast::Body::Select(select) = &mut template.body else {
            unreachable!("it is a SELECT");
        };
        let ast::TableFactor::Derived { query: inner, .. } = &mut select.from[0].table else {
            unreachable!("it is a query in FROM");
        };
        *inner = query;
        self.expression(Expr::Subquery(template))
    }

    /// Converts a function of PostgreSQL for its catalog.
    fn pg_call(
        &mut self,
        function: ast::Function,
        found: pg::functions::Found,
    ) -> Result<Expression> {
        use pg::functions::Found;

        let name = ast::shown(&function.name);
        let arguments = match function.arguments {
            _ if function.over.is_some()
                || function.distinct.is_some()
                || !function.order.is_empty() =>
            {
                return unsupported(format!("this use of {name}"));
            }
            ast::Arguments::None => Vec::new(),
            ast::Arguments::List(list) => list,
            ast::Arguments::Query(_) => return unsupported(format!("this use of {name}")),
        };
        // All of them, also where they are not used, so that the parameters are counted.
        let arguments = arguments.into_iter().map(|argument| match argument {
            ast::Argument::Value(argument) => self.expression(argument),
            _ => unsupported(format!("this argument of {name}")),
        });
        let mut arguments: Vec<_> = arguments.collect::<Result<_>>()?;
        Ok(match found {
            Found::Function(function) => {
                if function.uses_catalog() {
                    self.uses_catalog = true;
                }
                Expression::Pg(function, arguments)
            }
            Found::Constant(value) => Expression::Constant(value),
            Found::First if !arguments.is_empty() => arguments.swap_remove(0),
            Found::First => {
                return Err(Error::InvalidQuery(format!("{name} needs an argument")));
            }
        })
    }

    /// Converts a chain of operators, such as `a AND b AND c`. The grammar nests the
    /// first ones most deeply, so this goes down in a loop.
    fn binary(&mut self, left: Expr, op: ast::Binary, right: Expr) -> Result<Expression> {
        let mut first = left;
        let mut others = vec![(op, right)];
        while let Expr::Binary(left, op, right) = first {
            others.push((op, *right));
            first = *left;
        }
        let mut result = match time::interval(&first)? {
            // `interval '1 day' + time`
            Some(length) => {
                let Some((ast::Binary::Plus, time)) = others.pop() else {
                    return unsupported(INTERVAL_ALONE);
                };
                if time::interval(&time)?.is_some() {
                    return unsupported(INTERVAL_ALONE);
                }
                let time = Box::new(self.expression(time)?);
                Expression::Time(TimeFunction::Shift(length), time)
            }
            None => self.expression(first)?,
        };
        for (op, right) in others.into_iter().rev() {
            let length = match op {
                ast::Binary::Plus => time::interval(&right)?,
                ast::Binary::Minus => time::interval(&right)?.map(|length| length.negated()),
                _ => None,
            };
            if let Some(length) = length {
                result = Expression::Time(TimeFunction::Shift(length), Box::new(result));
                continue;
            }
            result = match op {
                ast::Binary::LikeMatch { .. } => {
                    self.like_one(result, right, None, like_operator(op)?)?
                }
                _ => combine(result, op, self.expression(right)?)?,
            };
        }
        Ok(result)
    }

    fn like(
        &mut self,
        value: Expr,
        pattern: Expr,
        escape: Option<Box<Expr>>,
        any: bool,
        like: (bool, bool),
    ) -> Result<Expression> {
        let value = self.expression(value)?;
        match (any, escape) {
            (false, escape) => self.like_one(value, pattern, escape.map(|each| *each), like),
            (true, None) => Ok(Expression::Or(self.like_each(value, pattern, like)?)),
            (true, Some(_)) => unsupported("LIKE ANY with ESCAPE"),
        }
    }

    /// `ignores_case` and `negated` are for ILIKE and NOT.
    fn like_one(
        &mut self,
        value: Expression,
        mut pattern: Expr,
        mut escape: Option<Expr>,
        (ignores_case, negated): (bool, bool),
    ) -> Result<Expression> {
        while let Expr::Nested(inner) = pattern {
            pattern = *inner;
        }
        // This is how PostgreSQL shows ESCAPE.
        if escape.is_none()
            && let Expr::Function(function) = &mut pattern
            && let [name] = &function.name[..]
            && name.value.eq_ignore_ascii_case("like_escape")
            && let ast::Arguments::List(list) = &mut function.arguments
            && let [_, _] = &list[..]
            && let Some(ast::Argument::Value(second)) = list.pop()
            && let Some(ast::Argument::Value(first)) = list.pop()
        {
            (pattern, escape) = (first, Some(second));
        }
        let pattern = self.expression(pattern)?;
        let escape = match escape.map(|escape| self.expression(escape)).transpose()? {
            None => Some('\\'),
            Some(escape) => {
                let text = match escape {
                    Expression::Cast(text, Type::Text, Size::Any) => *text,
                    other => other,
                };
                let Expression::Constant(Value::Text(text)) = text else {
                    return unsupported("ESCAPE with something else than a text");
                };
                let mut characters = text.chars();
                match (characters.next(), characters.next()) {
                    (escape, None) => escape,
                    _ => {
                        let reason = "ESCAPE needs one character, or none";
                        return Err(Error::InvalidQuery(reason.into()));
                    }
                }
            }
        };
        let like = Like {
            escape,
            ignores_case,
        };
        let like = Expression::Like(Box::new(value), Box::new(pattern), like);
        Ok(match negated {
            true => Expression::Not(Box::new(like)),
            false => like,
        })
    }

    /// Compares a value with each pattern in an array.
    fn like_each(
        &mut self,
        value: Expression,
        patterns: Expr,
        (ignores_case, negated): (bool, bool),
    ) -> Result<Vec<Expression>> {
        // Each pattern gets a copy. That must not double anything large, again and again.
        let mut inner = &value;
        while let Expression::Cast(value, ..) = inner {
            inner = value;
        }
        if !matches!(inner, Expression::Column { .. } | Expression::Constant(_)) {
            return unsupported("LIKE ANY for something else than a column");
        }
        let like = Like {
            escape: Some('\\'),
            ignores_case,
        };
        let patterns = self.array(patterns)?.into_iter().map(|pattern| {
            let like = Expression::Like(Box::new(value.clone()), Box::new(pattern), like);
            match negated {
                true => Expression::Not(Box::new(like)),
                false => like,
            }
        });
        Ok(patterns.collect())
    }

    /// Returns the values of an `ARRAY[1, 2]`. It can also be cast, such as to `INT[]`.
    fn array(&mut self, mut array: Expr) -> Result<Vec<Expression>> {
        // The types of the values, the last one first.
        let mut types = Vec::new();
        loop {
            array = match array {
                Expr::Nested(inner) => *inner,
                // '{int,int8}'::regtype[]: the OIDs of types.
                Expr::Cast(ref expr, ref data_type)
                    if types.is_empty()
                        && let Some(found) = type_oids(expr, data_type) =>
                {
                    let elements = pg::functions::elements_or_null(&found?);
                    let oids = elements.into_iter().flatten().map(|oid| {
                        let oid = oid.parse().expect("written by type_oids");
                        Expression::Constant(Value::Integer(oid))
                    });
                    return Ok(oids.collect());
                }
                Expr::Cast(expr, data_type) if array_element(&data_type).is_some() => {
                    let to = array_element(&data_type).expect("was checked above");
                    types.push(match catalog_type(to) {
                        Some(CatalogType::Same(to)) => (to, Size::Any),
                        _ => cast_type(to)?,
                    });
                    *expr
                }
                // An array as PostgreSQL writes it: '{a,b}'::text[].
                Expr::Text(text) if !types.is_empty() => {
                    let elements = pg::functions::elements_or_null(&Value::Text(text));
                    let values = elements.into_iter().map(|element| {
                        let value = Expression::Constant(element.map_or(Value::Null, Value::Text));
                        let types = types.iter().rev();
                        types.fold(value, |value, (to, size)| {
                            Expression::Cast(Box::new(value), *to, *size)
                        })
                    });
                    return Ok(values.collect());
                }
                Expr::Array(elements) => {
                    let values = elements.into_iter().map(|value| {
                        let value = self.expression(value)?;
                        let types = types.iter().rev();
                        Ok(types.fold(value, |value, (to, size)| {
                            Expression::Cast(Box::new(value), *to, *size)
                        }))
                    });
                    return values.collect();
                }
                _ => return unsupported("ANY or ALL with something else than ARRAY[...]"),
            }
        }
    }

    /// Either all parameters are `?`, or all have a number, such as `?1` or `$1`.
    fn parameter(&mut self, name: &str) -> Result<Expression> {
        let is_numbered = name != "?";
        if *self.numbered.get_or_insert(is_numbered) != is_numbered {
            let reason = "either all parameters or none must have a number";
            return Err(Error::Syntax(reason.into()));
        }
        let number = if is_numbered {
            // More could not be passed anyway, and would need a lot of memory.
            let number = name[1..].parse().ok().filter(|n| (1..=65_535).contains(n));
            number.ok_or_else(|| Error::Syntax(format!("invalid parameter {name}")))?
        } else {
            self.parameters + 1
        };
        self.parameters = self.parameters.max(number);
        Ok(Expression::Parameter(number - 1))
    }
}

/// Returns the values of a call that has nothing but values in its parentheses.
fn plain_arguments(function: ast::Function, name: &str) -> Result<Vec<Expr>> {
    let ast::Function {
        arguments: ast::Arguments::List(list),
        distinct: None,
        over: None,
        ..
    } = function
    else {
        return unsupported(format!("this use of {name}"));
    };
    if !function.order.is_empty() {
        return unsupported(format!("this use of {name}"));
    }
    let values = list.into_iter().map(|argument| match argument {
        ast::Argument::Value(value) => Ok(value),
        _ => unsupported(format!("this argument of {name}")),
    });
    values.collect()
}

/// The name of a function in lower case, without the schema of the catalog.
fn function_name(function: &ast::Function) -> String {
    let name = ast::shown(&function.name).to_ascii_lowercase();
    match name.strip_prefix("pg_catalog.") {
        Some(name) => name.to_owned(),
        None => name,
    }
}

fn combine(left: Expression, op: ast::Binary, right: Expression) -> Result<Expression> {
    use ast::Binary as Op;

    let compare = |op, left, right| Expression::Compare(op, Box::new(left), Box::new(right));
    let arithmetic = |op, left, right| Expression::Arithmetic(op, Box::new(left), Box::new(right));
    Ok(match op {
        Op::And => match left {
            Expression::And(mut all) => {
                all.push(right);
                Expression::And(all)
            }
            left => Expression::And(vec![left, right]),
        },
        Op::Or => match left {
            Expression::Or(mut all) => {
                all.push(right);
                Expression::Or(all)
            }
            left => Expression::Or(vec![left, right]),
        },
        Op::Eq => compare(Comparison::Equal, left, right),
        Op::RegexMatch {
            negated,
            ignores_case,
        } => Expression::Pg(
            PgFunction::Match {
                negated,
                ignores_case,
            },
            vec![left, right],
        ),
        Op::NotEq => compare(Comparison::NotEqual, left, right),
        Op::Lt => compare(Comparison::Less, left, right),
        Op::LtEq => compare(Comparison::LessOrEqual, left, right),
        Op::Gt => compare(Comparison::Greater, left, right),
        Op::GtEq => compare(Comparison::GreaterOrEqual, left, right),
        Op::Plus => arithmetic(Arithmetic::Add, left, right),
        Op::Minus => arithmetic(Arithmetic::Subtract, left, right),
        Op::Multiply => arithmetic(Arithmetic::Multiply, left, right),
        Op::Divide => arithmetic(Arithmetic::Divide, left, right),
        Op::Modulo => arithmetic(Arithmetic::Remainder, left, right),
        Op::BitwiseAnd => arithmetic(Arithmetic::BitAnd, left, right),
        Op::BitwiseOr => arithmetic(Arithmetic::BitOr, left, right),
        Op::StringConcat => match left {
            Expression::Text(TextFunction::Join, mut all) => {
                all.push(right);
                Expression::Text(TextFunction::Join, all)
            }
            left => Expression::Text(TextFunction::Join, vec![left, right]),
        },
        Op::Arrow => Expression::Member(Box::new(left), Box::new(right)),
        Op::LongArrow => Expression::MemberText(Box::new(left), Box::new(right)),
        Op::AtAt => Expression::Search(SearchFunction::Matches, vec![left, right]),
        other => return unsupported(format!("operator {}", other.text())),
    })
}

/// Returns what a cast to this type does, if it is one of full-text search.
fn search_cast(data_type: &ast::DataType) -> Option<SearchFunction> {
    if data_type.is("tsvector") {
        return Some(SearchFunction::ReadVector);
    }
    data_type.is("tsquery").then_some(SearchFunction::ReadQuery)
}

/// Returns the name of a text search configuration, if the expression is one: `'english'` or
/// `'english'::regconfig`. Also whether the cast says so.
fn search_config_name(expression: &Expr) -> Option<(&str, bool)> {
    match expression {
        Expr::Nested(inner) => search_config_name(inner),
        Expr::Cast(expr, data_type) if data_type.is("regconfig") => {
            Some((search_config_name(expr)?.0, true))
        }
        Expr::Text(name) => Some((name, false)),
        _ => None,
    }
}

/// Returns whether the first argument of `ts_headline` is its configuration, and not its
/// document.
fn is_search_config(expression: &Expr) -> bool {
    match search_config_name(expression) {
        Some((name, is_cast)) => is_cast || crate::search::Config::named(name).is_some(),
        None => false,
    }
}

/// Returns whether an expression is certainly a `tsquery`.
fn is_search_query(expression: &Expr) -> bool {
    search_value(expression).is_some_and(SearchFunction::is_query)
}

/// Returns what makes the `tsvector` or `tsquery` that an expression is, if it is one.
fn search_value(expression: &Expr) -> Option<SearchFunction> {
    let found = match expression {
        Expr::Nested(inner) => return search_value(inner),
        Expr::Cast(_, data_type) => search_cast(data_type)?,
        Expr::Function(function) => SearchFunction::named(&function_name(function))?,
        _ => return None,
    };
    (found.is_vector() || found.is_query()).then_some(found)
}

fn search_config(expression: &Expr) -> Result<crate::search::Config> {
    let Some((name, _)) = search_config_name(expression) else {
        return unsupported("a text search configuration that is not written as a text");
    };
    let found = crate::search::Config::named(name);
    found.ok_or_else(|| {
        let reason =
            format!("the text search configuration {name:?}, there are simple and english");
        Error::Unsupported(reason)
    })
}

fn size_function(name: &str) -> Option<SizeFunction> {
    let name = name.strip_prefix("pg_catalog.").unwrap_or(name);
    Some(match name {
        "pg_database_size" => SizeFunction::Database,
        "pg_table_size" => SizeFunction::Table,
        "pg_indexes_size" => SizeFunction::Indexes,
        "pg_relation_size" => SizeFunction::Relation,
        "pg_total_relation_size" => SizeFunction::TotalRelation,
        _ => return None,
    })
}

fn text_function(name: &str) -> Option<TextFunction> {
    Some(match name {
        "concat" => TextFunction::Concat,
        "concat_ws" => TextFunction::ConcatWithSeparator,
        "lower" => TextFunction::Lower,
        "upper" => TextFunction::Upper,
        "length" | "char_length" | "character_length" => TextFunction::Length,
        "octet_length" => TextFunction::OctetLength,
        "substr" | "substring" => TextFunction::Substring,
        "btrim" => TextFunction::Trim(Side::Both),
        "ltrim" => TextFunction::Trim(Side::Start),
        "rtrim" => TextFunction::Trim(Side::End),
        "replace" => TextFunction::Replace,
        "left" => TextFunction::Left,
        "right" => TextFunction::Right,
        "strpos" => TextFunction::Position,
        "starts_with" => TextFunction::StartsWith,
        "md5" => TextFunction::Md5,
        "split_part" => TextFunction::SplitPart,
        "lpad" => TextFunction::Pad(Side::Start),
        "rpad" => TextFunction::Pad(Side::End),
        "initcap" => TextFunction::InitCap,
        "reverse" => TextFunction::Reverse,
        "repeat" => TextFunction::Repeat,
        _ => return None,
    })
}

/// Returns whether an operator for LIKE ignores case, and whether it is negated.
fn like_operator(op: ast::Binary) -> Result<(bool, bool)> {
    match op {
        ast::Binary::LikeMatch {
            negated,
            ignores_case,
        } => Ok((ignores_case, negated)),
        other => unsupported(format!("operator {} with ANY or ALL", other.text())),
    }
}

/// Returns a query for all rows of another one.
fn all_of_query(query: usize) -> Select {
    Select {
        items: vec![SelectItem::All],
        from: vec![FromTable {
            table: TableReference {
                name: String::new(),
                alias: None,
            },
            query: Some(query),
            is_left: false,
            on: None,
            using: Vec::new(),
        }],
        ..Select::default()
    }
}

impl Subquery {
    fn new(select: Select, wanted: Wanted) -> Self {
        Self {
            select,
            combined: Vec::new(),
            wanted,
            parent: None,
            name: String::new(),
            columns: Vec::new(),
            is_view: false,
            is_lateral: false,
        }
    }
}

fn create_view(create: ast::CreateView) -> Result<CreateView> {
    let parsed = parse(&create.query)?;
    if !matches!(parsed.statement, Statement::Select(_)) {
        return unsupported("a view without SELECT");
    }
    if parsed.parameters > 0 {
        return unsupported("a parameter in a view");
    }
    Ok(CreateView {
        name: table_name(create.name)?,
        columns: names(create.columns),
        query: create.query,
        if_not_exists: create.if_not_exists,
        or_replace: create.or_replace,
    })
}

/// Returns the main part of a query that has nothing else. The queries of WITH are put
/// where their names are used.
fn query_body(mut query: ast::Query) -> Result<ast::Body> {
    if let Some(with) = query.with.take() {
        inline_with(with, &mut query.body)?;
    }
    if !query.order.is_empty() || query.limit.is_some() || query.offset.is_some() {
        return unsupported("a part of this query");
    }
    Ok(query.body)
}

/// Puts the queries of `WITH a AS (...)` where `a` is in FROM, also in the later ones, as
/// if they were written there.
fn inline_with(with: ast::With, body: &mut ast::Body) -> Result<()> {
    fn inline(cte: &ast::Cte, factor: &mut ast::TableFactor) {
        let ast::TableFactor::Table {
            name,
            alias,
            arguments: None,
            ..
        } = factor
        else {
            return;
        };
        let wanted = &cte.alias.name;
        let is_it = matches!(&name[..], [name] if name.value == wanted.value);
        if !is_it {
            return;
        }
        let alias = match alias.take() {
            Some(alias) if alias.columns.is_empty() => ast::Alias {
                columns: cte.alias.columns.clone(),
                ..alias
            },
            Some(alias) => alias,
            None => cte.alias.clone(),
        };
        *factor = ast::TableFactor::Derived {
            lateral: false,
            query: cte.query.clone(),
            alias: Some(alias),
        };
    }

    if with.recursive {
        return unsupported("WITH RECURSIVE");
    }
    let mut tables = with.tables;
    for position in 0..tables.len() {
        if tables[position].has_materialized {
            return unsupported("this kind of WITH");
        }
        let (before, after) = tables.split_at_mut(position + 1);
        let cte = &before[position];
        for later in after {
            walk::query(&mut later.query, &mut |factor| inline(cte, factor));
        }
        walk::body(body, &mut |factor| inline(cte, factor));
    }
    Ok(())
}

/// Goes to every table in FROM of a query, also in the queries inside of it. The tables
/// in parentheses and the queries in FROM come before what they are in.
mod walk {
    use super::ast::{
        Access, Argument, Arguments, Body, Expr, JoinConstraint, OrderBy, Query, SelectItem,
        TableFactor, TableWithJoins,
    };

    type Visit<'v> = &'v mut dyn FnMut(&mut TableFactor);

    pub fn query(query: &mut Query, visit: Visit<'_>) {
        if let Some(with) = &mut query.with {
            for table in &mut with.tables {
                self::query(&mut table.query, visit);
            }
        }
        body(&mut query.body, visit);
        order(&mut query.order, visit);
        for each in query.limit.iter_mut().chain(&mut query.offset) {
            expression(each, visit);
        }
    }

    pub fn body(body: &mut Body, visit: Visit<'_>) {
        match body {
            Body::Select(select) => {
                let items = select.items.iter_mut().filter_map(|item| match item {
                    SelectItem::Value { value, .. } => Some(value),
                    _ => None,
                });
                for each in select.distinct_on.iter_mut().chain(items) {
                    expression(each, visit);
                }
                for table in &mut select.from {
                    tables(table, visit);
                }
                let rest = (select.filter.iter_mut())
                    .chain(&mut select.group)
                    .chain(&mut select.having);
                for each in rest {
                    expression(each, visit);
                }
            }
            Body::Query(inner) => query(inner, visit),
            Body::Combined { left, right, .. } => {
                self::body(left, visit);
                self::body(right, visit);
            }
            Body::Values(rows) => {
                for each in rows.iter_mut().flatten() {
                    expression(each, visit);
                }
            }
        }
    }

    fn order(order: &mut [OrderBy], visit: Visit<'_>) {
        for term in order {
            expression(&mut term.value, visit);
        }
    }

    fn tables(table: &mut TableWithJoins, visit: Visit<'_>) {
        factor(&mut table.table, visit);
        for join in &mut table.joins {
            factor(&mut join.table, visit);
            if let JoinConstraint::On(on) = &mut join.constraint {
                expression(on, visit);
            }
        }
    }

    fn factor(factor: &mut TableFactor, visit: Visit<'_>) {
        match factor {
            TableFactor::Table { arguments, .. } => {
                for argument in arguments.iter_mut().flatten() {
                    if let Argument::Value(value) = argument {
                        expression(value, visit);
                    }
                }
            }
            TableFactor::Derived { query, .. } => self::query(query, visit),
            TableFactor::Nested(inner, _) => tables(inner, visit),
        }
        visit(factor);
    }

    fn expression(mut expr: &mut Expr, visit: Visit<'_>) {
        // A chain such as `a + b + c` is deep on its left side, so this goes down in a loop.
        while let Expr::Binary(left, _, right) = expr {
            expression(right, visit);
            expr = left;
        }
        match expr {
            Expr::Name(_)
            | Expr::Path(_)
            | Expr::Null
            | Expr::Boolean(_)
            | Expr::Number(_)
            | Expr::Text(_)
            | Expr::Hex(_)
            | Expr::Parameter(_)
            | Expr::TypedText(..)
            | Expr::Binary(..) => {}
            Expr::Nested(inner)
            | Expr::Unary(_, inner)
            | Expr::IsNull(inner)
            | Expr::IsNotNull(inner)
            | Expr::Cast(inner, _)
            | Expr::Interval { value: inner, .. }
            | Expr::Extract { time: inner, .. }
            | Expr::Collate(inner) => expression(inner, visit),
            Expr::IsDistinct { left, right, .. }
            | Expr::AnyOrAll { left, right, .. }
            | Expr::Position {
                wanted: left,
                text: right,
            } => {
                expression(left, visit);
                expression(right, visit);
            }
            Expr::Between {
                value, low, high, ..
            } => {
                expression(value, visit);
                expression(low, visit);
                expression(high, visit);
            }
            Expr::InList { value, list, .. } => {
                expression(value, visit);
                for each in list {
                    expression(each, visit);
                }
            }
            Expr::InQuery { value, query, .. } => {
                expression(value, visit);
                self::query(query, visit);
            }
            Expr::Like {
                value,
                pattern,
                escape,
                ..
            } => {
                expression(value, visit);
                expression(pattern, visit);
                if let Some(escape) = escape {
                    expression(escape, visit);
                }
            }
            Expr::Case {
                operand,
                branches,
                otherwise,
            } => {
                if let Some(operand) = operand {
                    expression(operand, visit);
                }
                for (when, then) in branches {
                    expression(when, visit);
                    expression(then, visit);
                }
                if let Some(otherwise) = otherwise {
                    expression(otherwise, visit);
                }
            }
            Expr::Function(function) => {
                match &mut function.arguments {
                    Arguments::None => {}
                    Arguments::List(list) => {
                        for argument in list {
                            if let Argument::Value(value) = argument {
                                expression(value, visit);
                            }
                        }
                    }
                    Arguments::Query(query) => self::query(query, visit),
                }
                order(&mut function.order, visit);
                if let Some(window) = &mut function.over {
                    for each in &mut window.partition {
                        expression(each, visit);
                    }
                    order(&mut window.order, visit);
                }
            }
            Expr::Access(root, access) => {
                expression(root, visit);
                for each in access {
                    if let Access::Index(index) = each {
                        expression(index, visit);
                    }
                }
            }
            Expr::Substring { text, from, length } => {
                expression(text, visit);
                for each in from.iter_mut().chain(length) {
                    expression(each, visit);
                }
            }
            Expr::Trim { what, text, .. } => {
                if let Some(what) = what {
                    expression(what, visit);
                }
                expression(text, visit);
            }
            Expr::Subquery(query) | Expr::Exists { query, .. } => self::query(query, visit),
            Expr::Array(values) | Expr::Row(values) => {
                for each in values {
                    expression(each, visit);
                }
            }
        }
    }
}

fn table_reference(relation: ast::TableFactor) -> Result<TableReference> {
    let ast::TableFactor::Table {
        name,
        alias,
        arguments,
        with_ordinality,
    } = relation
    else {
        return unsupported("FROM with something else than a table");
    };
    // A function of the catalog without arguments, such as `pg_get_keywords()`, is read like
    // one of its tables.
    let is_function = match arguments {
        None => false,
        Some(arguments) if arguments.is_empty() => true,
        Some(_) => return unsupported("a part of this FROM"),
    };
    if with_ordinality {
        return unsupported("a part of this FROM");
    }
    if let Some(alias) = &alias
        && !alias.columns.is_empty()
    {
        let columns: Vec<_> = (alias.columns.iter())
            .map(|column| column.value.as_str())
            .collect();
        return unsupported(format!("{} ({})", alias.name.value, columns.join(", ")));
    }
    let (name, shown) = catalog_table_name(name)?;
    if is_function && pg::catalog::table_name(&name).is_none() {
        return unsupported(format!("function {name} in FROM"));
    }
    Ok(TableReference {
        name,
        alias: alias.map(|alias| alias.name.value).or(shown),
    })
}

/// Whether this is `current_schemas(...)`, the only function here that returns an array of texts.
fn is_schemas(array: &Expr) -> bool {
    match array {
        Expr::Nested(inner) => is_schemas(inner),
        Expr::Function(function) => function_name(function) == "current_schemas",
        _ => false,
    }
}

/// Returns `(1,a), (2,b)` for the elements of an array, as rows with the columns `x` and `n`.
/// JDBC reads the columns of an index with it.
const EXPAND: &str = "information_schema._pg_expandarray";

/// The function for `.x` or `.n` after something from `EXPAND`.
fn expanded_field(name: &Name) -> Option<PgFunction> {
    match name.value.to_ascii_lowercase().as_str() {
        "x" => Some(PgFunction::ExpandedElement),
        "n" => Some(PgFunction::ExpandedPosition),
        _ => None,
    }
}

/// Finds the calls of set-returning functions in an item, also in a calculation such as
/// `generate_subscripts(a, 1) + 1`, but not in subqueries or other functions.
fn set_function_calls<'e>(value: &'e mut Expr, found: &mut Vec<&'e mut Expr>) {
    match value {
        Expr::Function(function) => {
            let name = function_name(function);
            if matches!(name.as_str(), "unnest" | "generate_subscripts" | EXPAND) {
                found.push(value);
            }
        }
        Expr::Access(root, _) => set_function_calls(root, found),
        Expr::Binary(left, _, right) => {
            set_function_calls(left, found);
            set_function_calls(right, found);
        }
        Expr::Unary(_, expr) | Expr::Nested(expr) | Expr::Cast(expr, _) => {
            set_function_calls(expr, found);
        }
        _ => {}
    }
}

/// Moves `unnest(array)` and `generate_subscripts(array, 1)` in the items of a SELECT to
/// FROM, as one `unnest` of all of their arrays next to each other, which is what PostgreSQL
/// does with them.
fn set_functions_in_items(items: &mut [ast::SelectItem]) -> Result<Option<ast::TableWithJoins>> {
    const NAME: &str = "visaldb_set";
    let mut arrays: Vec<Expr> = Vec::new();
    let mut found = Vec::new();
    for item in items.iter_mut() {
        let ast::SelectItem::Value { value, .. } = item else {
            continue;
        };
        set_function_calls(value, &mut found);
    }
    for value in found {
        let Expr::Function(function) = value else {
            continue;
        };
        let name = function_name(function);
        let is_subscripts = match name.as_str() {
            "unnest" | EXPAND => false,
            "generate_subscripts" => true,
            _ => continue,
        };
        let is_expanded = name == EXPAND;
        let ast::Arguments::List(list) = &function.arguments else {
            continue;
        };
        let arguments: Vec<_> = list
            .iter()
            .map(|argument| match argument {
                ast::Argument::Value(value) => Some(value),
                _ => None,
            })
            .collect();
        let array = match (is_subscripts, arguments.as_slice()) {
            (false, [Some(array)]) => (*array).clone(),
            (true, [Some(array), Some(dimension)]) if integer_literal(dimension) == Some(1) => {
                (*array).clone()
            }
            _ => return unsupported(format!("this use of {name}")),
        };
        let column = format!("e{}", arrays.len());
        let sql = match is_subscripts {
            // Counted from where its own array starts, which is 0 for a vector such as
            // `indkey`, up to its length.
            true => format!(
                "CASE WHEN {NAME}.n <= COALESCE(array_length({NAME}.{column}_array, 1), 0) \
                 THEN {NAME}.n - 1 + array_lower({NAME}.{column}_array, 1) END"
            ),
            false if is_expanded => format!(
                "CASE WHEN {NAME}.n <= COALESCE(array_length({NAME}.{column}_array, 1), 0) \
                 THEN concat('(', {NAME}.{column}, ',', {NAME}.n, ')') END"
            ),
            false => format!("{NAME}.{column}"),
        };
        let mut template = template_query(&format!("SELECT {sql}"))?;
        let ast::Body::Select(select) = &mut template.body else {
            unreachable!("it is a SELECT");
        };
        let ast::SelectItem::Value {
            value: mut replacement,
            ..
        } = select.items.remove(0)
        else {
            unreachable!("it is a value");
        };
        if is_subscripts || is_expanded {
            // The array itself, which the CASE reads.
            fill_array_name(&mut replacement, &column, &array);
        }
        *value = replacement;
        arrays.push(array);
    }
    if arrays.is_empty() {
        return Ok(None);
    }
    let slots = (0..arrays.len()).map(|position| format!("visaldb_slot_{position}"));
    let columns = (0..arrays.len()).map(|position| format!("e{position}"));
    let sql = format!(
        "SELECT 1 FROM unnest({}) WITH ORDINALITY AS {NAME}({}, n)",
        slots.collect::<Vec<_>>().join(", "),
        columns.collect::<Vec<_>>().join(", ")
    );
    let mut template = template_query(&sql)?;
    let ast::Body::Select(select) = &mut template.body else {
        unreachable!("it is a SELECT");
    };
    let mut table = select.from.remove(0);
    if let ast::TableFactor::Table {
        arguments: Some(arguments),
        ..
    } = &mut table.table
    {
        for argument in arguments {
            if let ast::Argument::Value(value) = argument {
                fill(value, &arrays);
            }
        }
    }
    Ok(Some(table))
}

/// Puts `array` where `generate_subscripts` reads `visaldb_set.e0_array` and the like.
fn fill_array_name(expression: &mut Expr, column: &str, array: &Expr) {
    let wanted = format!("{column}_array");
    match expression {
        Expr::Path(names) if names.last().is_some_and(|name| name.value == wanted) => {
            *expression = Expr::Nested(Box::new(array.clone()));
        }
        Expr::Case { branches, .. } => {
            for (when, then) in branches {
                fill_array_name(when, column, array);
                fill_array_name(then, column, array);
            }
        }
        Expr::Binary(left, _, right) => {
            fill_array_name(left, column, array);
            fill_array_name(right, column, array);
        }
        Expr::Nested(inner) => fill_array_name(inner, column, array),
        Expr::Function(function) => {
            if let ast::Arguments::List(list) = &mut function.arguments {
                for argument in list {
                    if let ast::Argument::Value(value) = argument {
                        fill_array_name(value, column, array);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Makes a function in FROM that returns rows a query in FROM, such as
/// `generate_series(1, 3) AS s` and `pg_partition_ancestors(oid) WITH ORDINALITY AS a(relid, depth)`.
/// Returns others as they are.
fn set_function(relation: ast::TableFactor) -> Result<ast::TableFactor> {
    let ast::TableFactor::Table {
        name,
        alias,
        arguments: Some(arguments),
        with_ordinality,
    } = &relation
    else {
        return Ok(relation);
    };
    let function = match &name[..] {
        [name] => name,
        [schema, name] if schema.value.eq_ignore_ascii_case("pg_catalog") => name,
        _ => return Ok(relation),
    };
    let function = function.value.to_ascii_lowercase();
    if !["generate_series", "pg_partition_ancestors", "unnest"].contains(&function.as_str())
        || arguments.is_empty()
    {
        return Ok(relation);
    }
    if alias.as_ref().is_some_and(|alias| alias.has_types) {
        return unsupported(format!("this use of {function}"));
    }
    let mut values = Vec::new();
    for argument in arguments {
        let ast::Argument::Value(value) = argument else {
            return unsupported(format!("this argument of {function}"));
        };
        values.push(value);
    }
    // As in PostgreSQL, a function with one column and an alias without names of columns
    // names its column like the alias.
    let mut names = alias
        .iter()
        .flat_map(|alias| &alias.columns)
        .map(|each| each.value.clone());
    let only_name = alias
        .as_ref()
        .filter(|alias| alias.columns.is_empty())
        .map(|alias| alias.name.value.clone());
    let mut name_or = |default: &str| {
        names
            .next()
            .or_else(|| only_name.clone())
            .unwrap_or_else(|| default.to_owned())
    };
    let mut columns = vec![quoted(&name_or(&function))];
    if function == "unnest" {
        for _ in 1..values.len() {
            columns.push(quoted(&name_or(&function)));
        }
    }
    let column = columns[0].clone();
    let ordinality = quoted(&name_or("ordinality"));
    let query = match (function.as_str(), values.as_slice()) {
        ("pg_partition_ancestors", [_]) => {
            let ordinality = match with_ordinality {
                true => format!(", 1 AS {ordinality}"),
                false => String::new(),
            };
            format!("SELECT visaldb_slot_0 AS {column}{ordinality}")
        }
        // The elements of arrays of the catalog, which are texts such as `{a,b}`, next to each
        // other. A shorter one has NULL after its end.
        ("unnest", arrays) => {
            // It is a text here, and no array.
            if arrays.iter().any(|array| search_value(array).is_some()) {
                return unsupported("unnest of a tsvector");
            }
            let end = pg::functions::SERIES_END as i32;
            let table = pg::catalog::series_name(0, end, 1);
            let table = table.strip_prefix("pg_catalog.").unwrap_or(&table);
            let ordinality = match with_ordinality {
                true => format!(", generate_series AS {ordinality}"),
                false => String::new(),
            };
            let elements = arrays.iter().zip(&columns).enumerate();
            let elements = elements.map(|(position, (array, column))| {
                let mut array = *array;
                while let Expr::Nested(inner) = array {
                    array = inner;
                }
                let element = match is_number_array(array) {
                    true => "visaldb_number_element",
                    false => "visaldb_element",
                };
                let element =
                    format!("pg_catalog.{element}(visaldb_slot_{position}, generate_series)");
                // The elements of `$1::integer[]` are numbers.
                match array {
                    Expr::Cast(_, data_type)
                        if let Some(to) = array_element(data_type)
                            && cast_type(to).is_ok() =>
                    {
                        format!("CAST({element} AS {}) AS {column}", to.text)
                    }
                    _ => format!("{element} AS {column}"),
                }
            });
            let bounds = (0..arrays.len()).map(|position| {
                format!(
                    "generate_series <= pg_catalog.visaldb_series_bound(\
                     COALESCE(pg_catalog.array_length(visaldb_slot_{position}, 1), 0))"
                )
            });
            format!(
                "SELECT {}{ordinality} FROM pg_catalog.{} WHERE generate_series >= 1 AND ({})",
                elements.collect::<Vec<_>>().join(", "),
                quoted(table),
                bounds.collect::<Vec<_>>().join(" OR ")
            )
        }
        ("generate_series", [first, last, step @ ..]) if step.len() <= 1 => {
            let numbers = [Some(*first), Some(*last), step.first().copied()];
            let numbers = numbers.map(|value| value.map_or(Some(1), integer_literal));
            match numbers {
                [Some(first), Some(last), Some(step)] if step != 0 => {
                    let count = (i64::from(last) - i64::from(first)) / i64::from(step) + 1;
                    if count > pg::catalog::MAX_SERIES {
                        return unsupported(format!(
                            "generate_series with more than {} numbers",
                            pg::catalog::MAX_SERIES
                        ));
                    }
                    let ordinality = match with_ordinality {
                        true => {
                            format!(", (generate_series - {first}) / {step} + 1 AS {ordinality}")
                        }
                        false => String::new(),
                    };
                    let table = pg::catalog::series_name(first, last, step);
                    let table = table.strip_prefix("pg_catalog.").unwrap_or(&table);
                    format!(
                        "SELECT generate_series AS {column}{ordinality} FROM pg_catalog.{}",
                        quoted(table)
                    )
                }
                // The bounds are only known while the query runs. They read the numbers that
                // can be read like this.
                [_, _, Some(1)] => {
                    let end = pg::functions::SERIES_END as i32;
                    let table = pg::catalog::series_name(0, end, 1);
                    let table = table.strip_prefix("pg_catalog.").unwrap_or(&table);
                    let ordinality = match with_ordinality {
                        true => format!(", generate_series - visaldb_slot_0 + 1 AS {ordinality}"),
                        false => String::new(),
                    };
                    format!(
                        "SELECT generate_series AS {column}{ordinality} FROM pg_catalog.{} \
                         WHERE generate_series >= pg_catalog.visaldb_series_bound(visaldb_slot_0) \
                         AND generate_series <= pg_catalog.visaldb_series_bound(visaldb_slot_1)",
                        quoted(table)
                    )
                }
                _ => return unsupported("generate_series with these arguments"),
            }
        }
        _ => return unsupported(format!("{function} with these arguments")),
    };
    let alias = alias
        .as_ref()
        .map_or(function.clone(), |alias| alias.name.value.clone());
    let wrapped = format!("SELECT 1 FROM ({query}) AS {}", quoted(&alias));
    let mut query = template_query(&wrapped)?;
    let ast::Body::Select(select) = &mut query.body else {
        unreachable!("it is a SELECT");
    };
    let mut relation = select.from.remove(0).table;
    if let ast::TableFactor::Derived { query, .. } = &mut relation {
        let values: Vec<Expr> = values.into_iter().cloned().collect();
        fill_query(query, &values);
    }
    Ok(relation)
}

/// Puts the expressions of the statement where a query that this writes has
/// `visaldb_slot_0` and so on. They are not written as text and read again, so that they
/// keep the places of their parameters and the texts that name their columns.
fn fill_query(query: &mut ast::Query, slots: &[Expr]) {
    let ast::Body::Select(select) = &mut query.body else {
        return;
    };
    for item in &mut select.items {
        if let ast::SelectItem::Value { value, .. } = item {
            fill(value, slots);
        }
    }
    if let Some(filter) = &mut select.filter {
        fill(filter, slots);
    }
}

/// Like `fill_query`, for the kinds of expressions that those queries have.
fn fill(expression: &mut Expr, slots: &[Expr]) {
    match expression {
        Expr::Name(name) => {
            let slot = name.value.strip_prefix("visaldb_slot_");
            if let Some(slot) = slot.and_then(|slot| slot.parse::<usize>().ok()) {
                *expression = Expr::Nested(Box::new(slots[slot].clone()));
            }
        }
        Expr::Binary(left, _, right) => {
            fill(left, slots);
            fill(right, slots);
        }
        Expr::Unary(_, expr) | Expr::Nested(expr) | Expr::Cast(expr, _) => fill(expr, slots),
        Expr::Function(function) => {
            if let ast::Arguments::List(list) = &mut function.arguments {
                for argument in list {
                    if let ast::Argument::Value(value) = argument {
                        fill(value, slots);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Returns this integer, if it is one in the statement.
fn integer_literal(value: &Expr) -> Option<i32> {
    match value {
        Expr::Number(number) => number.parse().ok(),
        Expr::Unary(ast::Unary::Minus, expr) => integer_literal(expr).and_then(i32::checked_neg),
        Expr::Nested(inner) => integer_literal(inner),
        _ => None,
    }
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Parses a query that this writes for one in the statement. Its items have no texts, as
/// nothing of it was written in the statement.
fn template_query(sql: &str) -> Result<Box<ast::Query>> {
    let tokens = tokens(sql)?;
    let mut parser = Parser::new(sql, &tokens).without_texts();
    let query = parser.query()?;
    parser.end()?;
    Ok(Box::new(query))
}

/// Like `table_name`, but also for the tables of the catalog, such as `pg_catalog.pg_class`.
/// Those keep their schema in the name, and are called without it in the query.
fn catalog_table_name(name: ast::Path) -> Result<(String, Option<String>)> {
    if let [schema, table] = &name[..] {
        if schema.value.eq_ignore_ascii_case("pg_catalog") {
            return Ok((
                format!("pg_catalog.{}", table.value),
                Some(table.value.clone()),
            ));
        }
        if schema.value.eq_ignore_ascii_case("information_schema") {
            let full = format!("information_schema.{}", table.value.to_ascii_lowercase());
            if pg::catalog::table_name(&full).is_some() {
                return Ok((full, Some(table.value.clone())));
            }
        }
    }
    Ok((table_name(name)?, None))
}

fn copy_format(options: Vec<ast::CopyOption>) -> Result<Format> {
    use ast::CopyOption as Option;

    let mut is_csv = false;
    let (mut delimiter, mut null, mut quote, mut escape) = (None, None, None, None);
    let mut has_header = false;
    let byte = |name: &str, value: char| match u8::try_from(value) {
        Ok(byte) if byte.is_ascii() && !matches!(byte, b'\n' | b'\r') => Ok(Some(byte)),
        _ => Err(Error::Syntax(format!("{name} of COPY cannot be {value:?}"))),
    };
    for option in options {
        match option {
            Option::Format(name) if name.eq_ignore_ascii_case("text") => is_csv = false,
            Option::Format(name) if name.eq_ignore_ascii_case("csv") => is_csv = true,
            Option::Format(name) => return unsupported(format!("FORMAT {name} in COPY")),
            Option::Delimiter(value) => delimiter = byte("DELIMITER", value)?,
            Option::Null(value) => null = Some(value),
            Option::Header(value) => has_header = value,
            Option::Quote(value) => quote = byte("QUOTE", value)?,
            Option::Escape(value) => escape = byte("ESCAPE", value)?,
            Option::Encoding(name)
                if ["utf8", "utf-8"].contains(&name.to_ascii_lowercase().as_str()) => {}
            Option::Encoding(name) => return unsupported(format!("ENCODING '{name}' in COPY")),
            Option::Other(other) => return unsupported(format!("{other} in COPY")),
        }
    }
    if !is_csv && (quote.is_some() || escape.is_some()) {
        return Err(Error::Syntax(
            "QUOTE and ESCAPE of COPY need FORMAT csv".into(),
        ));
    }
    let quote = quote.unwrap_or(b'"');
    let format = Format {
        is_csv,
        delimiter: delimiter.unwrap_or(if is_csv { b',' } else { b'\t' }),
        null: null.unwrap_or_else(|| if is_csv { "" } else { "\\N" }.to_owned()),
        has_header,
        quote,
        escape: escape.unwrap_or(quote),
    };
    // As in PostgreSQL, those that could mean something else.
    let is_bad = match is_csv {
        true => format.delimiter == quote,
        false => {
            let delimiter = format.delimiter;
            delimiter.is_ascii_lowercase()
                || delimiter.is_ascii_digit()
                || matches!(delimiter, b'\\' | b'.')
        }
    };
    if is_bad
        || format
            .null
            .contains(['\n', '\r', char::from(format.delimiter)])
    {
        let reason = "this DELIMITER of COPY can also mean something else";
        return Err(Error::Syntax(reason.into()));
    }
    Ok(format)
}

fn foreign_key(key: ast::ForeignKey) -> Result<ForeignKeyDefinition> {
    let action = |action, when| match action {
        // RESTRICT should check before the end of the statement. This can only matter
        // if the same statement also changes the rows that need the changed one.
        None | Some(ast::Action::NoAction | ast::Action::Restrict) => Ok(OnDelete::NoAction),
        Some(ast::Action::Cascade) => Ok(OnDelete::Cascade),
        Some(ast::Action::SetNull) => Ok(OnDelete::SetNull),
        Some(ast::Action::SetDefault) => unsupported(format!("{when} SET DEFAULT")),
    };
    Ok(ForeignKeyDefinition {
        name: key.name.map(|name| name.value),
        columns: names(key.columns),
        parent: table_name(key.parent)?,
        parent_columns: names(key.parent_columns),
        on_delete: action(key.on_delete, "ON DELETE")?,
        on_update: action(key.on_update, "ON UPDATE")?,
    })
}

/// Returns whether an operator class of an index sorts texts byte by byte, as all indexes do
/// here. PostgreSQL needs them for LIKE when it sorts by language.
fn is_plain_order(class: &ast::Path) -> bool {
    let name = class.last().map(|name| name.value.to_ascii_lowercase());
    [
        "text_pattern_ops",
        "varchar_pattern_ops",
        "bpchar_pattern_ops",
    ]
    .contains(&name.unwrap_or_default().as_str())
}

/// The order of a column of an index.
fn column_order(column: &ast::IndexColumn) -> Result<Order> {
    if !column.class.as_ref().is_none_or(is_plain_order) {
        return unsupported("an index with other options for a column");
    }
    let order = match column.descending {
        false => Order::Ascending,
        true => Order::Descending,
    };
    // NULL is the smallest value.
    if (column.nulls_first).is_some_and(|first| first != (order == Order::Ascending)) {
        return unsupported("an index with NULL as the largest value");
    }
    Ok(order)
}

/// Like `single_name`, but it can be in the schema `public`, where PostgreSQL has everything
/// that is in no other one. We have no others.
fn table_name(mut name: ast::Path) -> Result<String> {
    if let [schema, _] = &name[..]
        && is_public(schema)
    {
        name.remove(0);
    }
    single_name(name)
}

fn is_public(schema: &Name) -> bool {
    schema.value.eq_ignore_ascii_case("public")
}

fn single_name(mut name: ast::Path) -> Result<String> {
    match (name.pop(), name.is_empty()) {
        (Some(only), true) => Ok(only.value),
        (last, _) => {
            name.extend(last);
            unsupported(format!("name {}", ast::shown(&name)))
        }
    }
}

/// The same as in PostgreSQL.
const MAX_LENGTH: u64 = 10_485_760;

/// A type that has a name and nothing else: no schema, no quotes, nothing in parentheses, and
/// it is no array.
fn bare_type(data_type: &ast::DataType) -> Option<&str> {
    let is_bare = data_type.is(&data_type.name) && data_type.schema.is_none();
    (is_bare && data_type.element.is_none()).then_some(data_type.name.as_str())
}

/// Returns the type of a column with numbers, if this is how PostgreSQL writes one.
fn serial_type(data_type: &ast::DataType) -> Option<Type> {
    match bare_type(data_type)? {
        "serial" => Some(Type::Int32),
        "bigserial" => Some(Type::Integer),
        "smallserial" => Some(Type::Int16),
        _ => None,
    }
}

/// LOCALTIMESTAMP. The local time is UTC.
fn local_now() -> Expression {
    Expression::Cast(Box::new(Expression::Now), Type::Timestamp, Size::Any)
}

/// CURRENT_DATE.
fn today() -> Expression {
    Expression::Cast(Box::new(Expression::Now), Type::Date, Size::Any)
}

/// The type of the elements of an array without a size, such as `int[]`.
fn array_element(data_type: &ast::DataType) -> Option<&ast::DataType> {
    data_type.element.as_deref().filter(|_| !data_type.has_size)
}

/// `'int'::regtype` is the OID of a type, and `'{int,int8}'::regtype[]` those of several, as
/// Drizzle writes them to find the columns of these types. Types do not change, so the OIDs
/// are known here.
fn type_oids(expr: &Expr, data_type: &ast::DataType) -> Option<Result<Value>> {
    let Expr::Text(text) = expr else {
        return None;
    };
    let is_regtype = |data_type: &ast::DataType| {
        data_type.name.eq_ignore_ascii_case("regtype")
            && data_type.modifiers.is_empty()
            && data_type.element.is_none()
    };
    let oid = |name: &str| match pg::types::oid_by_name(name) {
        Some(found) => Ok(found),
        None => Err(Error::InvalidQuery(format!(
            "type \"{name}\" does not exist"
        ))),
    };
    if is_regtype(data_type) {
        return Some(oid(text).map(|found| Value::Integer(found.into())));
    }
    if !array_element(data_type).is_some_and(is_regtype) {
        return None;
    }
    let Some(inside) = text
        .trim()
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return Some(Err(Error::InvalidQuery(format!(
            "malformed array literal: \"{text}\""
        ))));
    };
    let names = inside
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let oids: Result<Vec<_>> = names
        .map(|name| oid(name.trim_matches('"')).map(|found| found.to_string()))
        .collect();
    Some(oids.map(|oids| Value::Text(format!("{{{}}}", oids.join(",")))))
}

/// Returns the type in a CAST. PostgreSQL writes `bpchar` for CHAR of any length in dumps.
/// What a cast to a type of the catalog of PostgreSQL is.
enum CatalogType {
    /// `regclass`: from a name to an OID, or the other way.
    Relation,
    /// `regproc`: the name of a function. `regprocedure` also has its arguments.
    Procedure {
        has_arguments: bool,
    },
    Function(PgFunction),
    /// A type that is one of ours here, such as `oid` or `name`.
    Same(Type),
}

fn catalog_type(data_type: &ast::DataType) -> Option<CatalogType> {
    // Arrays are texts, as PostgreSQL writes them, such as `{1,2}`. That is what the catalog
    // has.
    if let Some(element) = array_element(data_type)
        && (catalog_type(element).is_some() || cast_type(element).is_ok())
    {
        return Some(CatalogType::Same(Type::Text));
    }
    let has_more = !data_type.modifiers.is_empty()
        || data_type.with_zone.is_some()
        || data_type.element.is_some()
        || !(data_type.schema.as_ref()).is_none_or(|schema| schema == "pg_catalog");
    if has_more {
        return None;
    }
    // `"char"` is a type of its own, unlike `char`.
    if data_type.quoted && data_type.name == "char" {
        return Some(CatalogType::Same(Type::Text));
    }
    // The names that are also types of columns are only these types when they cannot be
    // read as those: in quotes, or with the schema.
    let is_written_for_catalog = data_type.quoted || data_type.schema.is_some();
    Some(match data_type.name.to_ascii_lowercase().as_str() {
        "regclass" => CatalogType::Relation,
        "regproc" => CatalogType::Procedure {
            has_arguments: false,
        },
        "regprocedure" => CatalogType::Procedure {
            has_arguments: true,
        },
        "regtype" => CatalogType::Function(PgFunction::TypeName),
        "regnamespace" => CatalogType::Function(PgFunction::NamespaceName),
        "oid" | "xid" | "regrole" => CatalogType::Same(Type::Int32),
        "int4" if is_written_for_catalog => CatalogType::Same(Type::Int32),
        "int2" if is_written_for_catalog => CatalogType::Same(Type::Int16),
        "int8" if is_written_for_catalog => CatalogType::Same(Type::Integer),
        "bool" if is_written_for_catalog => CatalogType::Same(Type::Boolean),
        "text" | "varchar" if is_written_for_catalog => CatalogType::Same(Type::Text),
        "name" | "int2vector" | "oidvector" | "pg_node_tree" => CatalogType::Same(Type::Text),
        _ => return None,
    })
}

/// Returns the type in a CAST. PostgreSQL writes `bpchar` for CHAR of any length in dumps.
fn cast_type(data_type: &ast::DataType) -> Result<(Type, Size)> {
    match bare_type(data_type) {
        Some("bpchar") => Ok((Type::Character, Size::Any)),
        _ => column_type(data_type),
    }
}

/// Returns the type, and the most characters that a text can have.
fn column_type(data_type: &ast::DataType) -> Result<(Type, Size)> {
    fn no<T>(text: &str) -> Result<T> {
        unsupported(format!("type {text}"))
    }

    let text = &data_type.text;
    let no_type = || no(text);
    let is_named = !data_type.quoted && data_type.schema.is_none() && data_type.element.is_none();
    if !is_named {
        return no_type();
    }
    let name = data_type.name.as_str();
    let modifiers = &data_type.modifiers[..];
    let with_zone = match (name, data_type.with_zone) {
        ("timestamp", with_zone) => with_zone == Some(true),
        ("timestamptz", None) => true,
        (_, None) => false,
        (_, Some(_)) => return no_type(),
    };
    // Reals always have 64 bits.
    let column_type = match name {
        "char" | "character" | "varchar" | "char varying" | "character varying" => {
            let column_type = match name {
                "char" | "character" => Type::Character,
                _ => Type::Text,
            };
            let length = match modifiers {
                [] if column_type == Type::Text => return Ok((Type::Text, Size::Any)),
                // As the SQL standard says.
                [] => return Ok((Type::Character, Size::Characters(1))),
                [length] => length.parse::<u64>().or_else(|_| no(text))?,
                _ => return no_type(),
            };
            if !(1..=MAX_LENGTH).contains(&length) {
                let reason = format!("the length of {text} must be from 1 to {MAX_LENGTH}");
                return Err(Error::InvalidTable(reason));
            }
            return Ok((column_type, Size::Characters(length as u32)));
        }
        "decimal" | "numeric" | "dec" => {
            let number = |digits: &String| {
                let digits: String = digits.split_whitespace().collect();
                digits.parse::<i64>().or_else(|_| no(text))
            };
            let (precision, scale) = match modifiers {
                // As in PostgreSQL, each number keeps its own digits after the point.
                [] => return Ok((Type::Decimal, Size::Any)),
                [precision] => (number(precision)?, 0),
                [precision, scale] => (number(precision)?, number(scale)?),
                _ => return no_type(),
            };
            if scale < 0 {
                return unsupported(format!("{text}, with a negative scale"));
            }
            if !(1..=MAX_DIGITS.into()).contains(&precision) || !(0..=precision).contains(&scale) {
                let reason = format!(
                    "{text} must have from 1 to {MAX_DIGITS} digits, and no more of them \
                     after the point"
                );
                return Err(Error::InvalidTable(reason));
            }
            let (precision, scale) = (precision as u8, scale as u8);
            return Ok((Type::Decimal, Size::Digits { precision, scale }));
        }
        // Times have 6 digits after the second, unless the type says fewer.
        "timestamp" | "timestamptz" => {
            let column_type = match with_zone {
                true => Type::Instant,
                false => Type::Timestamp,
            };
            let digits = match modifiers {
                [] => None,
                [digits] => Some(digits.parse::<u8>().or_else(|_| no(text))?),
                _ => return no_type(),
            };
            return match digits {
                Some(digits @ 0..6) => Ok((column_type, Size::Fraction(digits))),
                None | Some(6) => Ok((column_type, Size::Any)),
                Some(_) => no_type(),
            };
        }
        _ if !modifiers.is_empty() => return no_type(),
        "bool" | "boolean" => Type::Boolean,
        "int" | "integer" | "int4" => Type::Int32,
        "bigint" | "int8" => Type::Integer,
        "smallint" | "int2" => Type::Int16,
        "real" | "float" | "double" | "double precision" | "float4" | "float8" => Type::Real,
        "text" => Type::Text,
        "blob" | "bytea" => Type::Blob,
        "date" => Type::Date,
        "uuid" => Type::Uuid,
        "json" => Type::Json,
        "jsonb" => Type::Jsonb,
        _ => return no_type(),
    };
    Ok((column_type, Size::Any))
}

/// Numbers with a point are decimal numbers here, so that no digit is lost. Only `bind`
/// knows whether they become reals.
fn number(digits: &str) -> Result<Value> {
    if digits.contains('.')
        && !digits.contains(['e', 'E'])
        && let Some(value) = Decimal::parse_exact(digits)
        // A real can be -0.0, but a decimal number cannot.
        && !(value.digits() == 0 && digits.starts_with('-'))
    {
        return Ok(Value::Decimal(value));
    }
    let is_real = digits.contains(['.', 'e', 'E']);
    let value = if is_real {
        let value = digits.parse().ok().filter(|value: &f64| value.is_finite());
        value.map(Value::Real)
    } else {
        // As in PostgreSQL, one that is too large is a decimal number.
        let integer = digits.parse().ok().map(Value::Integer);
        integer.or_else(|| Decimal::parse_exact(digits).map(Value::Decimal))
    };
    value.ok_or_else(|| Error::Syntax(format!("number {digits} is too large")))
}

fn decode_hex(digits: &str) -> Result<Vec<u8>> {
    let pairs = digits.as_bytes().chunks(2).map(|pair| {
        let [high, low] = pair else { return None };
        let digit = |byte: &u8| char::from(*byte).to_digit(16);
        Some((digit(high)? * 16 + digit(low)?) as u8)
    });
    let bytes = pairs.collect::<Option<_>>();
    bytes.ok_or_else(|| Error::Syntax(format!("invalid blob X'{digits}'")))
}

/// Whether this is `$1` or `$1::int[]`, also in brackets: an array that a client sends.
fn is_array_parameter(mut expression: &Expr) -> bool {
    while let Expr::Nested(inner) = expression {
        expression = inner;
    }
    // The same as where `$1::int[]` becomes an array, so that no other cast gets here.
    if let Expr::Cast(expr, data_type) = expression
        && data_type.element.is_some()
    {
        expression = expr;
    }
    matches!(expression, Expr::Parameter(_))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(sql: &str) -> String {
        match parse(sql) {
            Ok(parsed) => panic!("{sql} became {:?}", parsed.statement),
            Err(error) => error.to_string(),
        }
    }

    fn filter(condition: &str) -> Expression {
        let Parsed { statement, .. } = parse(&format!("SELECT 1 WHERE {condition}")).unwrap();
        match statement {
            Statement::Select(select) => select.filter.unwrap(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn unknown_parts_are_never_ignored() {
        for sql in [
            "SELECT a FROM t ORDER BY a COLLATE nocase",
            "SELECT a FROM t ORDER BY a USING <",
            "SELECT a FROM t LIMIT 1 BY a",
            "SELECT a FROM t LIMIT ALL BY a",
            "SELECT a FROM t FETCH FIRST 1 ROW ONLY",
            "INSERT INTO t VALUES (1) ORDER BY 1",
            "SELECT a FROM t GROUP BY a WITH ROLLUP",
            "SELECT a FROM t GROUP BY ROLLUP (a)",
            "SELECT a FROM t GROUP BY GROUPING SETS (a)",
            "SELECT count() FROM t",
            "SELECT count(DISTINCT *) FROM t",
            "SELECT count(t.*) FROM t",
            "SELECT count(a, b) FROM t",
            "SELECT sum(*) FROM t",
            "SELECT max(a, b) FROM t",
            "SELECT max(a ORDER BY b LIMIT 1) FROM t",
            "SELECT count(*) FILTER (WHERE a > 1) FROM t",
            "SELECT count(*) OVER () FROM t",
            "SELECT main.count(*) FROM t",
            "SELECT soundex(a) FROM t",
            "SELECT a FROM t RIGHT JOIN u ON t.a = u.a",
            "SELECT a FROM t FULL JOIN u ON t.a = u.a",
            "SELECT a FROM t NATURAL JOIN u",
            "SELECT a FROM t JOIN u USING (a) AS j",
            "SELECT a FROM t JOIN (u JOIN v ON true) USING (a)",
            "SELECT a FROM t LEFT JOIN u",
            "SELECT a FROM main.t",
            "SELECT a FROM t AS x (b)",
            "SELECT a FROM t INDEXED BY i",
            "SELECT a FROM t FOR UPDATE NOWAIT",
            "SELECT a FROM t FOR UPDATE SKIP LOCKED",
            "SELECT a FROM t FOR UPDATE OF t",
            "SELECT main.t.* FROM t",
            "SELECT a FROM t UNION BY NAME SELECT 1",
            "WITH RECURSIVE x AS (SELECT 1) SELECT a FROM x",
            "VALUES (1)",
            "SELECT a WHERE a SIMILAR TO 'x'",
            "SELECT a WHERE a <=> 'x'",
            "SELECT a WHERE a LIKE 'x' ESCAPE b",
            "SELECT TRY_CAST(a AS INT)",
            "SELECT a WHERE a IN t",
            "SELECT a WHERE a = ANY (SELECT 1)",
            "CREATE TABLE t (a INT PRIMARY KEY DEFAULT (SELECT 1))",
            "SELECT CAST(a AS DECIMAL(5, -1))",
            "CREATE TABLE t (a NUMERIC(5, -1))",
            "SELECT COALESCE(DISTINCT a)",
            "SELECT a COLLATE nocase",
            "INSERT OR REPLACE INTO t VALUES (1)",
            "REPLACE INTO t VALUES (1)",
            "INSERT INTO t DEFAULT VALUES",
            "INSERT OR IGNORE INTO t VALUES (1)",
            "INSERT INTO t VALUES (1) ON DUPLICATE KEY UPDATE a = 1",
            "INSERT INTO t VALUES (1) LIMIT 1",
            "INSERT INTO t AS x VALUES (1)",
            "CREATE TEMPORARY TABLE t (a INT)",
            "CREATE TABLE t AS SELECT 1",
            "CREATE TABLE t (a INT) STRICT",
            "CREATE TABLE t (a INT) WITHOUT ROWID",
            "CREATE TABLE t (a INT GENERATED ALWAYS AS (b + 1) STORED)",
            "CREATE TABLE t (a INT GENERATED ALWAYS AS IDENTITY (START WITH 5))",
            "CREATE TABLE t (a INT PRIMARY KEY ON CONFLICT IGNORE)",
            "CREATE TABLE t (a INT CHECK (a > 1) NOT ENFORCED)",
            "CREATE TABLE t (a INT CHECK (a > ?))",
            "ALTER TABLE t ADD CHECK (a > (SELECT 1))",
            "ALTER TABLE t ADD CHECK (a > 1) NOT VALID",
            "SELECT a WHERE a < ANY (ARRAY[1])",
            "SELECT ARRAY[1]",
            "CREATE TABLE t (a INT REFERENCES u (a) ON UPDATE SET DEFAULT)",
            "CREATE TABLE t (a INT UNIQUE DEFERRABLE)",
            "CREATE TABLE t (a INT, FOREIGN KEY (a) REFERENCES u (a) MATCH FULL)",
            "CREATE TABLE t (a INT, FOREIGN KEY (a) REFERENCES u (a) ON DELETE SET DEFAULT)",
            "CREATE TABLE t (a INT, FOREIGN KEY (a) REFERENCES u (a) MATCH FULL)",
            "DROP INDEX i CASCADE",
            "CREATE TABLE t (a INT, PRIMARY KEY (a DESC))",
            "CREATE TABLE t (a TEXT COLLATE nocase)",
            "CREATE TABLE t (a VARCHAR(10 OCTETS))",
            "CREATE TABLE t (a CHAR(10 OCTETS))",
            "CREATE TABLE t (a TIME)",
            "CREATE INDEX i ON t (a) WHERE a > ?",
            "CREATE INDEX i ON t (a) WHERE a IN (SELECT 1)",
            "CREATE INDEX i ON t (a DESC NULLS FIRST)",
            "CREATE INDEX i ON t (a NULLS LAST)",
            "CREATE TABLE t (a INT PRIMARY KEY, b INT, UNIQUE (b DESC))",
            "CREATE INDEX i ON t (a + 1)",
            "DROP VIEW t CASCADE",
            "CREATE VIEW v AS SELECT ?",
            "CREATE TEMP VIEW v AS SELECT 1",
            "SELECT 1 FROM t LEFT JOIN (u JOIN v) ON 1 = 1",
            "DROP TABLE s.t",
            "DROP TEMPORARY TABLE t",
            "EXPLAIN ANALYZE SELECT 1",
            "EXPLAIN INSERT INTO t VALUES (1)",
            "UPDATE t SET (a, b) = (1, 2)",
            "UPDATE t SET t.a = 1",
            "UPDATE t SET a = 1 FROM u",
            "UPDATE t JOIN u ON t.a = u.a SET a = 1",
            "UPDATE OR IGNORE t SET a = 1",
            "UPDATE t SET a = 1 ORDER BY a",
            "UPDATE t SET a = 1 LIMIT 1",
            "DELETE FROM t ORDER BY a",
            "DELETE FROM t LIMIT 1",
            "DELETE FROM t USING u",
            "DELETE FROM t, u",
            "DELETE FROM t JOIN u ON t.a = u.a",
            "DELETE t FROM t",
            "BEGIN IMMEDIATE",
            "BEGIN READ ONLY",
            "START TRANSACTION READ ONLY",
            "COMMIT AND CHAIN",
            "ROLLBACK AND CHAIN",
        ] {
            let error = error(sql);
            let is_rejected = ["not supported", "invalid SQL"]
                .iter()
                .any(|start| error.starts_with(start));
            assert!(is_rejected, "{sql}: {error}");
        }
        assert_eq!(
            error("SELECT soundex(a) FROM t"),
            "not supported: function soundex"
        );
    }

    #[test]
    fn errors_say_what_is_not_supported() {
        for (sql, expected) in [
            ("drop schema t", "DROP SCHEMA"),
            ("SELECT soundex(a)", "function soundex"),
            ("SELECT a <=> 'x'", "operator <=>"),
            (
                "CREATE TABLE t (a INT COLLATE x)",
                "the option COLLATE of column \"a\"",
            ),
            ("CREATE TABLE t (a TIME)", "type TIME"),
        ] {
            assert_eq!(error(sql), format!("not supported: {expected}"));
        }
    }

    #[test]
    fn invalid_text_is_an_error() {
        for sql in [
            "",
            "SELEC 1",
            "SELECT id FROM t LIMIT 1, 2",
            "SELECT 1; SELECT 2",
            "SELECT 'a",
            "SELECT X'1'",
            "SELECT X'zz'",
            "SELECT 1e999",
            "SELECT 1e999",
            "SELECT ?, ?1",
            "SELECT ?0",
            "SELECT $x",
            "CREATE TABLE t (a INT PRIMARY KEY, b INT PRIMARY KEY)",
            "CREATE TABLE t (a INT PRIMARY KEY, PRIMARY KEY (a))",
        ] {
            error(sql);
        }
    }

    #[test]
    fn operators_bind_as_expected() {
        assert_eq!(
            filter("a = 1 OR b = 2 AND c = 3"),
            filter("a = 1 OR (b = 2 AND c = 3)")
        );
        assert_eq!(filter("NOT a = 1 AND b"), filter("(NOT (a = 1)) AND b"));
        assert_eq!(
            filter("a + 2 * 3 - 4 < 5"),
            filter("((a + (2 * 3)) - 4) < 5")
        );
        assert_eq!(filter("a NOT IN (1, 2)"), filter("NOT (a IN (1, 2))"));
        assert_eq!(filter("a IS NOT NULL"), filter("NOT (a IS NULL)"));
        assert_ne!(filter("1 - 2 - 3 = 0"), filter("1 - (2 - 3) = 0"));
        let smallest = Expression::Constant(Value::Integer(i64::MIN));
        assert_eq!(filter("-9223372036854775808"), smallest);
    }

    #[test]
    fn a_column_is_named_by_its_own_text() {
        for (sql, expected) in [
            ("SELECT DISTINCT ON (dev) dev FROM s", "dev"),
            ("SELECT DISTINCT a FROM s", "a"),
            ("SELECT 1 IS DISTINCT FROM NULL", "1 is distinct from null"),
            ("SELECT A  +\n /* two */ B FROM s", "a + b"),
            ("SELECT a != 'it''s' FROM s", "a <> 'it's'"),
            ("SELECT \"A\".b FROM s", "\"A\".b"),
        ] {
            let Statement::Select(select) = parse(sql).unwrap().statement else {
                panic!("{sql}");
            };
            let [SelectItem::Expression { name, .. }] = &select.items[..] else {
                panic!("{sql}");
            };
            assert_eq!(name, expected, "{sql}");
        }
    }

    #[test]
    fn parameters_are_counted_in_the_order_of_the_text() {
        let sql = "SELECT ?, a FROM t WHERE a BETWEEN ? AND ? OR a IN (?)";
        let numbered = "SELECT ?1, a FROM t WHERE a BETWEEN ?2 AND ?3 OR a IN ($4)";
        let parsed = |sql| match parse(sql).unwrap() {
            Parsed {
                statement: Statement::Select(select),
                parameters,
                ..
            } => (select.filter, parameters),
            other => panic!("{other:?}"),
        };
        assert_eq!(parsed(sql), parsed(numbered));
        assert_eq!(parsed(sql).1, 4);
        assert_eq!(parse("INSERT INTO t VALUES (?2)").unwrap().parameters, 2);

        let limits = |sql| match parse(sql).unwrap() {
            Parsed {
                statement: Statement::Select(select),
                parameters: 2,
                ..
            } => (select.limit.unwrap(), select.offset.unwrap()),
            other => panic!("{other:?}"),
        };
        let parameters = |a, b| (Expression::Parameter(a), Expression::Parameter(b));
        for (sql, expected) in [
            ("SELECT 1 LIMIT ? OFFSET ?", parameters(0, 1)),
            ("SELECT 1 FROM t OFFSET ? LIMIT ?", parameters(1, 0)),
        ] {
            assert_eq!(limits(sql), expected, "{sql}");
        }
    }

    #[test]
    fn long_and_deep_statements_do_not_overflow_the_stack() {
        let rows = vec!["(1, 'a')"; 100_000].join(", ");
        let Parsed { statement, .. } = parse(&format!("INSERT INTO t VALUES {rows}")).unwrap();
        assert!(
            matches!(statement, Statement::Insert(Insert { source: InsertSource::Values(rows), .. }) if rows.len() == 100_000)
        );
        let Expression::Or(all) = filter(&vec!["a = 1"; 900].join(" OR ")) else {
            panic!("expected a list");
        };
        assert_eq!(all.len(), 900);

        for (start, middle, end) in [
            ("1", " + 1", ""),
            ("a", " OR a", ""),
            ("a", " IS NULL", ""),
            ("a", " IN (1, 2) OR a", ""),
            ("a", " IN (1)", ""),
            ("a", " BETWEEN 1 AND 2", ""),
            ("a", " BETWEEN 1 AND 2 + 1", ""),
            ("a", " LIKE a", ""),
            ("a", " = a IS NULL", ""),
            ("a", " COLLATE b", ""),
            ("a", "::int", ""),
            ("a", "[1]", ""),
            ("", "CASE WHEN ", "1"),
            ("", "f(", "1"),
            ("", "(SELECT ", "1"),
            ("", "(", "1"),
            ("", "- ", "1"),
            ("", "NOT ", "a"),
            ("1", " UNION SELECT 1", ""),
        ] {
            for count in [40, 95, 500, 1_900, 20_000] {
                let sql = format!("SELECT {start}{}{end}", middle.repeat(count));
                let _ = parse(&sql); // Only must not crash.
                let expression = &sql["SELECT ".len()..];
                for statement in [
                    format!("UPDATE t SET a = {expression}"),
                    format!("DELETE FROM t WHERE {expression}"),
                    format!("INSERT INTO t VALUES ({expression})"),
                    format!("SELECT a FROM (SELECT {expression})"),
                    format!("CREATE INDEX i ON t ({expression})"),
                    format!("CREATE TABLE t (a INT DEFAULT {expression})"),
                    format!("CREATE TABLE t (a INT CHECK ({expression}))"),
                    format!("CREATE TABLE t (a INT, CHECK ({expression}))"),
                ] {
                    let _ = parse(&statement);
                }
            }
        }
    }
}
