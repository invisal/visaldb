//! Finds the columns that a statement refers to, and checks all types.

use std::{cell::RefCell, sync::Arc};

use super::{
    expression::{Case, Expression, List, can_cast},
    group::Aggregate,
    plan::Applied,
    prepared::Known,
    syntax::{self, Function, MAX_DEPTH, SelectItem},
};
use crate::{
    Error, Result,
    relational::{Column, Table, Type, Value},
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
    },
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
}

impl Inputs<'_> {
    /// Returns a column of the queries around this one.
    fn outer_column(&self, table: Option<&str>, name: &str) -> Option<Typed> {
        let position = (self.outer.iter()).position(|column| column.is_called(table, name))?;
        let expression = match self.values {
            Some(values) => Expression::Constant(values[position].clone()),
            None => Expression::Outer(position),
        };
        Some((expression, Some(self.outer[position].column_type)))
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
    pub subqueries: &'a [syntax::Subquery],
    pub infos: &'a [SubqueryInfo],
}

/// What binding a subquery found out.
pub struct SubqueryInfo {
    pub value_type: Option<Type>,
    /// The columns of the queries around it that it uses, also for others inside of it.
    /// Without any, it has to run only once.
    pub outer: Vec<OuterColumn>,
}

#[derive(Clone)]
pub struct OuterColumn {
    /// As in the statement.
    table: Option<String>,
    name: String,
    /// Which query it belongs to: 0 is the one directly around the subquery.
    pub level: usize,
    /// The position in the row of that query.
    column: usize,
    column_type: Type,
}

impl OuterColumn {
    /// Returns a value that the column could have.
    pub fn example(&self) -> Value {
        match self.column_type {
            Type::Boolean => Value::Boolean(true),
            Type::Integer => Value::Integer(0),
            Type::Real => Value::Real(0.0),
            Type::Text => Value::Text(String::new()),
            Type::Blob => Value::Blob(Vec::new()),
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
    /// It depends on the row of the query around it.
    ForEachRow,
}

#[derive(Clone, Copy)]
pub struct ScopeTable<'a> {
    pub table: &'a Table,
    /// How it is called in the statement.
    pub name: &'a str,
    /// Where its columns start in a row that has those of all tables.
    pub start: usize,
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
        last.map_or(0, |last| last.start + last.table.columns.len())
    }

    /// Returns the table that a column belongs to, and the column.
    fn find(&self, index: usize) -> Option<(&ScopeTable<'_>, &Column)> {
        let found = self.tables.iter().rfind(|table| table.start <= index)?;
        Some((found, found.table.columns.get(index - found.start)?))
    }

    pub fn condition(&self, expression: &syntax::Expression) -> Result<Expression> {
        let (bound, found) = self.bind(expression, 0)?;
        self.learn(expression, Some(Type::Boolean));
        expect(found, Type::Boolean, "a condition")?;
        Ok(bound)
    }

    pub fn expression(&self, expression: &syntax::Expression) -> Result<Expression> {
        Ok(self.bind(expression, 0)?.0)
    }

    /// Binds the new value for a column of the table.
    pub fn assigned(&self, expression: &syntax::Expression, column: &Column) -> Result<Expression> {
        let (bound, found) = self.bind(expression, 0)?;
        self.learn(expression, Some(column.column_type));
        expect_type_of(column, found)?;
        Ok(bound)
    }

    pub fn outputs(&self, items: &[SelectItem]) -> Result<Vec<Output>> {
        let mut outputs = Vec::new();
        for item in items {
            match item {
                SelectItem::All if self.tables.is_empty() => {
                    return invalid("SELECT * needs a table");
                }
                SelectItem::All => {
                    outputs.extend(self.tables.iter().flat_map(all_columns));
                }
                SelectItem::AllOf(name) => {
                    let mut tables = self.tables.iter();
                    let table = tables.find(|table| table.name.eq_ignore_ascii_case(name));
                    let table = table.ok_or_else(|| Error::TableNotFound(name.clone()))?;
                    outputs.extend(all_columns(table));
                }
                SelectItem::Expression {
                    expression,
                    name,
                    has_alias,
                } => {
                    let mut name = name.clone();
                    let (expression, value_type) = self.bind(expression, 0)?;
                    if let (Expression::Column(index), false) = (&expression, has_alias)
                        && let Some((_, column)) = self.find(*index)
                    {
                        name = column.name.clone();
                    }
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
        if let Some(output) = by_number(expression, outputs, "ORDER BY")? {
            return Ok(output);
        }
        match by_alias(expression, outputs) {
            Some(output) => Ok(output),
            None => self.expression(expression),
        }
    }

    /// Binds a term of GROUP BY. Like `order_term`, but here a column of the table comes
    /// before an alias with the same name.
    pub fn group_key(
        &self,
        expression: &syntax::Expression,
        outputs: &[Output],
    ) -> Result<Expression> {
        let key = match by_number(expression, outputs, "GROUP BY")? {
            Some(output) => output,
            None => match by_alias(expression, outputs) {
                Some(output) if !self.has_own(expression) => output,
                _ => self.expression(expression)?,
            },
        };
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
                });
                Ok(Expression::Column(keys.len() + aggregates.len() - 1))
            }
            Expression::Column(column) if column >= self.width() => {
                Ok(Expression::Column(keys.len() + column - self.width()))
            }
            Expression::Column(column) => {
                let name = match self.find(column) {
                    Some((table, column)) if self.tables.len() > 1 => {
                        format!("{}.{}", table.name, column.name)
                    }
                    Some((_, column)) => column.name.clone(),
                    None => String::new(),
                };
                invalid(&format!(
                    "column {name} must be in GROUP BY, or inside COUNT, SUM and so on"
                ))
            }
            _ => expression.map_parts(&mut |part| self.of_group(part, keys)),
        }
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
            Syntax::Absolute(value) | Syntax::NullIf(value, _) => {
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
            Syntax::Constant(value) => constant(value),
            // The caller checked how many there are.
            Syntax::Parameter(index) => match self.parameters {
                Parameters::Values(inputs) => constant(&inputs.parameters[*index]),
                Parameters::Types { parameters, .. } => (
                    Expression::Constant(Value::Null),
                    parameters.borrow()[*index],
                ),
            },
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
                    ..*self
                };
                let (bound, found) = scope.bind(value, depth + 1)?;
                self.learn(value, value_type);
                expect_comparable(found, value_type)?;
                if is_applied {
                    let contains = self.apply(*index, Some(bound))?;
                    return Ok((contains, Some(Type::Boolean)));
                }
                let list = match result {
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
                let (bound_left, left_type) = bind(left)?;
                let (bound_right, right_type) = bind(right)?;
                self.learn(left, right_type);
                self.learn(right, left_type);
                expect_comparable(left_type, right_type)?;
                let (left, right) = (Box::new(bound_left), Box::new(bound_right));
                let compare = Expression::Compare(*comparison, left, right);
                (compare, Some(Type::Boolean))
            }
            Syntax::Arithmetic(operator, left, right) => {
                let (bound_left, left_type) = bind(left)?;
                let (bound_right, right_type) = bind(right)?;
                self.learn(left, right_type);
                self.learn(right, left_type);
                expect_number(left_type)?;
                expect_number(right_type)?;
                let result = match (left_type, right_type) {
                    (None, _) | (_, None) => None,
                    (Some(Type::Integer), Some(Type::Integer)) => Some(Type::Integer),
                    _ => Some(Type::Real),
                };
                let (left, right) = (Box::new(bound_left), Box::new(bound_right));
                (Expression::Arithmetic(*operator, left, right), result)
            }
            Syntax::Between(value, low, high) => {
                let (bound, value_type) = bind(value)?;
                let ((bound_low, low_type), (bound_high, high_type)) = (bind(low)?, bind(high)?);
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
                let (bound, value_type) = bind(value)?;
                let list = list.iter().map(|item| {
                    let (bound_item, item_type) = bind(item)?;
                    self.learn(value, item_type);
                    self.learn(item, value_type);
                    expect_comparable(value_type, item_type)?;
                    Ok(bound_item)
                });
                let list = list.collect::<Result<_>>()?;
                (Expression::In(Box::new(bound), list), Some(Type::Boolean))
            }
            Syntax::Cast(value, to, max_length) => {
                let (bound, found) = bind(value)?;
                self.learn(value, Some(*to));
                if let Some(found) = found.filter(|found| !can_cast(*found, *to)) {
                    return invalid(&format!("cannot convert {found} to {to}"));
                }
                (
                    Expression::Cast(Box::new(bound), *to, *max_length),
                    Some(*to),
                )
            }
            Syntax::Absolute(value) => {
                let (value, found) = bind(value)?;
                expect_number(found)?;
                (Expression::Absolute(Box::new(value)), found)
            }
            Syntax::NullIf(value, other) => {
                let (bound, found) = bind(value)?;
                let (bound_other, other_type) = bind(other)?;
                self.learn(value, other_type);
                self.learn(other, found);
                expect_comparable(found, other_type)?;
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
                let bound = operand.as_deref().map(bind).transpose()?;
                let (bound, operand_type) = bound.unzip();
                let conditions = branches.iter().map(|(when, _)| {
                    let (bound, found) = bind(when)?;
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
            } => {
                let argument = argument.as_deref();
                return self.aggregate(*function, argument, *distinct, depth);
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
                return Ok(Expression::Column(column.column));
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
    /// Integers become reals if there are both.
    fn with_one_type<'e>(
        &self,
        all: impl Iterator<Item = &'e syntax::Expression> + Clone,
        depth: usize,
        what: &str,
    ) -> Result<(Vec<Expression>, Option<Type>)> {
        let bound = all.clone().map(|each| self.bind(each, depth + 1));
        let bound: Vec<_> = bound.collect::<Result<_>>()?;
        let mut common = None;
        for (_, found) in &bound {
            common = match (common, *found) {
                (None, one) | (one, None) => one,
                (Some(one), Some(other)) if one == other => Some(one),
                (Some(Type::Integer | Type::Real), Some(Type::Integer | Type::Real)) => {
                    Some(Type::Real)
                }
                (Some(one), Some(other)) => {
                    return invalid(&format!("{what} cannot be both {one} and {other}"));
                }
            };
        }
        all.for_each(|each| self.learn(each, common));
        let converted = bound
            .into_iter()
            .map(|(bound, found)| match (found, common) {
                (Some(Type::Integer), Some(Type::Real)) => {
                    Expression::Cast(Box::new(bound), Type::Real, None).fold()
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
        let result = match function {
            Function::Count => Some(Type::Integer),
            Function::Min | Function::Max => found,
            Function::Sum | Function::Average => {
                expect_number(found)?;
                match function {
                    Function::Average => Some(Type::Real),
                    _ => found,
                }
            }
        };
        let aggregate = Aggregate {
            function,
            argument,
            distinct,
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
        if let Some((index, column)) = find_column(self.tables, table, name)? {
            return Ok((Expression::Column(index), Some(column.column_type)));
        }
        let outer = match self.parameters {
            Parameters::Values(inputs) => inputs.outer_column(table, name),
            Parameters::Types { outside, .. } => {
                let found = outside.map(|outside| outside.find(table, name));
                let column_type = found.transpose()?.flatten();
                column_type.map(|found| (Expression::Constant(Value::Null), Some(found)))
            }
        };
        outer.ok_or_else(|| {
            let table = table.map(|table| format!("{table}."));
            Error::ColumnNotFound(format!("{}{name}", table.unwrap_or_default()))
        })
    }
}

impl Outside<'_> {
    /// Returns the type of a column of the closest query that has it.
    fn find(&self, table: Option<&str>, name: &str) -> Result<Option<Type>> {
        for (level, tables) in self.around.iter().enumerate() {
            let Some((index, column)) = find_column(tables, table, name)? else {
                continue;
            };
            let mut used = self.used.borrow_mut();
            if !used.iter().any(|known| known.is_called(table, name)) {
                used.push(OuterColumn {
                    table: table.map(str::to_owned),
                    name: name.to_owned(),
                    level,
                    column: index,
                    column_type: column.column_type,
                });
            }
            return Ok(Some(column.column_type));
        }
        Ok(None)
    }
}

/// Returns a column and its position in a row that has those of all tables.
fn find_column<'a>(
    tables: &[ScopeTable<'a>],
    table: Option<&str>,
    name: &str,
) -> Result<Option<(usize, &'a Column)>> {
    let is_meant =
        |each: &&ScopeTable<'_>| table.is_none_or(|table| table.eq_ignore_ascii_case(each.name));
    let found = tables.iter().filter(is_meant).filter_map(|table| {
        let mut columns = table.table.columns.iter().enumerate();
        let found = columns.find(|(_, column)| column.is_called(name));
        found.map(|(index, column)| (table.start + index, column))
    });
    let mut found = found.fuse();
    let first = found.next();
    if found.next().is_some() {
        return invalid(&format!("column {name} is in more than one table"));
    }
    Ok(first)
}

/// Checks that values of type `found` can be stored in the column.
pub fn expect_type_of(column: &Column, found: Option<Type>) -> Result<()> {
    match (column.column_type, found) {
        (_, None) | (Type::Real, Some(Type::Integer)) => Ok(()),
        (expected, Some(found)) if expected == found => Ok(()),
        _ => Err(Error::WrongType(column.name.clone())),
    }
}

fn all_columns<'a>(table: &'a ScopeTable<'_>) -> impl Iterator<Item = Output> + 'a {
    let columns = table.table.visible_columns().iter().enumerate();
    columns.map(|(index, column)| Output {
        name: column.name.clone(),
        is_alias: false,
        expression: Expression::Column(table.start + index),
        value_type: Some(column.column_type),
    })
}

/// Calculates an expression that has no row to take columns from.
pub fn evaluate(expression: &syntax::Expression, inputs: Inputs<'_>) -> Result<Value> {
    let scope = Scope {
        tables: &[],
        parameters: Parameters::Values(inputs),
        aggregates: None,
        applied: None,
    };
    scope.value(expression)
}

/// Returns the column of the result with this number, if the expression is one.
fn by_number(
    expression: &syntax::Expression,
    outputs: &[Output],
    what: &str,
) -> Result<Option<Expression>> {
    let syntax::Expression::Constant(Value::Integer(number)) = expression else {
        return Ok(None);
    };
    let index = usize::try_from(*number).ok().and_then(|n| n.checked_sub(1));
    match index.and_then(|index| outputs.get(index)) {
        Some(output) => Ok(Some(output.expression.clone())),
        None => invalid(&format!("{what} {number} is not a column of the result")),
    }
}

fn by_alias(expression: &syntax::Expression, outputs: &[Output]) -> Option<Expression> {
    let syntax::Expression::Column { table: None, name } = expression else {
        return None;
    };
    let mut aliases = outputs.iter().filter(|output| output.is_alias);
    let found = aliases.find(|output| output.name.eq_ignore_ascii_case(name));
    found.map(|output| output.expression.clone())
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
        None | Some(Type::Integer | Type::Real) => Ok(()),
        Some(found) => invalid(&format!("cannot calculate with {found}")),
    }
}

fn expect_comparable(left: Option<Type>, right: Option<Type>) -> Result<()> {
    use Type::{Integer, Real};

    match (left, right) {
        (None, _) | (_, None) | (Some(Integer), Some(Real)) | (Some(Real), Some(Integer)) => Ok(()),
        (Some(left), Some(right)) if left == right => Ok(()),
        (Some(left), Some(right)) => invalid(&format!("cannot compare {left} with {right}")),
    }
}
