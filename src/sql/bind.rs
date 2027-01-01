//! Finds the columns that a statement refers to, and checks all types.

use std::{cell::RefCell, sync::Arc};

use super::{
    expression::{Case, Expression, List, can_cast, has_literals, read_literal},
    group::Aggregate,
    pg::{
        Session,
        catalog::Snapshot,
        functions::{CatalogRef, PgFunction},
    },
    plan::{Applied, Relation},
    plpgsql::Variables,
    prepared::Known,
    scalar::ScalarFunction,
    search::SearchFunction,
    size::Sizes,
    syntax::{self, Comparison, Function, MAX_DEPTH, SelectItem, SizeFunction},
    text::{Argument, TextFunction},
};
use crate::{
    Error, Result,
    relational::{Column, Date, Decimal, Size, Table, Timestamp, Type, Uuid, Value, queue},
};

/// What an expression can refer to.
pub struct Scope<'a> {
    pub tables: &'a [ScopeTable<'a>],
    pub parameters: Parameters<'a>,
    /// The aggregates that were found, if they are allowed. In an expression, they are
    /// columns after those of the table, until `of_group` puts them in their place.
    pub aggregates: Option<&'a RefCell<Vec<Aggregate>>>,
    /// The subqueries that have to run for each row, if they are allowed.
    pub applied: Option<&'a RefCell<Vec<Applied>>>,
    /// A number such as 1.10 is a decimal number, and not a real.
    pub is_exact: bool,
}

/// What is known about the parameters.
#[derive(Clone, Copy)]
pub enum Parameters<'a> {
    Values(Inputs<'a>),
    /// Before there are values: the types, as far as they are known. Binding adds those
    /// that it finds out, such as that of the column that a parameter is compared with.
    Types {
        parameters: &'a RefCell<Vec<Option<Type>>>,
        subqueries: &'a [SubqueryInfo],
        /// For a subquery.
        outside: Option<Outside<'a>>,
        variables: Option<&'a Variables<'a>>,
    },
}

impl Parameters<'_> {
    fn variables(&self) -> Option<&Variables<'_>> {
        match self {
            Parameters::Values(inputs) => inputs.variables,
            Parameters::Types { variables, .. } => *variables,
        }
    }

    /// Returns the same for a view, which knows no variables.
    pub fn without_variables(mut self) -> Self {
        match &mut self {
            Parameters::Values(inputs) => inputs.variables = None,
            Parameters::Types { variables, .. } => *variables = None,
        }
        self
    }
}

/// The values that a statement gets before it is planned.
#[derive(Clone, Copy, Default)]
pub struct Inputs<'a> {
    pub parameters: &'a [Value],
    /// What each subquery found.
    pub subqueries: &'a [Found],
    /// What is needed to run subqueries later.
    pub context: Option<&'a Context<'a>>,
    /// In a subquery, the columns of the queries around it.
    pub outer: &'a [OuterColumn],
    /// Their values, or `None` to plan for all values at once.
    pub values: Option<&'a [Value]>,
    /// The time when the transaction started.
    pub now: Timestamp,
    /// Those of the function that runs the statement.
    pub variables: Option<&'a Variables<'a>>,
}

impl Inputs<'_> {
    /// Returns a column of the queries around this one.
    fn outer_column(&self, table: Option<&str>, name: &str) -> Option<Typed> {
        let position = (self.outer.iter()).position(|column| column.is_called(table, name))?;
        let expression = match self.values {
            Some(values) => Expression::Constant(values[position].clone()),
            None => Expression::Outer(position),
        };
        Some((expression, self.outer[position].column_type))
    }

    /// Returns the value of a column that a subquery of this one uses, but that is from
    /// further out.
    pub fn outer_value(&self, column: &OuterColumn) -> Result<Value> {
        let position = self.outer.iter().position(|own| own.is_called_like(column));
        let value = position.zip(self.values).map(|(own, values)| &values[own]);
        value
            .cloned()
            .ok_or_else(|| Error::ColumnNotFound(column.name.clone()))
    }
}

/// All about the subqueries of a statement.
pub struct Context<'a> {
    pub known: &'a Known,
    /// If the statement uses a function for sizes.
    pub sizes: Option<&'a Sizes>,
    pub subqueries: &'a [syntax::Subquery],
    pub infos: &'a [SubqueryInfo],
    /// If the statement reads the catalog.
    pub catalog: Option<&'a Arc<Snapshot>>,
    pub session: &'a Session,
}

/// What binding a subquery found out.
pub struct SubqueryInfo {
    pub value_type: Option<Type>,
    /// The columns of the queries around it that it uses, also for others inside of it.
    /// Without any, it has to run only once.
    pub outer: Vec<OuterColumn>,
    /// The columns of a query in FROM.
    pub columns: Vec<ResultColumn>,
    /// This query in FROM becomes a part of the one around it.
    pub is_inline: bool,
}

#[derive(Clone)]
pub struct OuterColumn {
    /// As in the statement.
    table: Option<String>,
    name: String,
    /// Which query it belongs to: 0 is the one directly around the subquery.
    pub level: usize,
    /// The positions of the table in that query, and of the column in the table.
    position: (usize, usize),
    column_type: Option<Type>,
}

impl OuterColumn {
    /// Returns a value that the column could have.
    pub fn example(&self) -> Value {
        match self.column_type {
            None => Value::Null,
            Some(Type::Boolean) => Value::Boolean(true),
            Some(Type::Integer | Type::Int32 | Type::Int16) => Value::Integer(0),
            Some(Type::Real) => Value::Real(0.0),
            Some(Type::Decimal) => Value::Decimal(Decimal::new(0, 0)),
            Some(Type::Text | Type::Character) => Value::Text(String::new()),
            Some(Type::Blob) => Value::Blob(Vec::new()),
            Some(Type::Timestamp) => Value::Timestamp(Timestamp::default()),
            Some(Type::Date) => Value::Date(Date::default()),
            Some(Type::Uuid) => Value::Uuid(Uuid::default()),
            // No calculation with these can fail for another value than NULL.
            Some(Type::Json | Type::Jsonb) => Value::Null,
            Some(Type::Instant) => Value::Instant(Timestamp::default()),
        }
    }

    /// Returns it as a column of a query in FROM.
    pub fn as_result(&self) -> ResultColumn {
        ResultColumn {
            name: self.name.clone(),
            value_type: self.column_type,
        }
    }

    pub fn is_called_like(&self, other: &Self) -> bool {
        self.is_called(other.table.as_deref(), &other.name)
    }

    fn is_called(&self, table: Option<&str>, name: &str) -> bool {
        let is_same_table = match (&self.table, table) {
            (Some(own), Some(table)) => own.eq_ignore_ascii_case(table),
            (own, table) => own.is_none() && table.is_none(),
        };
        is_same_table && self.name.eq_ignore_ascii_case(name)
    }
}

/// The queries around a subquery.
#[derive(Clone, Copy)]
pub struct Outside<'a> {
    /// Their tables. The query directly around it is the first.
    pub around: &'a [Vec<ScopeTable<'a>>],
    /// The columns that were found there.
    pub used: &'a RefCell<Vec<OuterColumn>>,
}

#[derive(Clone)]
pub struct Found {
    pub value_type: Option<Type>,
    pub result: FoundResult,
}

#[derive(Clone)]
pub enum FoundResult {
    Value(Value),
    List(Arc<List>),
    /// The result of a query in FROM.
    Rows(Relation),
    /// It became a part of the query around it.
    Inline,
    /// It depends on the row of the query around it.
    ForEachRow,
}

#[derive(Clone, Copy)]
pub struct ScopeTable<'a> {
    /// How it is called in the statement.
    pub name: &'a str,
    /// Where its columns start in a row that has those of all tables, and how many it has
    /// there.
    pub start: usize,
    pub width: usize,
    pub columns: ScopeColumns<'a>,
    /// Columns of JOIN ... USING, which are equal to those of the tables before: a name
    /// without its table finds those.
    pub merged: &'a [String],
}

#[derive(Clone, Copy)]
pub enum ScopeColumns<'a> {
    Table(&'a Table),
    /// A query that has run before.
    Rows(&'a [ResultColumn]),
    /// A query that is a part of this one. These calculate its columns from the row of all
    /// tables.
    Inline(&'a [Output]),
}

/// A column of a query in FROM.
#[derive(Clone)]
pub struct ResultColumn {
    pub name: String,
    pub value_type: Option<Type>,
}

impl<'a> ScopeTable<'a> {
    /// Returns the table, if it is not a query.
    pub fn table(&self) -> Option<&'a Table> {
        match self.columns {
            ScopeColumns::Table(table) => Some(table),
            _ => None,
        }
    }

    /// Returns the names of all columns that a user can see.
    fn names(&self) -> Vec<&'a str> {
        match self.columns {
            ScopeColumns::Table(table) => {
                let columns = table.visible_columns().iter();
                columns.map(|column| column.name.as_str()).collect()
            }
            ScopeColumns::Rows(columns) => columns.iter().map(|each| each.name.as_str()).collect(),
            ScopeColumns::Inline(outputs) => {
                outputs.iter().map(|each| each.name.as_str()).collect()
            }
        }
    }

    fn column(&self, position: usize) -> Typed {
        let column = Expression::Column(self.start + position);
        match self.columns {
            ScopeColumns::Table(table) => (column, Some(table.columns[position].column_type)),
            ScopeColumns::Rows(columns) => (column, columns[position].value_type),
            ScopeColumns::Inline(outputs) => {
                let output = &outputs[position];
                (output.expression.clone(), output.value_type)
            }
        }
    }

    /// Returns the position of a column by its name.
    pub(crate) fn find(&self, name: &str) -> Result<Option<usize>> {
        if let ScopeColumns::Table(table) = self.columns {
            return Ok(table
                .columns
                .iter()
                .position(|column| column.is_called(name)));
        }
        let names = self.names().into_iter().enumerate();
        let mut found = names.filter(|(_, each)| each.eq_ignore_ascii_case(name));
        let first = found.next();
        match found.next() {
            Some(_) => invalid(&format!("there are two columns called {name}")),
            None => Ok(first.map(|(position, _)| position)),
        }
    }
}

/// Returns the type for two types of which values are put together, if there is one.
pub fn common_type(one: Type, other: Type) -> Option<Type> {
    use Type::{Character, Date, Decimal, Instant, Int32, Integer, Real, Text, Timestamp};

    match (one, other) {
        _ if one == other => Some(one),
        _ if one.is_integer() && other.is_integer() => {
            let has = |wanted| one == wanted || other == wanted;
            // The larger one.
            Some(if has(Integer) { Integer } else { Int32 })
        }
        (Real | Decimal, _) if other.is_integer() => Some(one),
        (_, Real | Decimal) if one.is_integer() => Some(other),
        (Real, Decimal) | (Decimal, Real) => Some(Real),
        (Text, Character) | (Character, Text) => Some(Text),
        (Timestamp, Date) | (Date, Timestamp) => Some(Timestamp),
        (Instant, Timestamp | Date) | (Timestamp | Date, Instant) => Some(Instant),
        _ => None,
    }
}

/// An expression with its type. `None` means that it is always NULL, which fits
/// every type.
type Typed = (Expression, Option<Type>);

/// A column of the result.
pub struct Output {
    pub name: String,
    pub is_alias: bool,
    pub expression: Expression,
    /// `None` if it is always NULL.
    pub value_type: Option<Type>,
}

impl Scope<'_> {
    /// Returns the number of columns of all tables.
    fn width(&self) -> usize {
        let last = self.tables.last();
        last.map_or(0, |last| last.start + last.width)
    }

    /// Returns the name of a column.
    fn name_of(&self, expression: &Expression) -> String {
        for table in self.tables {
            for (position, name) in table.names().into_iter().enumerate() {
                if table.column(position).0 == *expression {
                    return match self.tables.len() > 1 {
                        true => format!("{}.{name}", table.name),
                        false => name.to_owned(),
                    };
                }
            }
        }
        String::new()
    }

    pub fn condition(&self, expression: &syntax::Expression) -> Result<Expression> {
        let (bound, found) = self.bind(expression, 0)?;
        self.learn(expression, Some(Type::Boolean));
        expect(found, Type::Boolean, "a condition")?;
        Ok(bound)
    }

    /// Also returns the type, if it is not only NULL.
    pub fn typed(&self, expression: &syntax::Expression) -> Result<(Expression, Option<Type>)> {
        self.bind(expression, 0)
    }

    pub fn expression(&self, expression: &syntax::Expression) -> Result<Expression> {
        Ok(self.bind(expression, 0)?.0)
    }

    /// Binds the new value for a column of the table.
    pub fn assigned(&self, expression: &syntax::Expression, column: &Column) -> Result<Expression> {
        let scope = self.exact_for(Some(column.column_type));
        let mut bound = scope.bind(expression, 0)?;
        if has_literals(column.column_type) && is_literal(expression) {
            as_literal(&mut bound, column.column_type)?;
        }
        let (bound, found) = bound;
        self.learn(expression, Some(column.column_type));
        expect_type_of(column, found)?;
        Ok(bound)
    }

    pub fn outputs(&self, items: &[SelectItem]) -> Result<Vec<Output>> {
        let mut outputs = Vec::new();
        let mut row_numbers = 0;
        for item in items {
            match item {
                SelectItem::Expression {
                    expression: syntax::Expression::RowNumber { .. },
                    name,
                    has_alias,
                } => {
                    outputs.push(Output {
                        name: name.clone(),
                        is_alias: *has_alias,
                        expression: Expression::RowNumber(row_numbers),
                        value_type: Some(Type::Integer),
                    });
                    row_numbers += 1;
                }
                SelectItem::All if self.tables.is_empty() => {
                    return invalid("SELECT * needs a table");
                }
                // PostgreSQL has the columns of USING first, once.
                SelectItem::All if self.tables.iter().any(|table| !table.merged.is_empty()) => {
                    return Err(Error::Unsupported("SELECT * with JOIN ... USING".into()));
                }
                SelectItem::All => {
                    outputs.extend(self.tables.iter().flat_map(all_columns));
                }
                SelectItem::AllOf(name) => {
                    let mut tables = self.tables.iter();
                    let table = tables.find(|table| table.name.eq_ignore_ascii_case(name));
                    let variables = self.parameters.variables().filter(|_| table.is_none());
                    if let Some(fields) =
                        variables.map(|all| all.fields(name)).transpose()?.flatten()
                    {
                        outputs.extend(fields.into_iter().map(|(name, value, value_type)| {
                            Output {
                                name,
                                is_alias: false,
                                expression: Expression::Constant(value),
                                value_type,
                            }
                        }));
                        continue;
                    }
                    let table = table.ok_or_else(|| Error::TableNotFound(name.clone()))?;
                    outputs.extend(all_columns(table));
                }
                SelectItem::Expression {
                    expression,
                    name,
                    has_alias,
                } => {
                    let mut name = name.clone();
                    if let (
                        syntax::Expression::Column {
                            table,
                            name: column,
                        },
                        false,
                    ) = (expression, has_alias)
                    {
                        // As in the definition, with upper and lower case.
                        let found = find_column(self.tables, table.as_deref(), column)?;
                        let found = found.map(|(table, column)| self.tables[table].names()[column]);
                        name = found.unwrap_or(column).to_owned();
                    }
                    let (expression, value_type) = self.bind(expression, 0)?;
                    outputs.push(Output {
                        name,
                        is_alias: *has_alias,
                        expression,
                        value_type,
                    });
                }
            }
        }
        Ok(outputs)
    }

    /// Binds a term of ORDER BY, which can also be the number or the alias of a column of
    /// the result.
    pub fn order_term(
        &self,
        expression: &syntax::Expression,
        outputs: &[Output],
    ) -> Result<Expression> {
        let output = match by_number(expression, outputs, "ORDER BY")? {
            Some(output) => Some(output),
            None => by_alias(expression, outputs),
        };
        let (term, found) = match output {
            Some(output) => output,
            None => self.bind(expression, 0)?,
        };
        expect_sortable(found, "ORDER BY")?;
        Ok(term)
    }

    /// Binds a term of GROUP BY. Like `order_term`, but here a column of the table comes
    /// before an alias with the same name.
    pub fn group_key(
        &self,
        expression: &syntax::Expression,
        outputs: &[Output],
    ) -> Result<Expression> {
        let (key, found) = match by_number(expression, outputs, "GROUP BY")? {
            Some(output) => output,
            None => match by_alias(expression, outputs) {
                Some(output) if !self.has_own(expression) => output,
                _ => self.bind(expression, 0)?,
            },
        };
        expect_sortable(found, "GROUP BY")?;
        if key.has_row_number() {
            return invalid("GROUP BY cannot use row_number()");
        }
        let mut used = vec![false; self.width() + self.aggregate_count()];
        key.find_columns(&mut used);
        match used[self.width()..].contains(&true) {
            true => invalid("GROUP BY cannot use COUNT, SUM and so on"),
            false => Ok(key),
        }
    }

    /// Returns whether this is a column of one of the tables.
    fn has_own(&self, expression: &syntax::Expression) -> bool {
        match expression {
            syntax::Expression::Column { table, name } => {
                !matches!(find_column(self.tables, table.as_deref(), name), Ok(None))
            }
            _ => false,
        }
    }

    fn aggregate_count(&self) -> usize {
        self.aggregates.map_or(0, |found| found.borrow().len())
    }

    /// Turns an expression for a row of the table into one for the row of a group, which
    /// has the keys and then the aggregates.
    pub fn of_group(&self, expression: Expression, keys: &[Expression]) -> Result<Expression> {
        if let Some(key) = keys.iter().position(|key| *key == expression) {
            return Ok(Expression::Column(key));
        }
        match expression {
            // All rows of a group have the same primary key of its table, so they are one
            // row of it, and have the same value.
            Expression::Column(column)
                if let Some(aggregates) = self.aggregates
                    && self.has_key_in(column, keys) =>
            {
                let mut aggregates = aggregates.borrow_mut();
                aggregates.push(Aggregate {
                    function: Function::Min,
                    argument: Some(expression),
                    distinct: false,
                    separator: None,
                    order: Vec::new(),
                });
                Ok(Expression::Column(keys.len() + aggregates.len() - 1))
            }
            Expression::Subquery(position) => {
                let applied = self.applied.map(RefCell::borrow);
                if let Some(applied) = applied.as_ref().map(|all| &all[position]) {
                    // All rows of a group must have the same result, so nothing else can
                    // have an influence on it.
                    for part in applied.arguments.iter().chain(&applied.value) {
                        self.of_group(part.clone(), keys)?;
                    }
                }
                let Some(aggregates) = self.aggregates else {
                    return invalid("a subquery cannot be used here");
                };
                let mut aggregates = aggregates.borrow_mut();
                aggregates.push(Aggregate {
                    function: Function::Min,
                    argument: Some(expression),
                    distinct: false,
                    separator: None,
                    order: Vec::new(),
                });
                Ok(Expression::Column(keys.len() + aggregates.len() - 1))
            }
            Expression::Column(column) if column >= self.width() => {
                Ok(Expression::Column(keys.len() + column - self.width()))
            }
            Expression::Column(_) => {
                let name = self.name_of(&expression);
                invalid(&format!(
                    "column {name} must be in GROUP BY, or inside COUNT, SUM and so on"
                ))
            }
            _ => expression.map_parts(&mut |part| self.of_group(part, keys)),
        }
    }

    /// Returns whether all columns of the primary key of the table with this column are
    /// keys of the groups.
    fn has_key_in(&self, column: usize, keys: &[Expression]) -> bool {
        let found = self
            .tables
            .iter()
            .find(|each| (each.start..each.start + each.width).contains(&column));
        let Some((start, table)) = found.and_then(|each| Some((each.start, each.table()?))) else {
            return false;
        };
        let mut key = table.primary_key.iter();
        !table.primary_key.is_empty()
            && key.all(|column| keys.contains(&Expression::Column(start + column)))
    }

    /// Returns the value of LIMIT or OFFSET.
    pub fn row_count(&self, expression: &syntax::Expression, what: &str) -> Result<usize> {
        if let Parameters::Types { .. } = self.parameters {
            self.learn(expression, Some(Type::Integer));
            return Ok(0);
        }
        match self.value(expression)? {
            // More rows than fit in memory is as good as no limit.
            Value::Integer(count @ 0..) => Ok(usize::try_from(count).unwrap_or(usize::MAX)),
            _ => invalid(&format!("{what} must be an integer that is not negative")),
        }
    }

    /// Calculates an expression that has no row to take columns from.
    fn value(&self, expression: &syntax::Expression) -> Result<Value> {
        let scope = Scope {
            tables: &[],
            aggregates: None,
            applied: None,
            ..*self
        };
        Ok(scope.expression(expression)?.evaluate(&[])?.into_owned())
    }

    /// Remembers the type for a parameter without one, also for those in a calculation.
    fn learn(&self, expression: &syntax::Expression, expected: Option<Type>) {
        use syntax::Expression as Syntax;

        let (Parameters::Types { parameters, .. }, Some(expected)) = (self.parameters, expected)
        else {
            return;
        };
        match expression {
            Syntax::Parameter(index) => {
                parameters.borrow_mut()[*index].get_or_insert(expected);
            }
            Syntax::Plus(value) | Syntax::Negate(value) => self.learn(value, Some(expected)),
            Syntax::Arithmetic(_, left, right) => {
                self.learn(left, Some(expected));
                self.learn(right, Some(expected));
            }
            Syntax::Absolute(value) | Syntax::NullIf(value, _) | Syntax::Time(_, value) => {
                self.learn(value, Some(expected));
            }
            Syntax::Coalesce(all) => {
                all.iter()
                    .for_each(|value| self.learn(value, Some(expected)));
            }
            Syntax::Case {
                branches,
                otherwise,
                ..
            } => {
                let results = branches.iter().map(|(_, then)| then);
                let results = results.chain(otherwise.as_deref());
                results.for_each(|result| self.learn(result, Some(expected)));
            }
            _ => {}
        }
    }

    /// Returns the scope for a value that meets one of this type.
    fn exact_for(&self, other: Option<Type>) -> Self {
        Self {
            is_exact: self.is_exact || other == Some(Type::Decimal),
            ..*self
        }
    }

    /// Binds expressions that are compared, or calculated with each other. If one is a
    /// decimal number, a number such as 1.10 in the others is one too, and otherwise it is
    /// a real. In the same way, a text such as 'a ' is a CHAR or a time if all others are.
    fn bind_together<'e>(
        &self,
        all: impl Iterator<Item = &'e syntax::Expression> + Clone,
        depth: usize,
    ) -> Result<Vec<Typed>> {
        let bound = all.clone().map(|each| self.bind(each, depth));
        let mut bound: Vec<_> = bound.collect::<Result<_>>()?;
        let has_decimal = bound.iter().any(|(_, found)| *found == Some(Type::Decimal));
        if has_decimal && !self.is_exact {
            let scope = self.exact_for(Some(Type::Decimal));
            for (bound, expression) in bound.iter_mut().zip(all.clone()) {
                if bound.1 == Some(Type::Real) && is_calculation(expression) {
                    *bound = scope.bind(expression, depth)?;
                }
            }
        }
        let others = bound.iter().zip(all.clone());
        let others = others.filter(|(_, each)| !is_literal(each));
        let mut types = others.filter_map(|((_, found), _)| *found);
        let first = types.next();
        let common = types.fold(first, |common, each| {
            let common = common?;
            let is_time = |one| matches!(one, Type::Timestamp | Type::Date | Type::Instant);
            let fits = each == common || is_time(each) && is_time(common);
            fits.then(|| common_type(each, common)).flatten()
        });
        for (bound, expression) in bound.iter_mut().zip(all) {
            match common {
                Some(Type::Character) if is_literal(expression) => as_character(bound),
                Some(common) if has_literals(common) && is_literal(expression) => {
                    as_literal(bound, common)?;
                }
                // As in PostgreSQL, a text in quotes is of the type that it is compared with,
                // such as in `oid = '16412'`, which tools write.
                Some(common)
                    if (common.is_integer() || common == Type::Boolean)
                        && matches!(expression, syntax::Expression::Constant(Value::Text(_))) =>
                {
                    let (Expression::Constant(Value::Text(text)), _) = &*bound else {
                        continue;
                    };
                    let value = match common {
                        Type::Boolean => match text.trim().to_ascii_lowercase().as_str() {
                            "t" | "true" | "on" | "yes" | "y" | "1" => Value::Boolean(true),
                            "f" | "false" | "off" | "no" | "n" | "0" => Value::Boolean(false),
                            _ => continue,
                        },
                        _ => match text.trim().parse::<i64>() {
                            Ok(number) => Value::Integer(number),
                            Err(_) => continue,
                        },
                    };
                    *bound = (Expression::Constant(value), Some(common));
                }
                _ => {}
            }
        }
        Ok(bound)
    }

    /// Binds expressions that are compared. If one is a CHAR, all texts are, so that
    /// spaces at the end mean nothing.
    fn bind_compared<'e>(
        &self,
        all: impl Iterator<Item = &'e syntax::Expression> + Clone,
        depth: usize,
    ) -> Result<Vec<Typed>> {
        let mut bound = self.bind_together(all, depth)?;
        if (bound.iter()).any(|(_, found)| *found == Some(Type::Character)) {
            bound.iter_mut().for_each(as_character);
        }
        Ok(bound)
    }

    fn bind_pair(
        &self,
        left: &syntax::Expression,
        right: &syntax::Expression,
        depth: usize,
    ) -> Result<[Typed; 2]> {
        let mut bound = self.bind_compared([left, right].into_iter(), depth)?;
        let right = bound.pop().expect("there is one for each");
        Ok([bound.pop().expect("there is one for each"), right])
    }

    fn bind(&self, expression: &syntax::Expression, depth: usize) -> Result<Typed> {
        let (bound, found) = self.bind_parts(expression, depth)?;
        Ok((bound.fold(), found))
    }

    fn bind_parts(&self, expression: &syntax::Expression, depth: usize) -> Result<Typed> {
        use syntax::Expression as Syntax;

        if depth > MAX_DEPTH {
            return invalid("an expression is nested too deeply");
        }
        let bind = |expression| self.bind(expression, depth + 1);
        Ok(match expression {
            Syntax::Constant(Value::Decimal(value)) if !self.is_exact => {
                constant(&Value::Real(value.to_real()))
            }
            Syntax::Constant(value) => literal(value),
            // The caller checked how many there are.
            Syntax::Parameter(index) => match self.parameters {
                Parameters::Values(inputs) => constant(&inputs.parameters[*index]),
                Parameters::Types { parameters, .. } => (
                    Expression::Constant(Value::Null),
                    parameters.borrow()[*index],
                ),
            },
            Syntax::Now => match self.parameters {
                Parameters::Values(inputs) => constant(&Value::Instant(inputs.now)),
                Parameters::Types { .. } => {
                    (Expression::Constant(Value::Null), Some(Type::Instant))
                }
            },
            Syntax::RandomUuid => (Expression::RandomUuid, Some(Type::Uuid)),
            Syntax::Subquery(index) => {
                let (found, value_type) = self.subquery(*index);
                let value = match found {
                    Some(FoundResult::ForEachRow) => {
                        return Ok((self.apply(*index, None)?, value_type));
                    }
                    Some(FoundResult::Value(value)) => value.clone(),
                    _ => Value::Null,
                };
                (Expression::Constant(value), value_type)
            }
            Syntax::InSubquery(value, index) => {
                let (result, value_type) = self.subquery(*index);
                let is_applied = matches!(result, Some(FoundResult::ForEachRow));
                let scope = Scope {
                    // These are not known yet when a subquery runs for each row.
                    aggregates: self.aggregates.filter(|_| !is_applied),
                    ..self.exact_for(value_type)
                };
                let mut bound = scope.bind(value, depth + 1)?;
                match value_type {
                    Some(Type::Character) => as_character(&mut bound),
                    Some(wanted) if has_literals(wanted) && is_literal(value) => {
                        as_literal(&mut bound, wanted)?;
                    }
                    _ => {}
                }
                let (bound, found) = bound;
                self.learn(value, value_type);
                expect_comparable(found, value_type)?;
                let has_spaces = (found, value_type) == (Some(Type::Character), Some(Type::Text));
                if has_spaces && is_applied {
                    let reason = "CHAR in a subquery that finds TEXT and uses other tables";
                    return Err(Error::Unsupported(reason.to_owned()));
                }
                if is_applied {
                    let contains = self.apply(*index, Some(bound))?;
                    return Ok((contains, Some(Type::Boolean)));
                }
                let list = match result {
                    Some(FoundResult::List(list)) if has_spaces => Arc::new(list.as_character()),
                    Some(FoundResult::List(list)) => list.clone(),
                    _ => Arc::new(List::new(Vec::new())),
                };
                let contains = Expression::InList(Box::new(bound), list);
                (contains, Some(Type::Boolean))
            }
            Syntax::Column { table, name } => self.column(table.as_deref(), name)?,
            Syntax::Not(value) => {
                let (bound, found) = bind(value)?;
                self.learn(value, Some(Type::Boolean));
                expect(found, Type::Boolean, "NOT")?;
                (Expression::Not(Box::new(bound)), Some(Type::Boolean))
            }
            Syntax::Plus(value) => {
                let (value, found) = bind(value)?;
                expect_number(found)?;
                (value, found)
            }
            Syntax::Negate(value) => {
                let (value, found) = bind(value)?;
                expect_number(found)?;
                let is_small = matches!(value, Expression::Constant(_));
                let found = if is_small { found } else { calculated(found) };
                (Expression::Negate(Box::new(value)), found)
            }
            Syntax::IsNull(value) => {
                let (value, _) = bind(value)?;
                (Expression::IsNull(Box::new(value)), Some(Type::Boolean))
            }
            Syntax::And(all) => (
                Expression::And(self.conditions(all, depth)?),
                Some(Type::Boolean),
            ),
            Syntax::Or(all) => (
                Expression::Or(self.conditions(all, depth)?),
                Some(Type::Boolean),
            ),
            Syntax::Compare(comparison, left, right) => {
                let [(bound_left, left_type), (bound_right, right_type)] =
                    self.bind_pair(left, right, depth + 1)?;
                self.learn(left, right_type);
                self.learn(right, left_type);
                expect_comparable(left_type, right_type)?;
                let (left, right) = (Box::new(bound_left), Box::new(bound_right));
                let compare = Expression::Compare(*comparison, left, right);
                (compare, Some(Type::Boolean))
            }
            Syntax::Arithmetic(operator, left, right) => {
                let [(bound_left, left_type), (bound_right, right_type)] =
                    self.bind_pair(left, right, depth + 1)?;
                self.learn(left, right_type);
                self.learn(right, left_type);
                expect_number(left_type)?;
                expect_number(right_type)?;
                if matches!(
                    operator,
                    super::syntax::Arithmetic::BitAnd | super::syntax::Arithmetic::BitOr
                ) && [left_type, right_type]
                    .iter()
                    .flatten()
                    .any(|each| !each.is_integer())
                {
                    let reason = "& and | need integers";
                    return Err(Error::InvalidQuery(reason.into()));
                }
                let result = match (left_type, right_type) {
                    (None, _) | (_, None) => None,
                    (Some(left), Some(right)) => calculated(common_type(left, right)),
                };
                // PostgreSQL shows `a * 2` as `a * (2)::numeric`, and both have to be equal to
                // find an index.
                let common = left_type.zip(right_type);
                let common = common.and_then(|(left, right)| common_type(left, right));
                let as_common = |bound| match (common, bound) {
                    (Some(Type::Decimal), Expression::Constant(Value::Integer(number))) => {
                        Expression::Constant(Value::Decimal(Decimal::new(number, 0)))
                    }
                    (Some(Type::Real), Expression::Constant(Value::Integer(number))) => {
                        Expression::Constant(Value::Real(number as f64))
                    }
                    (_, bound) => bound,
                };
                let left = Box::new(as_common(bound_left));
                let right = Box::new(as_common(bound_right));
                (Expression::Arithmetic(*operator, left, right), result)
            }
            Syntax::Between(value, low, high) => {
                let all = [&**value, &**low, &**high].into_iter();
                let mut all = self.bind_compared(all, depth + 1)?.into_iter();
                let mut next = || all.next().expect("there is one for each");
                let ((bound, value_type), (bound_low, low_type)) = (next(), next());
                let (bound_high, high_type) = next();
                self.learn(value, low_type.or(high_type));
                self.learn(low, value_type);
                self.learn(high, value_type);
                expect_comparable(value_type, low_type)?;
                expect_comparable(value_type, high_type)?;
                let (low, high) = (Box::new(bound_low), Box::new(bound_high));
                let value = Box::new(bound);
                (Expression::Between(value, low, high), Some(Type::Boolean))
            }
            Syntax::In(value, list) => {
                let all = std::iter::once(&**value).chain(list);
                let mut all = self.bind_compared(all, depth + 1)?.into_iter();
                let (bound, value_type) = all.next().expect("there is one for each");
                let list = list.iter().zip(all).map(|(item, (bound_item, item_type))| {
                    self.learn(value, item_type);
                    self.learn(item, value_type);
                    expect_comparable(value_type, item_type)?;
                    Ok(bound_item)
                });
                let list = list.collect::<Result<_>>()?;
                (Expression::In(Box::new(bound), list), Some(Type::Boolean))
            }
            Syntax::Like(value, pattern, like) => {
                let [text, pattern] = [value, pattern].map(|each| {
                    let (bound, found) = bind(each)?;
                    self.learn(each, Some(Type::Text));
                    match found {
                        None | Some(Type::Text | Type::Character) => Ok(Box::new(bound)),
                        Some(found) => invalid(&format!("LIKE needs texts, not {found}")),
                    }
                });
                (
                    Expression::Like(text?, pattern?, *like),
                    Some(Type::Boolean),
                )
            }
            Syntax::Cast(value, to, size) => {
                let (bound, found) = self.exact_for(Some(*to)).bind(value, depth + 1)?;
                self.learn(value, Some(*to));
                if let Some(found) = found.filter(|found| !can_cast(*found, *to)) {
                    return invalid(&format!("cannot convert {found} to {to}"));
                }
                let is_same = match found {
                    // It would lose the number of digits that a column has.
                    Some(Type::Decimal) => false,
                    Some(found) => found == *to || found.is_integer() && *to == Type::Integer,
                    None => false,
                };
                if is_same && *size == Size::Any {
                    return Ok((bound, Some(*to)));
                }
                (Expression::Cast(Box::new(bound), *to, *size), Some(*to))
            }
            Syntax::Text(function, arguments) => self.text_function(*function, arguments, depth)?,
            Syntax::Scalar(function, arguments) => {
                self.scalar_function(*function, arguments, depth)?
            }
            Syntax::Search(function, arguments) => {
                self.search_function(*function, arguments, depth)?
            }
            Syntax::Size(function, name) => self.size(*function, name, depth)?,
            Syntax::Pg(function, arguments) => self.pg_function(*function, arguments, depth)?,
            Syntax::Absolute(value) => {
                let (value, found) = bind(value)?;
                expect_number(found)?;
                (Expression::Absolute(Box::new(value)), calculated(found))
            }
            Syntax::Time(function, value) => {
                let (mut bound, found) = bind(value)?;
                self.learn(value, Some(Type::Instant));
                let result = match found {
                    None | Some(Type::Instant) => Type::Instant,
                    // A date gets a time, as in PostgreSQL.
                    Some(Type::Timestamp | Type::Date) => Type::Timestamp,
                    // A text in the statement is read as a time.
                    Some(Type::Text) if is_literal(value) => {
                        bound = Expression::Cast(Box::new(bound), Type::Instant, Size::Any);
                        Type::Instant
                    }
                    Some(found) => {
                        return invalid(&format!("{} needs a time, not {found}", function.name()));
                    }
                };
                (Expression::Time(*function, Box::new(bound)), Some(result))
            }
            Syntax::Member(value, key) | Syntax::MemberText(value, key) => {
                let (bound, found) = bind(value)?;
                self.learn(value, Some(Type::Jsonb));
                let is_json = |found| matches!(found, Type::Json | Type::Jsonb);
                if let Some(found) = found.filter(|found| !is_json(*found)) {
                    return invalid(&format!("-> and ->> need JSON or JSONB, not {found}"));
                }
                let (bound_key, key_type) = bind(key)?;
                self.learn(key, Some(Type::Text));
                let is_key = |found: Type| {
                    found.is_integer() || matches!(found, Type::Text | Type::Character)
                };
                if let Some(key_type) = key_type.filter(|key_type| !is_key(*key_type)) {
                    let reason = "-> and ->> need a name or a position on the right";
                    return invalid(&format!("{reason}, not {key_type}"));
                }
                let (bound, key) = (Box::new(bound), Box::new(bound_key));
                match expression {
                    Syntax::Member(..) => {
                        (Expression::Member(bound, key), found.or(Some(Type::Jsonb)))
                    }
                    _ => (Expression::MemberText(bound, key), Some(Type::Text)),
                }
            }
            Syntax::NullIf(value, other) => {
                let [(bound, found), (bound_other, other_type)] =
                    self.bind_pair(value, other, depth + 1)?;
                self.learn(value, other_type);
                self.learn(other, found);
                expect_comparable(found, other_type)?;
                if found == Some(Type::Character)
                    && let (whole, Some(Type::Text)) = bind(value)?
                    && !is_literal(value)
                {
                    // The comparison ignores spaces at the end, but the result has them.
                    let (left, right) = (Box::new(bound), Box::new(bound_other));
                    let is_equal = Expression::Compare(Comparison::Equal, left, right);
                    let case = Case {
                        operand: None,
                        branches: vec![(is_equal, Expression::Constant(Value::Null))],
                        otherwise: whole,
                    };
                    return Ok((Expression::Case(Box::new(case)), Some(Type::Text)));
                }
                let (value, other) = (Box::new(bound), Box::new(bound_other));
                (Expression::NullIf(value, other), found)
            }
            Syntax::Coalesce(all) => {
                let (all, found) = self.with_one_type(all.iter(), depth, "COALESCE")?;
                (Expression::Coalesce(all), found)
            }
            Syntax::Case {
                operand,
                branches,
                otherwise,
            } => {
                let whens = branches.iter().map(|(when, _)| when);
                let all = operand.as_deref().into_iter().chain(whens.clone());
                let mut all = match operand {
                    Some(_) => self.bind_compared(all, depth + 1)?,
                    None => all.map(bind).collect::<Result<_>>()?,
                };
                let bound = operand.as_ref().map(|_| all.remove(0));
                let (bound, operand_type) = bound.unzip();
                let conditions = whens.zip(all).map(|(when, (bound, found))| {
                    match (operand, operand_type) {
                        (Some(operand), Some(operand_type)) => {
                            self.learn(operand, found);
                            self.learn(when, operand_type);
                            expect_comparable(operand_type, found)?;
                        }
                        _ => {
                            self.learn(when, Some(Type::Boolean));
                            expect(found, Type::Boolean, "a condition")?;
                        }
                    }
                    Ok(bound)
                });
                let conditions: Vec<_> = conditions.collect::<Result<_>>()?;
                let null = syntax::Expression::Constant(Value::Null);
                let results = branches.iter().map(|(_, then)| then);
                let results = results.chain([otherwise.as_deref().unwrap_or(&null)]);
                let (mut results, found) = self.with_one_type(results, depth, "CASE")?;
                let case = Case {
                    operand: bound,
                    otherwise: results.pop().expect("was added above"),
                    branches: conditions.into_iter().zip(results).collect(),
                };
                (Expression::Case(Box::new(case)), found)
            }
            Syntax::Aggregate {
                function,
                argument,
                distinct,
                separator,
                order,
            } => {
                let argument = argument.as_deref();
                return self.aggregate(*function, argument, *distinct, separator, order, depth);
            }
            Syntax::RowNumber { .. } => {
                let reason = "row_number() that is not a whole column of SELECT";
                return Err(Error::Unsupported(reason.to_owned()));
            }
        })
    }

    /// Binds a function for sizes to its result, which the statement found before it ran.
    fn size(
        &self,
        function: SizeFunction,
        name: &syntax::Expression,
        depth: usize,
    ) -> Result<Typed> {
        self.learn(name, Some(Type::Text));
        let (name, found) = self.bind(name, depth + 1)?;
        if found.is_some_and(Type::is_integer) {
            // An OID, which tools read the sizes of for each row. Those are not known.
            return Ok((Expression::Constant(Value::Null), Some(Type::Integer)));
        }
        if let Some(found) = found.filter(|found| !matches!(found, Type::Text | Type::Character)) {
            return invalid(&format!("the name of a table must be text, not {found}"));
        }
        let Parameters::Values(inputs) = self.parameters else {
            return Ok((Expression::Constant(Value::Null), Some(Type::Integer)));
        };
        let size = match name {
            Expression::Constant(Value::Null) => {
                return Ok((Expression::Constant(Value::Null), Some(Type::Integer)));
            }
            Expression::Constant(Value::Text(name)) => {
                let sizes = inputs.context.and_then(|context| context.sizes);
                let Some(sizes) = sizes else {
                    return Err(Error::Unsupported("a function for sizes here".into()));
                };
                sizes.get(function, &name)?
            }
            // A column, as in psql's list of databases. Sizes are found before the statement
            // runs, for the names in it, so this one is not known.
            _ if function == SizeFunction::Database => {
                return Ok((Expression::Constant(Value::Null), Some(Type::Integer)));
            }
            _ => {
                return Err(Error::Unsupported(
                    "a size of a name that is not given".into(),
                ));
            }
        };
        Ok((
            Expression::Constant(Value::Integer(size as i64)),
            Some(Type::Integer),
        ))
    }

    fn pg_function(
        &self,
        function: PgFunction,
        arguments: &[syntax::Expression],
        depth: usize,
    ) -> Result<Typed> {
        let (fewest, most) = function.arguments();
        if !(fewest..=most).contains(&arguments.len()) {
            return invalid("a function has the wrong number of arguments");
        }
        if let PgFunction::Database | PgFunction::User | PgFunction::BackendPid = function {
            let Parameters::Values(inputs) = self.parameters else {
                return Ok((
                    Expression::Constant(Value::Null),
                    Some(function.result_type()),
                ));
            };
            let session = inputs.context.map(|context| context.session);
            let session = session.cloned().unwrap_or_default();
            let value = match function {
                PgFunction::Database => Value::Text(session.database),
                PgFunction::BackendPid => Value::Integer(session.pid.into()),
                _ => Value::Text(session.user),
            };
            return Ok((Expression::Constant(value), Some(function.result_type())));
        }
        let mut bound = Vec::with_capacity(arguments.len());
        // An array in `= ANY($1)` has elements of the type of the value.
        let mut element = None;
        for (position, argument) in arguments.iter().enumerate() {
            if let (PgFunction::ArrayContains, 1, syntax::Expression::Parameter(_)) =
                (function, position, argument)
            {
                self.learn(argument, element.or(Some(Type::Text)));
                bound.push(self.bind(argument, depth + 1)?.0);
                continue;
            }
            if let (PgFunction::ArrayContains, 0) = (function, position) {
                let (value, found) = self.bind(argument, depth + 1)?;
                self.learn(argument, Some(found.unwrap_or(Type::Text)));
                element = found;
                bound.push(value);
                continue;
            }
            let expected = match (function, position) {
                (
                    PgFunction::Match { .. }
                    | PgFunction::ArrayToString
                    | PgFunction::RelationOid
                    | PgFunction::Privilege { .. }
                    | PgFunction::QuoteIdent,
                    _,
                )
                | (
                    PgFunction::ArrayLength
                    | PgFunction::ArrayUpper
                    | PgFunction::ArrayLower
                    | PgFunction::ArrayElement
                    | PgFunction::Element
                    | PgFunction::ExpandedElement
                    | PgFunction::ExpandedPosition,
                    0,
                )
                | (PgFunction::ArrayContains, 0..=1) => Type::Text,
                _ => Type::Int32,
            };
            self.learn(argument, Some(expected));
            bound.push(self.bind(argument, depth + 1)?.0);
        }
        // An array that is known is a list, as in `IN`, which an index can serve. Its elements
        // get the type of the value. A text is left alone, as is a small integer, which may be
        // compared with a number that does not fit into it.
        if let (PgFunction::ArrayContains, Some(found)) = (function, element)
            && let [_, Expression::Constant(array @ Value::Text(_))] = &bound[..]
        {
            let elements = super::pg::functions::elements_or_null(array);
            let list = elements.into_iter().map(|element| {
                let element = Expression::Constant(element.map_or(Value::Null, Value::Text));
                match found {
                    Type::Text => element,
                    Type::Int16 | Type::Int32 => {
                        Expression::Cast(Box::new(element), Type::Integer, Size::Any).fold()
                    }
                    found => Expression::Cast(Box::new(element), found, Size::Any).fold(),
                }
            });
            let list = list.collect();
            let value = Box::new(bound.swap_remove(0));
            return Ok((Expression::In(value, list), Some(Type::Boolean)));
        }
        if let (PgFunction::Privilege { .. }, Parameters::Values(inputs)) =
            (function, &self.parameters)
        {
            let session = inputs.context.map(|context| context.session);
            let session = session.cloned().unwrap_or_default();
            for text in [session.level.name().to_owned(), session.user] {
                bound.push(Expression::Constant(Value::Text(text)));
            }
        }
        let catalog = match self.parameters {
            Parameters::Values(inputs) => inputs.context.and_then(|context| context.catalog),
            Parameters::Types { .. } => None,
        };
        let catalog = catalog.cloned().map(CatalogRef);
        Ok((
            Expression::Pg(function, bound, catalog),
            Some(function.result_type()),
        ))
    }

    /// Binds a function for numbers or for the parts of a time, or `greatest` or `least`.
    fn scalar_function(
        &self,
        function: ScalarFunction,
        arguments: &[syntax::Expression],
        depth: usize,
    ) -> Result<Typed> {
        use ScalarFunction as F;

        if matches!(function, F::Greatest | F::Least) {
            let what = if function == F::Greatest {
                "GREATEST"
            } else {
                "LEAST"
            };
            let (all, found) = self.with_one_type(arguments.iter(), depth, what)?;
            expect_sortable(found, what)?;
            return Ok((Expression::Scalar(function, all), found));
        }
        // As in PostgreSQL, 1.5 is a decimal number here, so that round(2.5) is 3.
        let scope = self.exact_for(Some(Type::Decimal));
        let bound = arguments.iter().map(|each| scope.bind(each, depth + 1));
        let mut bound: Vec<Typed> = bound.collect::<Result<_>>()?;
        let types: Vec<Option<Type>> = bound.iter().map(|(_, found)| *found).collect();
        let found = |position: usize| types.get(position).copied().flatten();
        let is_text = |found| matches!(found, Some(Type::Text | Type::Character));
        let needs_time = matches!(function, F::Part(..) | F::ToChar);
        if needs_time && let Some(first) = arguments.first() {
            self.learn(first, Some(Type::Instant));
            match found(0) {
                None | Some(Type::Instant | Type::Timestamp | Type::Date) => {}
                // A text in the statement is read as a time.
                Some(Type::Text) if is_literal(first) => {
                    let (text, _) = bound.remove(0);
                    let time = Expression::Cast(Box::new(text), Type::Instant, Size::Any);
                    bound.insert(0, (time, Some(Type::Instant)));
                }
                Some(other) if function == F::ToChar && expect_number(Some(other)).is_ok() => {
                    return Err(Error::Unsupported("to_char of a number".into()));
                }
                Some(other) => {
                    return invalid(&format!("a part of a time needs a time, not {other}"));
                }
            }
        }
        let result = match function {
            F::Random => Type::Real,
            F::Round | F::Truncate | F::Floor | F::Ceiling => {
                expect_number(found(0))?;
                if found(1).is_some_and(|places| !places.is_integer()) {
                    return invalid("how many digits to round to must be an integer");
                }
                match (found(0), bound.len()) {
                    (_, 2) | (Some(Type::Decimal), _) => Type::Decimal,
                    _ => Type::Real,
                }
            }
            F::Power | F::SquareRoot | F::ToTimestamp => {
                expect_number(found(0))?;
                expect_number(found(1))?;
                match function {
                    F::ToTimestamp => Type::Instant,
                    _ => Type::Real,
                }
            }
            F::Part(_, true) => Type::Decimal,
            F::Part(_, false) => Type::Real,
            F::ToChar => {
                if found(1).is_some() && !is_text(found(1)) {
                    return invalid("the pattern of to_char must be a text");
                }
                Type::Text
            }
            F::Greatest | F::Least => unreachable!("bound above"),
            F::Receipt => unreachable!("has no name"),
        };
        if !needs_time {
            let expected = match result {
                Type::Decimal => Type::Decimal,
                _ => Type::Real,
            };
            arguments
                .iter()
                .for_each(|each| self.learn(each, Some(expected)));
        }
        let arguments = bound.into_iter().map(|(bound, _)| bound).collect();
        Ok((Expression::Scalar(function, arguments).fold(), Some(result)))
    }

    fn text_function(
        &self,
        function: TextFunction,
        arguments: &[syntax::Expression],
        depth: usize,
    ) -> Result<Typed> {
        // As in PostgreSQL, 1.50 is a decimal number if it becomes a text.
        let scope = self.exact_for(Some(Type::Decimal));
        let Some(wanted) = function.arguments(arguments.len()) else {
            return invalid("a function for texts has the wrong number of arguments");
        };
        // They are texts here. A function for texts would answer for the text, which is
        // not what PostgreSQL answers: its `length` is the number of terms.
        let is_search = |each: &syntax::Expression| matches!(each, syntax::Expression::Search(of, _) if of.is_vector() || of.is_query());
        if arguments.iter().any(is_search) {
            let reason = match function {
                TextFunction::Join => "|| for a tsvector or a tsquery",
                _ => "this function for a tsvector or a tsquery",
            };
            return Err(Error::Unsupported(reason.into()));
        }
        let bound = arguments.iter().map(|each| scope.bind(each, depth + 1));
        let bound: Vec<Typed> = bound.collect::<Result<_>>()?;
        let is_blob = |found: &Option<Type>| *found == Some(Type::Blob);
        let has_blob = bound.iter().any(|(_, found)| is_blob(found));
        if function == TextFunction::Join {
            // The others can be anything, as the result of the first two is a text.
            let is_text =
                |found: &Option<Type>| matches!(found, None | Some(Type::Text | Type::Character));
            let mut first = bound.iter().take(2);
            if !has_blob && !first.any(|(_, found)| is_text(found)) {
                return invalid("|| needs a text on one side");
            }
        }
        let mut blobs = arguments.iter().zip(bound.clone());
        if function == TextFunction::Join
            && has_blob
            && blobs
                .all(|(each, (_, found))| is_blob(&found) || found.is_none() || is_literal(each))
        {
            let blobs = arguments.iter().zip(bound).map(|(each, mut bound)| {
                self.learn(each, Some(Type::Blob));
                if !is_blob(&bound.1) && bound.1.is_some() {
                    as_literal(&mut bound, Type::Blob)?;
                }
                Ok(bound.0)
            });
            let blobs = blobs.collect::<Result<_>>()?;
            return Ok((Expression::Text(function, blobs), Some(Type::Blob)));
        }
        let keeps_booleans = function != TextFunction::Join;
        let converted = arguments.iter().zip(bound).zip(wanted);
        let converted = converted.map(|((argument, (bound, found)), wanted)| {
            let expected = match wanted {
                Argument::Integer => Type::Int32,
                _ => Type::Text,
            };
            self.learn(argument, Some(expected));
            match (wanted, found) {
                (_, None) => Ok(bound),
                (Argument::Integer, Some(found)) if found.is_integer() => Ok(bound),
                (Argument::TextOrBlob, Some(Type::Blob)) => Ok(bound),
                (Argument::Integer, Some(found)) => invalid(&format!(
                    "a function for texts needs an integer, not {found}"
                )),
                (_, Some(Type::Text | Type::Character)) => Ok(bound),
                (Argument::Any, Some(Type::Boolean)) if keeps_booleans => Ok(bound),
                (Argument::Any, Some(found)) if found != Type::Blob => {
                    Ok(Expression::Cast(Box::new(bound), Type::Text, Size::Any).fold())
                }
                (_, Some(found)) => {
                    invalid(&format!("a function for texts needs a text, not {found}"))
                }
            }
        });
        let result = match function {
            TextFunction::Length | TextFunction::OctetLength | TextFunction::Position => {
                Type::Int32
            }
            TextFunction::StartsWith => Type::Boolean,
            _ => Type::Text,
        };
        let converted = converted.collect::<Result<_>>()?;
        Ok((Expression::Text(function, converted), Some(result)))
    }

    /// Binds a function of full-text search, or `@@`. Their documents and queries are texts,
    /// see `search.rs`, so what kind of text an argument is shows only in how it is written.
    fn search_function(
        &self,
        function: SearchFunction,
        arguments: &[syntax::Expression],
        depth: usize,
    ) -> Result<Typed> {
        use SearchFunction as F;
        use syntax::Expression as Syntax;

        let is_vector = |each: &Syntax| matches!(each, Syntax::Search(of, _) if of.is_vector());
        let is_query = |each: &Syntax| matches!(each, Syntax::Search(of, _) if of.is_query());
        let text = |each: &Syntax, what: &str| -> Result<Expression> {
            let (bound, found) = self.bind(each, depth + 1)?;
            self.learn(each, Some(Type::Text));
            match found {
                None | Some(Type::Text | Type::Character) => Ok(bound),
                Some(found) => invalid(&format!("{what} needs a text, not {found}")),
            }
        };
        // A query that no function made is one that is written as such, like `'a & b'`.
        let query = |each: &Syntax| -> Result<Expression> {
            let bound = text(each, "a tsquery")?;
            Ok(match is_query(each) {
                true => bound,
                false => Expression::Search(F::ReadQuery, vec![bound]).fold(),
            })
        };
        let vector = |each: &Syntax, what: &str| -> Result<Expression> {
            if !is_vector(each) {
                let reason = format!("{what} without to_tsvector(...) for its document");
                return Err(Error::Unsupported(reason));
            }
            text(each, what)
        };
        let options = |rest: &[Syntax], wanted: Type, what: &str| -> Result<Option<Expression>> {
            let [last] = rest else {
                return Ok(None);
            };
            let (bound, found) = self.bind(last, depth + 1)?;
            self.learn(last, Some(wanted));
            let fits = match (wanted, found) {
                (_, None) => true,
                (Type::Int32, Some(found)) => found.is_integer(),
                (_, Some(found)) => matches!(found, Type::Text | Type::Character),
            };
            match fits {
                true => Ok(Some(bound)),
                false => invalid(&format!("the last argument of {what} has the wrong type")),
            }
        };
        Ok(match (function, arguments) {
            (F::Vector(_) | F::ReadVector | F::Query(..) | F::ReadQuery, [argument]) => {
                let argument = text(argument, "a function of full-text search")?;
                (
                    Expression::Search(function, vec![argument]),
                    Some(Type::Text),
                )
            }
            (F::Matches, [left, right]) => {
                // The document can be on either side.
                let (document, wanted) = match is_query(left) && is_vector(right) {
                    true => (right, left),
                    false => (left, right),
                };
                let bound = vec![vector(document, "@@")?, query(wanted)?];
                (Expression::Search(function, bound), Some(Type::Boolean))
            }
            (F::Rank, [document, wanted, rest @ ..]) if rest.len() <= 1 => {
                let mut bound = vec![vector(document, "ts_rank")?, query(wanted)?];
                bound.extend(options(rest, Type::Int32, "ts_rank")?);
                (Expression::Search(function, bound), Some(Type::Real))
            }
            (F::Headline(_), [document, wanted, rest @ ..]) if rest.len() <= 1 => {
                let mut bound = vec![text(document, "ts_headline")?, query(wanted)?];
                bound.extend(options(rest, Type::Text, "ts_headline")?);
                (Expression::Search(function, bound), Some(Type::Text))
            }
            _ => {
                return invalid("a function of full-text search has the wrong number of arguments");
            }
        })
    }

    /// Returns what a subquery found, if it ran already, and the type of its values.
    fn subquery(&self, index: usize) -> (Option<&FoundResult>, Option<Type>) {
        match self.parameters {
            Parameters::Values(inputs) => {
                let found = &inputs.subqueries[index];
                (Some(&found.result), found.value_type)
            }
            Parameters::Types { subqueries, .. } => (None, subqueries[index].value_type),
        }
    }

    /// Adds a subquery to those that run for each row. `value` is what to look for in the
    /// result.
    fn apply(&self, subquery: usize, value: Option<Expression>) -> Result<Expression> {
        let (Some(applied), Parameters::Values(inputs)) = (self.applied, self.parameters) else {
            let reason = "a subquery that uses other tables in this place";
            return Err(Error::Unsupported(reason.to_owned()));
        };
        let infos = inputs.context.map_or(&[][..], |context| context.infos);
        let arguments = infos[subquery].outer.iter().map(|column| {
            if column.level == 0 {
                let (table, position) = column.position;
                let table = self.tables.get(table).map(|table| table.column(position).0);
                // ON can only use the tables before it.
                return table.ok_or_else(|| Error::ColumnNotFound(column.name.clone()));
            }
            let table = column.table.as_deref();
            match inputs.outer_column(table, &column.name) {
                Some((value, _)) => Ok(value),
                None => Err(Error::ColumnNotFound(column.name.clone())),
            }
        });
        let arguments = arguments.collect::<Result<_>>()?;
        let mut applied = applied.borrow_mut();
        applied.push(Applied {
            subquery,
            arguments,
            value,
        });
        Ok(Expression::Subquery(applied.len() - 1))
    }

    /// Binds expressions of which one will be the result, so all must have one type.
    /// Integers become decimal numbers or reals if there are both.
    fn with_one_type<'e>(
        &self,
        all: impl Iterator<Item = &'e syntax::Expression> + Clone,
        depth: usize,
        what: &str,
    ) -> Result<(Vec<Expression>, Option<Type>)> {
        let bound = self.bind_together(all.clone(), depth + 1)?;
        let mut common = None;
        for (_, found) in &bound {
            common = match (common, *found) {
                (None, one) | (one, None) => one,
                (Some(one), Some(other)) => match common_type(one, other) {
                    None => return invalid(&format!("{what} cannot be both {one} and {other}")),
                    common => common,
                },
            };
        }
        all.for_each(|each| self.learn(each, common));
        let converted = bound
            .into_iter()
            .map(|(bound, found)| match (found, common) {
                (Some(found), Some(common)) if found.is_integer() && common.is_integer() => bound,
                (Some(found), Some(common)) if found != common => {
                    Expression::Cast(Box::new(bound), common, Size::Any).fold()
                }
                _ => bound,
            });
        Ok((converted.collect(), common))
    }

    fn aggregate(
        &self,
        function: Function,
        argument: Option<&syntax::Expression>,
        distinct: bool,
        separator: &Option<String>,
        order: &[syntax::OrderTerm],
        depth: usize,
    ) -> Result<Typed> {
        let Some(aggregates) = self.aggregates else {
            return invalid("COUNT, SUM and so on cannot be used here");
        };
        let inner = Scope {
            aggregates: None,
            ..*self
        };
        let argument = argument.map(|argument| inner.bind(argument, depth + 1));
        let (argument, found) = argument.transpose()?.unzip();
        let found = found.flatten();
        let order = order.iter().map(|term| {
            let (bound, found) = inner.bind(&term.expression, depth + 1)?;
            expect_sortable(found, "ORDER BY")?;
            Ok((bound, term.direction))
        });
        let order = order.collect::<Result<Vec<_>>>()?;
        let result = match function {
            Function::Count => Some(Type::Integer),
            Function::StringAgg | Function::ArrayAgg => Some(Type::Text),
            Function::Min | Function::Max => {
                expect_sortable(found, "MIN and MAX")?;
                found
            }
            Function::Sum | Function::Average => {
                expect_number(found)?;
                let found = calculated(found);
                match function {
                    Function::Average if found != Some(Type::Decimal) => Some(Type::Real),
                    _ => found,
                }
            }
        };
        if distinct {
            expect_sortable(found, "DISTINCT")?;
        }
        let aggregate = Aggregate {
            function,
            argument,
            distinct,
            separator: separator.clone(),
            order,
        };
        let mut aggregates = aggregates.borrow_mut();
        let same = aggregates.iter().position(|each| *each == aggregate);
        let index = same.unwrap_or(aggregates.len());
        if index == aggregates.len() {
            aggregates.push(aggregate);
        }
        Ok((Expression::Column(self.width() + index), result))
    }

    fn conditions(&self, all: &[syntax::Expression], depth: usize) -> Result<Vec<Expression>> {
        let bound = all.iter().map(|condition| {
            let (bound, found) = self.bind(condition, depth + 1)?;
            self.learn(condition, Some(Type::Boolean));
            expect(found, Type::Boolean, "AND and OR")?;
            Ok(bound)
        });
        bound.collect()
    }

    fn column(&self, table: Option<&str>, name: &str) -> Result<Typed> {
        let found = match find_column(self.tables, table, name)? {
            Some((table, column)) => Some(self.tables[table].column(column)),
            None => match self.receipt(table, name)? {
                Some(receipt) => Some(receipt),
                None => self.outer_column(table, name)?,
            },
        };
        let variable = self.parameters.variables();
        let variable = variable.map(|all| all.find(table, name)).transpose()?;
        let full_name = || {
            let table = table.map(|table| format!("{table}."));
            format!("{}{name}", table.unwrap_or_default())
        };
        match (found, variable.flatten()) {
            // PostgreSQL does not guess either.
            (Some(_), Some(_)) => {
                let name = full_name();
                invalid(&format!(
                    "{name} can be a variable of the function or a column"
                ))
            }
            (Some(found), None) => Ok(found),
            (None, Some((value, value_type))) => Ok((Expression::Constant(value), value_type)),
            (None, None) => Err(Error::ColumnNotFound(full_name())),
        }
    }

    /// Returns what `receipt` stands for, if a table of this query is a queue: the key of a
    /// message as one text. It is no column, so `*` does not have it.
    fn receipt(&self, table: Option<&str>, name: &str) -> Result<Option<Typed>> {
        if !name.eq_ignore_ascii_case(queue::RECEIPT) {
            return Ok(None);
        }
        let is_meant = |each: &&ScopeTable<'_>| {
            let is_queue = each.table().is_some_and(|found| found.queue.is_some());
            is_queue && table.is_none_or(|table| table.eq_ignore_ascii_case(each.name))
        };
        let mut queues = self.tables.iter().filter(is_meant);
        let first = queues.next();
        match queues.next() {
            Some(_) => invalid(&format!("column {name} is in more than one table")),
            None => Ok(first.map(|queue| (Expression::receipt(queue.start), Some(Type::Text)))),
        }
    }

    /// Returns a column of the queries around this one.
    fn outer_column(&self, table: Option<&str>, name: &str) -> Result<Option<Typed>> {
        Ok(match self.parameters {
            Parameters::Values(inputs) => inputs.outer_column(table, name),
            Parameters::Types { outside, .. } => {
                let found = outside.map(|outside| outside.find(table, name));
                let column_type = found.transpose()?.flatten();
                column_type.map(|found| (Expression::Constant(Value::Null), found))
            }
        })
    }
}

impl Outside<'_> {
    /// Returns the type of a column of the closest query that has it.
    fn find(&self, table: Option<&str>, name: &str) -> Result<Option<Option<Type>>> {
        for (level, tables) in self.around.iter().enumerate() {
            let Some(position) = find_column(tables, table, name)? else {
                continue;
            };
            let column_type = tables[position.0].column(position.1).1;
            let mut used = self.used.borrow_mut();
            if !used.iter().any(|known| known.is_called(table, name)) {
                used.push(OuterColumn {
                    table: table.map(str::to_owned),
                    name: name.to_owned(),
                    level,
                    position,
                    column_type,
                });
            }
            return Ok(Some(column_type));
        }
        Ok(None)
    }
}

/// Returns the positions of a table, and of a column in it.
pub(crate) fn find_column(
    tables: &[ScopeTable<'_>],
    table: Option<&str>,
    name: &str,
) -> Result<Option<(usize, usize)>> {
    let mut found = None;
    for (position, each) in tables.iter().enumerate() {
        if table.is_some_and(|table| !table.eq_ignore_ascii_case(each.name)) {
            continue;
        }
        let is_merged = || {
            each.merged
                .iter()
                .any(|merged| merged.eq_ignore_ascii_case(name))
        };
        if table.is_none() && is_merged() {
            continue;
        }
        if let Some(column) = each.find(name)?
            && found.replace((position, column)).is_some()
        {
            return invalid(&format!("column {name} is in more than one table"));
        }
    }
    Ok(found)
}

/// Checks that values of type `found` can be stored in the column.
pub fn expect_type_of(column: &Column, found: Option<Type>) -> Result<()> {
    match (column.column_type, found) {
        (_, None)
        | (Type::Real, Some(Type::Decimal))
        | (Type::Decimal, Some(Type::Real))
        | (Type::Text, Some(Type::Character))
        | (Type::Character, Some(Type::Text))
        | (Type::Timestamp | Type::Instant, Some(Type::Date))
        | (Type::Date | Type::Instant, Some(Type::Timestamp))
        | (Type::Date | Type::Timestamp, Some(Type::Instant)) => Ok(()),
        (expected, Some(found)) if expected == found => Ok(()),
        // The column checks whether it is too large.
        (expected, Some(found))
            if found.is_integer()
                && (expected.is_integer() || matches!(expected, Type::Real | Type::Decimal)) =>
        {
            Ok(())
        }
        _ => Err(Error::WrongType(column.name.clone())),
    }
}

fn all_columns<'a>(table: &'a ScopeTable<'_>) -> impl Iterator<Item = Output> + 'a {
    let names = table.names().into_iter().enumerate();
    names.map(|(position, name)| {
        let (expression, value_type) = table.column(position);
        Output {
            name: name.to_owned(),
            is_alias: false,
            expression,
            value_type,
        }
    })
}

/// Returns whether this is a calculation that can be bound twice, as it has nothing that
/// must be done only once, such as a subquery.
fn is_calculation(expression: &syntax::Expression) -> bool {
    use syntax::Expression as Syntax;

    match expression {
        Syntax::Constant(_) | Syntax::Parameter(_) | Syntax::Column { .. } => true,
        Syntax::Plus(value)
        | Syntax::Negate(value)
        | Syntax::Absolute(value)
        | Syntax::Time(_, value) => is_calculation(value),
        Syntax::Arithmetic(_, left, right) => is_calculation(left) && is_calculation(right),
        Syntax::Coalesce(all) => all.iter().all(is_calculation),
        _ => false,
    }
}

/// Calculates a value for a column of this type, without a row to take columns from.
pub fn evaluate(
    expression: &syntax::Expression,
    column_type: Type,
    inputs: Inputs<'_>,
) -> Result<Value> {
    let scope = Scope {
        is_exact: column_type == Type::Decimal,
        tables: &[],
        parameters: Parameters::Values(inputs),
        aggregates: None,
        applied: None,
    };
    let value = scope.value(expression)?;
    match value {
        Value::Text(text) if has_literals(column_type) && is_literal(expression) => {
            read_literal(&text, column_type)
        }
        value => Ok(value),
    }
}

/// Returns the column of the result with this number, if the expression is one.
fn by_number(
    expression: &syntax::Expression,
    outputs: &[Output],
    what: &str,
) -> Result<Option<Typed>> {
    let syntax::Expression::Constant(Value::Integer(number)) = expression else {
        return Ok(None);
    };
    let index = usize::try_from(*number).ok().and_then(|n| n.checked_sub(1));
    match index.and_then(|index| outputs.get(index)) {
        Some(output) => Ok(Some((output.expression.clone(), output.value_type))),
        None => invalid(&format!("{what} {number} is not a column of the result")),
    }
}

fn by_alias(expression: &syntax::Expression, outputs: &[Output]) -> Option<Typed> {
    let syntax::Expression::Column { table: None, name } = expression else {
        return None;
    };
    let mut aliases = outputs.iter().filter(|output| output.is_alias);
    let found = aliases.find(|output| output.name.eq_ignore_ascii_case(name));
    found.map(|output| (output.expression.clone(), output.value_type))
}

/// Returns whether this is a value that only gets its type from what it is used with.
fn is_literal(expression: &syntax::Expression) -> bool {
    matches!(
        expression,
        syntax::Expression::Constant(_) | syntax::Expression::Parameter(_)
    )
}

/// Makes a text a CHAR, in which spaces at the end mean nothing.
fn as_character((expression, found): &mut Typed) {
    if *found == Some(Type::Text) {
        let text = std::mem::replace(expression, Expression::Constant(Value::Null));
        *expression = Expression::Cast(Box::new(text), Type::Character, Size::Any).fold();
        *found = Some(Type::Character);
    }
}

/// Makes a text a time, a date or a blob. This is for one in the statement, so a mistake in it
/// is found even if there are no rows.
fn as_literal((expression, found): &mut Typed, wanted: Type) -> Result<()> {
    if *found == Some(Type::Text) {
        if let Expression::Constant(Value::Text(text)) = expression {
            *expression = Expression::Constant(read_literal(text, wanted)?);
        }
        *found = Some(wanted);
    }
    Ok(())
}

/// Like `constant`, for one that is in the statement. As in PostgreSQL, an integer is an
/// INTEGER if it fits, and otherwise a BIGINT.
fn literal(value: &Value) -> Typed {
    match value {
        Value::Integer(number) if Type::Int32.fits(*number) => {
            (Expression::Constant(value.clone()), Some(Type::Int32))
        }
        value => constant(value),
    }
}

/// Returns the type of a calculation with values of this type. The result can be too large
/// for a smaller integer.
fn calculated(found: Option<Type>) -> Option<Type> {
    match found {
        Some(found) if found.is_integer() => Some(Type::Integer),
        found => found,
    }
}

fn constant(value: &Value) -> Typed {
    (Expression::Constant(value.clone()), value.value_type())
}

fn invalid<T>(reason: &str) -> Result<T> {
    Err(Error::InvalidQuery(reason.to_owned()))
}

fn expect(found: Option<Type>, expected: Type, what: &str) -> Result<()> {
    match found {
        Some(found) if found != expected => {
            invalid(&format!("{what} must be {expected}, not {found}"))
        }
        _ => Ok(()),
    }
}

fn expect_number(found: Option<Type>) -> Result<()> {
    match found {
        None | Some(Type::Real | Type::Decimal) => Ok(()),
        Some(found) if found.is_integer() => Ok(()),
        Some(found) => invalid(&format!("cannot calculate with {found}")),
    }
}

/// Checks that values of this type can be compared with each other.
pub fn expect_sortable(found: Option<Type>, what: &str) -> Result<()> {
    match found {
        Some(found) if !found.is_comparable() => {
            Err(Error::Unsupported(format!("{what} with {found}")))
        }
        _ => Ok(()),
    }
}

fn expect_comparable(left: Option<Type>, right: Option<Type>) -> Result<()> {
    match (left, right) {
        (Some(left), Some(right)) if common_type(left, right).is_none() => {
            invalid(&format!("cannot compare {left} with {right}"))
        }
        _ => [left, right]
            .into_iter()
            .try_for_each(|each| expect_sortable(each, "a comparison")),
    }
}
