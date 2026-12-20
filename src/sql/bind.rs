//! Finds the columns that a statement refers to, and checks all types.

use super::{
    expression::Expression,
    syntax::{self, MAX_DEPTH, SelectItem},
};
use crate::{
    Error, Result,
    relational::{Column, Table, Type, Value},
};

/// What an expression can refer to.
pub struct Scope<'a> {
    /// A table, and how it is called in the statement.
    pub table: Option<(&'a Table, &'a str)>,
    pub parameters: &'a [Value],
}

/// An expression with its type. `None` means that it is always NULL, which fits
/// every type.
type Typed = (Expression, Option<Type>);

/// A column of the result.
pub struct Output {
    pub name: String,
    pub is_alias: bool,
    pub expression: Expression,
}

impl Scope<'_> {
    pub fn condition(&self, expression: &syntax::Expression) -> Result<Expression> {
        let (bound, found) = self.bind(expression, 0)?;
        expect(found, Type::Boolean, "a condition")?;
        Ok(bound)
    }

    pub fn expression(&self, expression: &syntax::Expression) -> Result<Expression> {
        Ok(self.bind(expression, 0)?.0)
    }

    /// Binds the new value for a column of the table.
    pub fn assigned(&self, expression: &syntax::Expression, column: &Column) -> Result<Expression> {
        let (bound, found) = self.bind(expression, 0)?;
        match (column.column_type, found) {
            (_, None) | (Type::Real, Some(Type::Integer)) => Ok(bound),
            (expected, Some(found)) if expected == found => Ok(bound),
            _ => Err(Error::WrongType(column.name.clone())),
        }
    }

    pub fn outputs(&self, items: &[SelectItem]) -> Result<Vec<Output>> {
        let mut outputs = Vec::new();
        for item in items {
            match item {
                SelectItem::All => {
                    let Some((table, _)) = self.table else {
                        return invalid("SELECT * needs a table");
                    };
                    let columns = table.columns.iter().enumerate();
                    outputs.extend(columns.map(|(index, column)| Output {
                        name: column.name.clone(),
                        is_alias: false,
                        expression: Expression::Column(index),
                    }));
                }
                SelectItem::Expression {
                    expression,
                    name,
                    has_alias,
                } => {
                    let mut name = name.clone();
                    let expression = self.expression(expression)?;
                    if let (Expression::Column(index), false) = (&expression, has_alias)
                        && let Some((table, _)) = self.table
                    {
                        name = table.columns[*index].name.clone();
                    }
                    outputs.push(Output {
                        name,
                        is_alias: *has_alias,
                        expression,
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
        match expression {
            syntax::Expression::Constant(Value::Integer(number)) => {
                let index = usize::try_from(*number).ok().and_then(|n| n.checked_sub(1));
                let output = index.and_then(|index| outputs.get(index));
                let output = output.ok_or_else(|| {
                    let reason = format!("ORDER BY {number} is not a column of the result");
                    Error::InvalidQuery(reason)
                })?;
                return Ok(output.expression.clone());
            }
            syntax::Expression::Column { table: None, name } => {
                let mut aliases = outputs.iter().filter(|output| output.is_alias);
                if let Some(output) = aliases.find(|each| each.name.eq_ignore_ascii_case(name)) {
                    return Ok(output.expression.clone());
                }
            }
            _ => {}
        }
        self.expression(expression)
    }

    /// Returns the value of LIMIT or OFFSET.
    pub fn row_count(&self, expression: &syntax::Expression, what: &str) -> Result<usize> {
        let no_row = Scope {
            table: None,
            parameters: self.parameters,
        };
        match *no_row.expression(expression)?.evaluate(&[])? {
            // More rows than fit in memory is as good as no limit.
            Value::Integer(count @ 0..) => Ok(usize::try_from(count).unwrap_or(usize::MAX)),
            _ => invalid(&format!("{what} must be an integer that is not negative")),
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
            Syntax::Parameter(index) => {
                // The caller checked how many there are.
                constant(&self.parameters[*index])
            }
            Syntax::Column { table, name } => self.column(table.as_deref(), name)?,
            Syntax::Not(value) => {
                let (value, found) = bind(value)?;
                expect(found, Type::Boolean, "NOT")?;
                (Expression::Not(Box::new(value)), Some(Type::Boolean))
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
                let ((left, left_type), (right, right_type)) = (bind(left)?, bind(right)?);
                expect_comparable(left_type, right_type)?;
                let (left, right) = (Box::new(left), Box::new(right));
                let compare = Expression::Compare(*comparison, left, right);
                (compare, Some(Type::Boolean))
            }
            Syntax::Arithmetic(operator, left, right) => {
                let ((left, left_type), (right, right_type)) = (bind(left)?, bind(right)?);
                expect_number(left_type)?;
                expect_number(right_type)?;
                let result = match (left_type, right_type) {
                    (None, _) | (_, None) => None,
                    (Some(Type::Integer), Some(Type::Integer)) => Some(Type::Integer),
                    _ => Some(Type::Real),
                };
                let (left, right) = (Box::new(left), Box::new(right));
                (Expression::Arithmetic(*operator, left, right), result)
            }
            Syntax::Between(value, low, high) => {
                let (value, value_type) = bind(value)?;
                let ((low, low_type), (high, high_type)) = (bind(low)?, bind(high)?);
                expect_comparable(value_type, low_type)?;
                expect_comparable(value_type, high_type)?;
                let (value, low, high) = (Box::new(value), Box::new(low), Box::new(high));
                (Expression::Between(value, low, high), Some(Type::Boolean))
            }
            Syntax::In(value, list) => {
                let (value, value_type) = bind(value)?;
                let list = list.iter().map(|item| {
                    let (item, item_type) = bind(item)?;
                    expect_comparable(value_type, item_type)?;
                    Ok(item)
                });
                let list = list.collect::<Result<_>>()?;
                (Expression::In(Box::new(value), list), Some(Type::Boolean))
            }
        })
    }

    fn conditions(&self, all: &[syntax::Expression], depth: usize) -> Result<Vec<Expression>> {
        let bound = all.iter().map(|condition| {
            let (bound, found) = self.bind(condition, depth + 1)?;
            expect(found, Type::Boolean, "AND and OR")?;
            Ok(bound)
        });
        bound.collect()
    }

    fn column(&self, table: Option<&str>, name: &str) -> Result<Typed> {
        let found = self.table.and_then(|(definition, table_name)| {
            let is_this_table = table.is_none_or(|table| table.eq_ignore_ascii_case(table_name));
            let mut columns = definition.columns.iter().enumerate();
            columns.find(|(_, column)| is_this_table && column.name.eq_ignore_ascii_case(name))
        });
        match found {
            Some((index, column)) => Ok((Expression::Column(index), Some(column.column_type))),
            None => {
                let table = table.map(|table| format!("{table}."));
                let name = format!("{}{name}", table.unwrap_or_default());
                Err(Error::ColumnNotFound(name))
            }
        }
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
