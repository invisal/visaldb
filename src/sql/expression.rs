//! Expressions that are ready to be calculated for a row.

use std::{borrow::Cow, cmp::Ordering, sync::Arc};

use super::{
    like::Like,
    pg::functions::{CatalogRef, PgFunction},
    scalar::ScalarFunction,
    search::SearchFunction,
    syntax::{Arithmetic, Comparison},
    text::TextFunction,
    time::TimeFunction,
};
use crate::{
    Error, Result,
    relational::{
        Column, Date, Decimal, Json, Jsonb, Rounding, Size, Timestamp, Type, Uuid, Value, cut_text,
        json_as_text, read_blob, remove_spaces, show_blob, show_real,
    },
};

/// The types of all parts were checked before.
#[derive(Clone, Debug, PartialEq)]
pub enum Expression {
    Constant(Value),
    /// A column of the row, by its position.
    Column(usize),
    /// Another one for each row.
    RandomUuid,
    /// The result of a subquery that has to run for each row. The planner replaces this with
    /// a column.
    Subquery(usize),
    /// A column of the query around a subquery that is planned for all rows at once. The
    /// planner takes these out.
    Outer(usize),
    /// What `row_number()` counts, by its position in the plan. It is NULL until all rows are
    /// there.
    RowNumber(usize),
    Not(Box<Expression>),
    Negate(Box<Expression>),
    IsNull(Box<Expression>),
    And(Vec<Expression>),
    Or(Vec<Expression>),
    Compare(Comparison, Box<Expression>, Box<Expression>),
    Arithmetic(Arithmetic, Box<Expression>, Box<Expression>),
    Between(Box<Expression>, Box<Expression>, Box<Expression>),
    In(Box<Expression>, Vec<Expression>),
    /// A text and a pattern.
    Like(Box<Expression>, Box<Expression>, Like),
    InList(Box<Expression>, Arc<List>),
    Cast(Box<Expression>, Type, Size),
    Case(Box<Case>),
    Coalesce(Vec<Expression>),
    NullIf(Box<Expression>, Box<Expression>),
    Absolute(Box<Expression>),
    /// A calculation with one time, see `time.rs`.
    Time(TimeFunction, Box<Expression>),
    /// `||` or a function for texts.
    Text(TextFunction, Vec<Expression>),
    /// A function for numbers or for the parts of a time, or `greatest` or `least`.
    Scalar(ScalarFunction, Vec<Expression>),
    /// A function of PostgreSQL, with the catalog if it reads it.
    Pg(PgFunction, Vec<Expression>, Option<CatalogRef>),
    /// A function of full-text search, or `@@`.
    Search(SearchFunction, Vec<Expression>),
    /// A member of a JSON object or array, by its name or position.
    Member(Box<Expression>, Box<Expression>),
    /// Like `Member`, but as a text.
    MemberText(Box<Expression>, Box<Expression>),
}

/// The values that a subquery found.
#[derive(Debug, PartialEq)]
pub struct List {
    /// Sorted, and without duplicates and NULL. All have the same type.
    pub values: Vec<Value>,
    pub has_null: bool,
}

impl List {
    pub fn new(mut values: Vec<Value>) -> Self {
        let count = values.len();
        values.retain(|value| *value != Value::Null);
        let has_null = values.len() < count;
        values.sort_unstable_by(|a, b| a.compare(b).unwrap_or(Ordering::Equal));
        values.dedup_by(|a, b| a.compare(b) == Some(Ordering::Equal));
        Self { values, has_null }
    }

    /// Returns the list with each text as a CHAR has it.
    pub fn as_character(&self) -> Self {
        let values = self.values.iter().cloned().map(|mut value| {
            if let Value::Text(text) = &mut value {
                remove_spaces(text);
            }
            value
        });
        Self {
            has_null: self.has_null,
            ..Self::new(values.collect())
        }
    }

    /// Returns whether the value is in the list, or `None` if a NULL makes this unknown.
    pub fn contains(&self, value: &Value) -> Option<bool> {
        if self.values.is_empty() && !self.has_null {
            return Some(false); // Also for NULL.
        }
        if *value == Value::Null {
            return None;
        }
        let compare = |each: &Value| each.compare(value).unwrap_or(Ordering::Less);
        match self.values.binary_search_by(compare) {
            Ok(_) => Some(true),
            Err(_) if self.has_null => None,
            Err(_) => Some(false),
        }
    }
}

/// See `syntax::Expression::Case`.
#[derive(Clone, Debug, PartialEq)]
pub struct Case {
    pub operand: Option<Expression>,
    pub branches: Vec<(Expression, Expression)>,
    pub otherwise: Expression,
}

impl Expression {
    /// Returns the receipt of a message, for a queue whose columns start at this position of
    /// the row: what the column `receipt` of a queue stands for.
    pub fn receipt(start: usize) -> Self {
        use crate::relational::queue::{ID, VISIBLE_AT};

        let columns = [VISIBLE_AT, ID].map(|column| Expression::Column(start + column));
        Expression::Scalar(ScalarFunction::Receipt, columns.to_vec())
    }

    /// Returns the value if nothing has to be calculated for it: a column, or a constant.
    /// Most of what is evaluated for each row is one of these, and this way it needs nothing
    /// that can fail, or that has to be dropped.
    #[inline]
    pub fn plain<'v>(&'v self, row: &'v [Value]) -> Option<&'v Value> {
        match self {
            Expression::Constant(value) => Some(value),
            Expression::Column(index) => Some(&row[*index]),
            _ => None,
        }
    }

    /// Calculates the value for a row.
    ///
    /// NULL stands for an unknown value, so most operations with it are NULL. But
    /// `NULL AND false` is false, as this is so whatever the unknown value is.
    #[inline]
    pub fn evaluate<'v>(&'v self, row: &'v [Value]) -> Result<Cow<'v, Value>> {
        match self {
            Expression::Constant(value) => Ok(Cow::Borrowed(value)),
            Expression::Column(index) => Ok(Cow::Borrowed(&row[*index])),
            Expression::RandomUuid => Ok(Cow::Owned(Value::Uuid(Uuid::random()?))),
            Expression::RowNumber(_) => Ok(Cow::Owned(Value::Null)),
            Expression::Case(_) | Expression::Coalesce(_) | Expression::NullIf(..) => {
                self.choose(row)
            }
            _ => self.calculate(row).map(Cow::Owned),
        }
    }

    /// Returns the value of one of the parts. Calculates no more of them than needed, so
    /// that a condition can prevent an error in another part.
    fn choose<'v>(&'v self, row: &'v [Value]) -> Result<Cow<'v, Value>> {
        const NULL: Cow<'_, Value> = Cow::Owned(Value::Null);
        match self {
            Expression::Case(case) => {
                let operand = case.operand.as_ref();
                let operand = operand.map(|operand| operand.evaluate(row)).transpose()?;
                for (when, then) in &case.branches {
                    let is_met = match &operand {
                        Some(operand) => {
                            operand.compare(&*when.evaluate(row)?) == Some(Ordering::Equal)
                        }
                        None => when.is_true(row)? == Some(true),
                    };
                    if is_met {
                        return then.evaluate(row);
                    }
                }
                case.otherwise.evaluate(row)
            }
            Expression::Coalesce(all) => {
                for value in all {
                    let value = value.evaluate(row)?;
                    if *value != Value::Null {
                        return Ok(value);
                    }
                }
                Ok(NULL)
            }
            Expression::NullIf(value, other) => {
                let value = value.evaluate(row)?;
                match value.compare(&*other.evaluate(row)?) {
                    Some(Ordering::Equal) => Ok(NULL),
                    _ => Ok(value),
                }
            }
            _ => self.evaluate(row),
        }
    }

    fn calculate(&self, row: &[Value]) -> Result<Value> {
        Ok(match self {
            // The planner replaced all that can be used.
            Expression::Subquery(_) | Expression::Outer(_) => {
                return Err(Error::Unsupported("a subquery in this place".into()));
            }
            Expression::Negate(value) => match &*value.evaluate(row)? {
                Value::Integer(value) => Value::Integer(value.checked_neg().ok_or(TOO_LARGE)?),
                Value::Real(value) => Value::Real(-value),
                Value::Decimal(value) => Value::Decimal(value.negated()),
                _ => Value::Null,
            },
            Expression::Absolute(value) => match &*value.evaluate(row)? {
                Value::Integer(value) => Value::Integer(value.checked_abs().ok_or(TOO_LARGE)?),
                Value::Real(value) => Value::Real(value.abs()),
                Value::Decimal(value) => Value::Decimal(value.absolute()),
                _ => Value::Null,
            },
            Expression::Time(function, value) => function.apply(&*value.evaluate(row)?)?,
            Expression::Member(value, key) => {
                let (value, key) = (value.evaluate(row)?, key.evaluate(row)?);
                match &*value {
                    Value::Json(value) => value.get(&key).map_or(Value::Null, Value::Json),
                    Value::Jsonb(value) => value.get(&key).map_or(Value::Null, Value::Jsonb),
                    _ => Value::Null,
                }
            }
            Expression::MemberText(value, key) => {
                let (value, key) = (value.evaluate(row)?, key.evaluate(row)?);
                let found = match &*value {
                    Value::Json(value) => value.get(&key),
                    Value::Jsonb(value) => value.get(&key).map(Json::from),
                    _ => None,
                };
                match found {
                    Some(found) if found.as_str() != "null" => {
                        let text = json_as_text(found.as_str());
                        Value::Text(text.ok_or_else(|| Error::InvalidText {
                            text: found.as_str().to_owned(),
                            expected: Type::Text,
                        })?)
                    }
                    _ => Value::Null,
                }
            }
            Expression::Text(function, arguments) => {
                let arguments = arguments.iter().map(|each| each.evaluate(row));
                function.call(&arguments.collect::<Result<Vec<_>>>()?)?
            }
            Expression::Scalar(function, arguments) => {
                let arguments = arguments.iter().map(|each| each.evaluate(row));
                function.call(&arguments.collect::<Result<Vec<_>>>()?)?
            }
            Expression::Pg(function, arguments, catalog) => {
                let arguments = arguments
                    .iter()
                    .map(|each| Ok(each.evaluate(row)?.into_owned()));
                let arguments = arguments.collect::<Result<Vec<_>>>()?;
                function.call(&arguments, catalog.as_ref().map(|catalog| &*catalog.0))?
            }
            Expression::Search(function, arguments) => function.call(arguments, row)?,
            Expression::Cast(value, to, size) => cast(value.evaluate(row)?, *to, *size)?,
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
                // Most conditions compare a column with a value, and are checked for each
                // row. These need nothing that can fail or that has to be dropped.
                if let (Some(left), Some(right)) = (left.plain(row), right.plain(row))
                    && let Some(order) = left.compare(right)
                {
                    return Ok(Some(comparison.accepts(order)));
                }
                let (left, right) = (left.evaluate(row)?, right.evaluate(row)?);
                match (left.compare(&right), comparison) {
                    (Some(order), comparison) => Some(comparison.accepts(order)),
                    (None, Comparison::Distinct | Comparison::NotDistinct) => {
                        let is_same = *left == Value::Null && *right == Value::Null;
                        Some(is_same == (*comparison == Comparison::NotDistinct))
                    }
                    (None, _) => None,
                }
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
            Expression::Like(value, pattern, like) => {
                match (&*value.evaluate(row)?, &*pattern.evaluate(row)?) {
                    (Value::Text(text), Value::Text(pattern)) => Some(like.matches(text, pattern)?),
                    _ => None,
                }
            }
            Expression::InList(value, list) => list.contains(&*value.evaluate(row)?),
            Expression::Constant(_)
            | Expression::Column(_)
            | Expression::RandomUuid
            | Expression::Subquery(_)
            | Expression::Outer(_)
            | Expression::RowNumber(_)
            | Expression::Negate(_)
            | Expression::Arithmetic(..)
            | Expression::Cast(..)
            | Expression::Case(_)
            | Expression::Coalesce(_)
            | Expression::NullIf(..)
            | Expression::Member(..)
            | Expression::MemberText(..)
            | Expression::Text(..)
            | Expression::Scalar(..)
            | Expression::Search(..)
            | Expression::Pg(..)
            | Expression::Time(..)
            | Expression::Absolute(_) => match *self.evaluate(row)? {
                Value::Boolean(value) => Some(value),
                _ => None,
            },
        })
    }

    /// Calls `visit` for each part that this expression directly consists of.
    fn for_each_part<'e>(&'e self, visit: &mut impl FnMut(&'e Self)) {
        match self {
            Expression::Constant(_)
            | Expression::Column(_)
            | Expression::RandomUuid
            | Expression::Subquery(_)
            | Expression::Outer(_)
            | Expression::RowNumber(_) => {}
            Expression::Not(value)
            | Expression::Negate(value)
            | Expression::IsNull(value)
            | Expression::InList(value, _)
            | Expression::Cast(value, ..)
            | Expression::Time(_, value)
            | Expression::Absolute(value) => visit(value),
            Expression::And(all)
            | Expression::Or(all)
            | Expression::Coalesce(all)
            | Expression::Text(_, all)
            | Expression::Scalar(_, all)
            | Expression::Search(_, all)
            | Expression::Pg(_, all, _) => {
                all.iter().for_each(visit);
            }
            Expression::Compare(_, left, right)
            | Expression::Arithmetic(_, left, right)
            | Expression::Member(left, right)
            | Expression::MemberText(left, right)
            | Expression::Like(left, right, _)
            | Expression::NullIf(left, right) => {
                visit(left);
                visit(right);
            }
            Expression::Between(value, low, high) => {
                visit(value);
                visit(low);
                visit(high);
            }
            Expression::In(value, list) => {
                visit(value);
                list.iter().for_each(visit);
            }
            Expression::Case(case) => {
                case.operand.iter().for_each(&mut *visit);
                for (when, then) in &case.branches {
                    visit(when);
                    visit(then);
                }
                visit(&case.otherwise);
            }
        }
    }

    /// Sets `used` to true for each column that is in the expression.
    pub fn find_columns(&self, used: &mut [bool]) {
        match self {
            Expression::Column(column) => used[*column] = true,
            _ => self.for_each_part(&mut |part| part.find_columns(used)),
        }
    }

    /// Like `find_columns`, but for subqueries.
    pub fn find_subqueries(&self, used: &mut [bool]) {
        match self {
            Expression::Subquery(position) => used[*position] = true,
            _ => self.for_each_part(&mut |part| part.find_subqueries(used)),
        }
    }

    pub fn has_subquery(&self) -> bool {
        self.has(&|part| matches!(part, Expression::Subquery(_)))
    }

    pub fn has_outer(&self) -> bool {
        self.has(&|part| matches!(part, Expression::Outer(_)))
    }

    pub fn has_columns(&self) -> bool {
        self.has(&|part| matches!(part, Expression::Column(_)))
    }

    pub fn has_row_number(&self) -> bool {
        self.has(&|part| matches!(part, Expression::RowNumber(_)))
    }

    /// Returns whether it can be another value each time, for the same row.
    pub fn is_random(&self) -> bool {
        let is_random = |part: &Self| {
            matches!(
                part,
                Expression::RandomUuid | Expression::Scalar(ScalarFunction::Random, _)
            )
        };
        self.has(&is_random)
    }

    fn has(&self, is_wanted: &impl Fn(&Self) -> bool) -> bool {
        let mut has = is_wanted(self);
        self.for_each_part(&mut |part| has = has || part.has(is_wanted));
        has
    }

    /// Replaces the parts that have no parts themselves.
    pub fn replace_leaves(self, replace: &mut impl FnMut(Self) -> Self) -> Self {
        self.try_replace_leaves(replace)
            .expect("replacing has no errors")
    }

    fn try_replace_leaves(self, replace: &mut impl FnMut(Self) -> Self) -> Result<Self> {
        match self {
            Expression::Constant(_)
            | Expression::Column(_)
            | Expression::RandomUuid
            | Expression::Subquery(_)
            | Expression::Outer(_)
            | Expression::RowNumber(_) => Ok(replace(self)),
            other => other.map_parts(&mut |part| part.try_replace_leaves(replace)),
        }
    }

    /// Replaces the parts that this expression directly consists of.
    pub fn map_parts(self, replace: &mut impl FnMut(Self) -> Result<Self>) -> Result<Self> {
        let mut one = |part: Box<Self>| replace(*part).map(Box::new);
        Ok(match self {
            Expression::Constant(_)
            | Expression::Column(_)
            | Expression::RandomUuid
            | Expression::Subquery(_)
            | Expression::Outer(_)
            | Expression::RowNumber(_) => self,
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
            Expression::InList(value, list) => Expression::InList(one(value)?, list),
            Expression::Cast(value, to, size) => Expression::Cast(one(value)?, to, size),
            Expression::Absolute(value) => Expression::Absolute(one(value)?),
            Expression::Time(function, value) => Expression::Time(function, one(value)?),
            Expression::NullIf(value, other) => Expression::NullIf(one(value)?, one(other)?),
            Expression::Like(value, pattern, like) => {
                Expression::Like(one(value)?, one(pattern)?, like)
            }
            Expression::Member(value, key) => Expression::Member(one(value)?, one(key)?),
            Expression::MemberText(value, key) => Expression::MemberText(one(value)?, one(key)?),
            Expression::Text(function, all) => {
                let all = all.into_iter().map(replace);
                Expression::Text(function, all.collect::<Result<_>>()?)
            }
            Expression::Scalar(function, all) => {
                let all = all.into_iter().map(replace);
                Expression::Scalar(function, all.collect::<Result<_>>()?)
            }
            Expression::Pg(function, all, catalog) => {
                let all = all.into_iter().map(replace);
                Expression::Pg(function, all.collect::<Result<_>>()?, catalog)
            }
            Expression::Search(function, all) => {
                let all = all.into_iter().map(replace);
                Expression::Search(function, all.collect::<Result<_>>()?)
            }
            Expression::Coalesce(all) => {
                Expression::Coalesce(all.into_iter().map(replace).collect::<Result<_>>()?)
            }
            Expression::Case(case) => {
                let operand = case.operand.map(&mut *replace).transpose()?;
                let branches = case.branches.into_iter();
                let branches = branches.map(|(when, then)| Ok((replace(when)?, replace(then)?)));
                Expression::Case(Box::new(Case {
                    operand,
                    branches: branches.collect::<Result<_>>()?,
                    otherwise: replace(case.otherwise)?,
                }))
            }
        })
    }

    /// Replaces an expression that only has constants with its value. If it has none,
    /// as in `1 / 0`, the error should only happen when a row needs it.
    pub fn fold(self) -> Self {
        let mut can_fold = !matches!(
            self,
            Expression::Constant(_)
                | Expression::Column(_)
                | Expression::RandomUuid
                | Expression::Scalar(ScalarFunction::Random, _)
                | Expression::Subquery(_)
                | Expression::Outer(_)
                | Expression::RowNumber(_)
                // It does something, which must not happen while planning, such as in EXPLAIN.
                | Expression::Pg(PgFunction::StopBackend { .. }, ..)
        );
        self.for_each_part(&mut |part| can_fold &= matches!(part, Expression::Constant(_)));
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
            Comparison::Equal | Comparison::NotDistinct => order.is_eq(),
            Comparison::NotEqual | Comparison::Distinct => order.is_ne(),
            Comparison::Less => order.is_lt(),
            Comparison::LessOrEqual => order.is_le(),
            Comparison::Greater => order.is_gt(),
            Comparison::GreaterOrEqual => order.is_ge(),
        }
    }
}

/// Returns whether a value of one type can be made one of the other.
pub fn can_cast(from: Type, to: Type) -> bool {
    match (from, to) {
        (Type::Uuid, other) | (other, Type::Uuid) => {
            matches!(other, Type::Uuid | Type::Text | Type::Character)
        }
        (Type::Json | Type::Jsonb, other) | (other, Type::Json | Type::Jsonb) => {
            matches!(
                other,
                Type::Json | Type::Jsonb | Type::Text | Type::Character
            )
        }
        (Type::Blob, other) | (other, Type::Blob) => {
            matches!(other, Type::Blob | Type::Text | Type::Character)
        }
        (Type::Timestamp | Type::Date | Type::Instant, other)
        | (other, Type::Timestamp | Type::Date | Type::Instant) => {
            use Type::{Character, Date, Instant, Text, Timestamp};
            matches!(other, Timestamp | Date | Instant | Text | Character)
        }
        (Type::Boolean, Type::Real | Type::Decimal)
        | (Type::Real | Type::Decimal, Type::Boolean) => false,
        _ => true,
    }
}

/// Only for types that `can_cast` accepts.
fn cast(value: Cow<'_, Value>, to: Type, size: Size) -> Result<Value> {
    if to == Type::Decimal {
        return cast_to_decimal(value, size);
    }
    if to.is_integer() && to != Type::Integer {
        return match cast_to(value, Type::Integer) {
            Ok(Value::Integer(number)) if !to.fits(number) => Err(TOO_LARGE),
            Err(Error::InvalidText { text, .. }) => Err(Error::InvalidText { text, expected: to }),
            other => other,
        };
    }
    let is_character = to == Type::Character;
    let mut value = cast_to(value, if is_character { Type::Text } else { to })?;
    if let (Size::Fraction(digits), Value::Timestamp(time) | Value::Instant(time)) =
        (size, &mut value)
    {
        let too_far = Error::Calculation("the time is not from year 1 to 9999");
        *time = time.rounded(digits).ok_or(too_far)?;
    }
    if let Value::Text(text) = &mut value {
        if let Size::Characters(max) = size {
            cut_text(text, max);
        }
        if is_character {
            remove_spaces(text);
        }
    }
    Ok(value)
}

/// Rounds to the scale in `size`, if there is one.
fn cast_to_decimal(value: Cow<'_, Value>, size: Size) -> Result<Value> {
    let number = match &*value {
        Value::Null => return Ok(Value::Null),
        Value::Decimal(value) => *value,
        Value::Integer(value) => Decimal::new(*value, 0),
        Value::Real(value) => Decimal::from_real(*value).ok_or(DOES_NOT_FIT)?,
        Value::Text(text) => {
            let invalid = || Error::InvalidText {
                text: text.clone(),
                expected: Type::Decimal,
            };
            let text = text.trim_ascii();
            match size {
                // The text can have more digits than a number.
                Size::Digits { precision, scale } => {
                    let digits = Decimal::parse(text, scale).ok_or_else(invalid)?;
                    if digits.unsigned_abs() >= 10_u128.pow(precision.into()) {
                        return Err(DOES_NOT_FIT);
                    }
                    Decimal::new(digits, scale)
                }
                _ => match Decimal::parse_exact(text) {
                    Some(number) => number,
                    None if Decimal::parse(text, 0).is_some() => return Err(TOO_MANY_DIGITS),
                    None => return Err(invalid()),
                },
            }
        }
        Value::Boolean(_)
        | Value::Blob(_)
        | Value::Timestamp(_)
        | Value::Date(_)
        | Value::Uuid(_)
        | Value::Json(_)
        | Value::Jsonb(_)
        | Value::Instant(_) => {
            return Err(DOES_NOT_FIT);
        }
    };
    let Size::Digits { precision, scale } = size else {
        return Ok(Value::Decimal(number));
    };
    let digits = number.at_scale(scale, Rounding::Nearest);
    match digits.unsigned_abs() < 10_u128.pow(precision.into()) {
        true => Ok(Value::Decimal(Decimal::new(digits, scale))),
        false => Err(DOES_NOT_FIT),
    }
}

const DOES_NOT_FIT: Error = Error::Calculation("the number does not fit into this DECIMAL");

fn cast_to(value: Cow<'_, Value>, to: Type) -> Result<Value> {
    Ok(match (&*value, to) {
        (Value::Decimal(value), Type::Real) => Value::Real(value.to_real()),
        (Value::Decimal(value), Type::Integer) => {
            let rounded = value.at_scale(0, Rounding::Nearest);
            Value::Integer(i64::try_from(rounded).map_err(|_| TOO_LARGE)?)
        }
        (Value::Decimal(value), Type::Text) => Value::Text(value.to_string()),
        (Value::Integer(value), Type::Real) => Value::Real(*value as f64),
        (Value::Integer(value), Type::Boolean) => Value::Boolean(*value != 0),
        (Value::Integer(value), Type::Text) => Value::Text(value.to_string()),
        (Value::Boolean(value), Type::Integer) => Value::Integer((*value).into()),
        (Value::Boolean(value), Type::Text) => Value::Text(value.to_string()),
        (Value::Real(value), Type::Integer) => {
            // 2^63 is the first one that is too large. Also false for NaN.
            let rounded = value.round_ties_even();
            let limit = -(i64::MIN as f64);
            if !(-limit..limit).contains(&rounded) {
                return Err(TOO_LARGE);
            }
            Value::Integer(rounded as i64)
        }
        (Value::Real(value), Type::Text) => Value::Text(show_real(*value)),
        (Value::Timestamp(value), Type::Text) => Value::Text(value.to_string()),
        (Value::Instant(value), Type::Text) => Value::Text(format!("{value}+00")),
        (Value::Timestamp(value) | Value::Instant(value), Type::Date) => {
            Value::Date(Date::from(*value))
        }
        (Value::Instant(value), Type::Timestamp) => Value::Timestamp(*value),
        (Value::Timestamp(value), Type::Instant) => Value::Instant(*value),
        (Value::Date(value), Type::Instant) => Value::Instant(value.start()),
        (Value::Json(value), Type::Text) => Value::Text(value.as_str().to_owned()),
        (Value::Jsonb(value), Type::Text) => Value::Text(value.as_str().to_owned()),
        (Value::Json(value), Type::Jsonb) => read_literal(value.as_str(), to)?,
        (Value::Jsonb(value), Type::Json) => Value::Json(value.clone().into()),
        (Value::Uuid(value), Type::Text) => Value::Text(value.to_string()),
        (Value::Date(value), Type::Text) => Value::Text(value.to_string()),
        (Value::Date(value), Type::Timestamp) => Value::Timestamp(value.start()),
        (Value::Blob(bytes), Type::Text) => Value::Text(show_blob(bytes)),
        (Value::Text(text), to) if has_literals(to) => read_literal(text, to)?,
        (Value::Text(text), Type::Integer | Type::Real | Type::Boolean) => {
            let value = parse_text(text.trim_ascii(), to)?;
            value.ok_or_else(|| Error::InvalidText {
                text: text.clone(),
                expected: to,
            })?
        }
        _ => value.into_owned(),
    })
}

/// Reads a value for a column from a text of a client.
pub fn read_text(text: String, column: &Column) -> Result<Value> {
    match column.column_type {
        // The column checks the length.
        Type::Text | Type::Character => Ok(Value::Text(text)),
        other => cast(Cow::Owned(Value::Text(text)), other, column.size),
    }
}

/// Returns whether a text in a statement becomes a value of this type if it is used with one.
pub fn has_literals(value_type: Type) -> bool {
    matches!(
        value_type,
        Type::Timestamp
            | Type::Date
            | Type::Instant
            | Type::Blob
            | Type::Uuid
            | Type::Json
            | Type::Jsonb
    )
}

/// Only for types with `has_literals`.
pub fn read_literal(text: &str, value_type: Type) -> Result<Value> {
    let value = match value_type {
        Type::Timestamp => Timestamp::parse(text).map(Value::Timestamp),
        Type::Date => Date::parse(text).map(Value::Date),
        Type::Uuid => Uuid::parse(text).map(Value::Uuid),
        Type::Json => Json::parse(text).map(Value::Json),
        Type::Jsonb => Jsonb::parse(text).map(Value::Jsonb),
        Type::Instant => Timestamp::parse_with_zone(text).map(Value::Instant),
        _ => read_blob(text).map(Value::Blob),
    };
    value.ok_or_else(|| Error::InvalidText {
        text: text.to_owned(),
        expected: value_type,
    })
}

/// Returns `None` if the text is not a value of this type.
fn parse_text(text: &str, to: Type) -> Result<Option<Value>> {
    use std::num::IntErrorKind::{NegOverflow, PosOverflow};

    Ok(match to {
        Type::Integer => match text.parse() {
            Ok(value) => Some(Value::Integer(value)),
            Err(error) if matches!(error.kind(), PosOverflow | NegOverflow) => {
                return Err(TOO_LARGE);
            }
            Err(_) => None,
        },
        Type::Real => match text.parse::<f64>() {
            Ok(value) if value.is_infinite() && text.contains(|c: char| c.is_ascii_digit()) => {
                return Err(Error::Calculation("the number is too large"));
            }
            result => result.ok().map(Value::Real),
        },
        _ => {
            let text = text.to_ascii_lowercase();
            // As many letters as needed to know which one it is.
            let is_start = |word: &str| !text.is_empty() && word.starts_with(&text);
            match text.as_str() {
                "on" | "1" => Some(Value::Boolean(true)),
                "of" | "off" | "0" => Some(Value::Boolean(false)),
                _ if is_start("true") || is_start("yes") => Some(Value::Boolean(true)),
                _ if is_start("false") || is_start("no") => Some(Value::Boolean(false)),
                _ => None,
            }
        }
    })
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
        (Value::Decimal(left), Value::Decimal(right)) => {
            return calculate_decimal(operator, *left, *right);
        }
        (Value::Decimal(left), Value::Integer(right)) => {
            return calculate_decimal(operator, *left, Decimal::new(*right, 0));
        }
        (Value::Integer(left), Value::Decimal(right)) => {
            return calculate_decimal(operator, Decimal::new(*left, 0), *right);
        }
        (Value::Decimal(left), Value::Real(right)) => (left.to_real(), *right),
        (Value::Real(left), Value::Decimal(right)) => (*left, right.to_real()),
        _ => return Ok(Value::Null),
    };
    Ok(Value::Real(match operator {
        Arithmetic::Add => left + right,
        Arithmetic::Subtract => left - right,
        Arithmetic::Multiply => left * right,
        Arithmetic::Divide | Arithmetic::Remainder if right == 0.0 => return Err(BY_ZERO),
        Arithmetic::Divide => left / right,
        Arithmetic::Remainder => left % right,
        // The binder only lets integers have these.
        Arithmetic::BitAnd | Arithmetic::BitOr => return Ok(Value::Null),
    }))
}

const BY_ZERO: Error = Error::Calculation("division by zero");

fn calculate_decimal(operator: Arithmetic, left: Decimal, right: Decimal) -> Result<Value> {
    let result = match operator {
        Arithmetic::Add => left.checked_add(right),
        Arithmetic::Subtract => left.checked_subtract(right),
        Arithmetic::Multiply => left.checked_multiply(right),
        Arithmetic::Divide | Arithmetic::Remainder if right.digits() == 0 => return Err(BY_ZERO),
        Arithmetic::Divide => left.checked_divide(right),
        Arithmetic::Remainder => left.checked_remainder(right),
        Arithmetic::BitAnd | Arithmetic::BitOr => return Ok(Value::Null),
    };
    result.map(Value::Decimal).ok_or(TOO_MANY_DIGITS)
}

pub const TOO_MANY_DIGITS: Error =
    Error::Calculation("the number has more than the 36 digits that a DECIMAL can have");

fn calculate_integer(operator: Arithmetic, left: i64, right: i64) -> Result<i64> {
    let result = match operator {
        Arithmetic::Add => left.checked_add(right),
        Arithmetic::Subtract => left.checked_sub(right),
        Arithmetic::Multiply => left.checked_mul(right),
        Arithmetic::Divide | Arithmetic::Remainder if right == 0 => return Err(BY_ZERO),
        Arithmetic::Divide => left.checked_div(right),
        // This overflows only for the smallest integer and -1, where it is 0.
        Arithmetic::Remainder => Some(left.wrapping_rem(right)),
        Arithmetic::BitAnd => Some(left & right),
        Arithmetic::BitOr => Some(left | right),
    };
    result.ok_or(TOO_LARGE)
}

/// Returns a value as a text, as a cast to TEXT does.
pub fn as_text(value: &Value) -> Option<String> {
    match cast_to(Cow::Borrowed(value), Type::Text) {
        Ok(Value::Text(text)) => Some(text),
        _ => None,
    }
}
