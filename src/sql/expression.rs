//! Expressions that are ready to be calculated for a row.

use std::{borrow::Cow, cmp::Ordering};

use super::syntax::{Arithmetic, Comparison};
use crate::{Error, Result, relational::Value};

/// The types of all parts were checked before.
#[derive(Clone, Debug, PartialEq)]
pub enum Expression {
    Constant(Value),
    /// A column of the row, by its position.
    Column(usize),
    Not(Box<Expression>),
    Negate(Box<Expression>),
    IsNull(Box<Expression>),
    And(Vec<Expression>),
    Or(Vec<Expression>),
    Compare(Comparison, Box<Expression>, Box<Expression>),
    Arithmetic(Arithmetic, Box<Expression>, Box<Expression>),
    Between(Box<Expression>, Box<Expression>, Box<Expression>),
    In(Box<Expression>, Vec<Expression>),
}

impl Expression {
    /// Calculates the value for a row.
    ///
    /// NULL stands for an unknown value, so most operations with it are NULL. But
    /// `NULL AND false` is false, as this is so whatever the unknown value is.
    #[inline]
    pub fn evaluate<'v>(&'v self, row: &'v [Value]) -> Result<Cow<'v, Value>> {
        match self {
            Expression::Constant(value) => Ok(Cow::Borrowed(value)),
            Expression::Column(index) => Ok(Cow::Borrowed(&row[*index])),
            _ => self.calculate(row).map(Cow::Owned),
        }
    }

    fn calculate(&self, row: &[Value]) -> Result<Value> {
        Ok(match self {
            Expression::Negate(value) => match &*value.evaluate(row)? {
                Value::Integer(value) => Value::Integer(value.checked_neg().ok_or(TOO_LARGE)?),
                Value::Real(value) => Value::Real(-value),
                _ => Value::Null,
            },
            Expression::Arithmetic(operator, left, right) => {
                calculate(*operator, &*left.evaluate(row)?, &*right.evaluate(row)?)?
            }
            condition => condition.is_true(row)?.map_or(Value::Null, Value::Boolean),
        })
    }

    /// Calculates a condition. `None` means NULL.
    pub fn is_true(&self, row: &[Value]) -> Result<Option<bool>> {
        Ok(match self {
            Expression::Not(value) => value.is_true(row)?.map(|value| !value),
            Expression::IsNull(value) => Some(*value.evaluate(row)? == Value::Null),
            Expression::And(all) => any(all, row, false)?,
            Expression::Or(all) => any(all, row, true)?,
            Expression::Compare(comparison, left, right) => {
                let order = left.evaluate(row)?.compare(&*right.evaluate(row)?);
                order.map(|order| comparison.accepts(order))
            }
            Expression::Between(value, low, high) => {
                let value = value.evaluate(row)?;
                let above = value.compare(&*low.evaluate(row)?).map(Ordering::is_ge);
                let below = value.compare(&*high.evaluate(row)?).map(Ordering::is_le);
                match (above, below) {
                    (Some(false), _) | (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                }
            }
            Expression::In(value, list) => {
                let value = value.evaluate(row)?;
                let mut result = Some(false);
                for item in list {
                    match value.compare(&*item.evaluate(row)?) {
                        Some(Ordering::Equal) => return Ok(Some(true)),
                        Some(_) => {}
                        None => result = None,
                    }
                }
                result
            }
            Expression::Constant(_)
            | Expression::Column(_)
            | Expression::Negate(_)
            | Expression::Arithmetic(..) => match *self.evaluate(row)? {
                Value::Boolean(value) => Some(value),
                _ => None,
            },
        })
    }

    /// Sets `used` to true for each column that is in the expression.
    pub fn find_columns(&self, used: &mut [bool]) {
        match self {
            Expression::Constant(_) => {}
            Expression::Column(column) => used[*column] = true,
            Expression::Not(value) | Expression::Negate(value) | Expression::IsNull(value) => {
                value.find_columns(used);
            }
            Expression::And(all) | Expression::Or(all) => {
                all.iter().for_each(|part| part.find_columns(used));
            }
            Expression::Compare(_, left, right) | Expression::Arithmetic(_, left, right) => {
                left.find_columns(used);
                right.find_columns(used);
            }
            Expression::Between(value, low, high) => {
                value.find_columns(used);
                low.find_columns(used);
                high.find_columns(used);
            }
            Expression::In(value, list) => {
                value.find_columns(used);
                list.iter().for_each(|item| item.find_columns(used));
            }
        }
    }

    /// Replaces the parts that this expression directly consists of.
    pub fn map_parts(self, replace: &mut impl FnMut(Self) -> Result<Self>) -> Result<Self> {
        let mut one = |part: Box<Self>| replace(*part).map(Box::new);
        Ok(match self {
            Expression::Constant(_) | Expression::Column(_) => self,
            Expression::Not(value) => Expression::Not(one(value)?),
            Expression::Negate(value) => Expression::Negate(one(value)?),
            Expression::IsNull(value) => Expression::IsNull(one(value)?),
            Expression::And(all) => {
                Expression::And(all.into_iter().map(replace).collect::<Result<_>>()?)
            }
            Expression::Or(all) => {
                Expression::Or(all.into_iter().map(replace).collect::<Result<_>>()?)
            }
            Expression::Compare(comparison, left, right) => {
                Expression::Compare(comparison, one(left)?, one(right)?)
            }
            Expression::Arithmetic(operator, left, right) => {
                Expression::Arithmetic(operator, one(left)?, one(right)?)
            }
            Expression::Between(value, low, high) => {
                Expression::Between(one(value)?, one(low)?, one(high)?)
            }
            Expression::In(value, list) => {
                let value = one(value)?;
                Expression::In(value, list.into_iter().map(replace).collect::<Result<_>>()?)
            }
        })
    }

    /// Replaces an expression that only has constants with its value. If it has none,
    /// as in `1 / 0`, the error should only happen when a row needs it.
    pub fn fold(self) -> Self {
        let is_constant = |part: &Self| matches!(part, Expression::Constant(_));
        let can_fold = match &self {
            Expression::Constant(_) | Expression::Column(_) => false,
            Expression::Not(value) | Expression::Negate(value) | Expression::IsNull(value) => {
                is_constant(value)
            }
            Expression::And(all) | Expression::Or(all) => all.iter().all(is_constant),
            Expression::Compare(_, left, right) | Expression::Arithmetic(_, left, right) => {
                is_constant(left) && is_constant(right)
            }
            Expression::Between(value, low, high) => {
                is_constant(value) && is_constant(low) && is_constant(high)
            }
            Expression::In(value, list) => is_constant(value) && list.iter().all(is_constant),
        };
        let value = match can_fold {
            true => self.evaluate(&[]).ok().map(Cow::into_owned),
            false => None,
        };
        value.map_or(self, Expression::Constant)
    }
}

/// Returns `wanted` if any of the conditions is that, and otherwise NULL if any is
/// NULL. Does not calculate more of them than needed.
fn any(conditions: &[Expression], row: &[Value], wanted: bool) -> Result<Option<bool>> {
    let mut result = Some(!wanted);
    for condition in conditions {
        match condition.is_true(row)? {
            Some(value) if value == wanted => return Ok(Some(wanted)),
            Some(_) => {}
            None => result = None,
        }
    }
    Ok(result)
}

impl Comparison {
    /// Returns the same comparison with both sides swapped.
    pub fn reversed(self) -> Self {
        match self {
            Comparison::Less => Comparison::Greater,
            Comparison::LessOrEqual => Comparison::GreaterOrEqual,
            Comparison::Greater => Comparison::Less,
            Comparison::GreaterOrEqual => Comparison::LessOrEqual,
            same => same,
        }
    }

    #[inline]
    fn accepts(self, order: Ordering) -> bool {
        match self {
            Comparison::Equal => order.is_eq(),
            Comparison::NotEqual => order.is_ne(),
            Comparison::Less => order.is_lt(),
            Comparison::LessOrEqual => order.is_le(),
            Comparison::Greater => order.is_gt(),
            Comparison::GreaterOrEqual => order.is_ge(),
        }
    }
}

const TOO_LARGE: Error = Error::Calculation("the result is too large for an integer");

fn calculate(operator: Arithmetic, left: &Value, right: &Value) -> Result<Value> {
    let (left, right) = match (left, right) {
        (Value::Integer(left), Value::Integer(right)) => {
            return calculate_integer(operator, *left, *right).map(Value::Integer);
        }
        (Value::Real(left), Value::Real(right)) => (*left, *right),
        (Value::Integer(left), Value::Real(right)) => (*left as f64, *right),
        (Value::Real(left), Value::Integer(right)) => (*left, *right as f64),
        _ => return Ok(Value::Null),
    };
    Ok(Value::Real(match operator {
        Arithmetic::Add => left + right,
        Arithmetic::Subtract => left - right,
        Arithmetic::Multiply => left * right,
        Arithmetic::Divide | Arithmetic::Remainder if right == 0.0 => return Err(BY_ZERO),
        Arithmetic::Divide => left / right,
        Arithmetic::Remainder => left % right,
    }))
}

const BY_ZERO: Error = Error::Calculation("division by zero");

fn calculate_integer(operator: Arithmetic, left: i64, right: i64) -> Result<i64> {
    let result = match operator {
        Arithmetic::Add => left.checked_add(right),
        Arithmetic::Subtract => left.checked_sub(right),
        Arithmetic::Multiply => left.checked_mul(right),
        Arithmetic::Divide | Arithmetic::Remainder if right == 0 => return Err(BY_ZERO),
        Arithmetic::Divide => left.checked_div(right),
        // This overflows only for the smallest integer and -1, where it is 0.
        Arithmetic::Remainder => Some(left.wrapping_rem(right)),
    };
    result.ok_or(TOO_LARGE)
}
