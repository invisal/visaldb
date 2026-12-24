//! Functions in PL/pgSQL, which triggers run.
//!
//! ```text
//! body -> parse -> steps -> call: runs one step after the other
//! ```
//!
//! As in PostgreSQL, only the text of a function is stored. The steps are a tree that is walked,
//! and all expressions and statements in them are normal SQL that can also use the variables of
//! the function, see [`Variables`]. What we do not know is refused when the function is created,
//! so that a function never runs without a part of it.

mod codes;
mod parse;
mod variables;

pub use parse::{parse, read_rows};
pub use variables::distinct_name;
pub use variables::{About, Variables};

use std::sync::Arc;

use super::{
    QueryResult,
    bind::{Context, Inputs, evaluate},
    execute::{self, Given},
    expression::as_text,
    prepared::{Known, Prepared},
    syntax,
};
use crate::{
    Error, Raised, Result, Severity,
    btree::WriteTxn,
    interrupt,
    relational::{Size, Table, Type, Value},
    store::PageStore,
};
use variables::Record;

/// A function, ready to run. Any number of calls can use it at the same time.
pub struct Body {
    declarations: Vec<Declaration>,
    steps: Vec<Step>,
    known: Known,
}

struct Declaration {
    name: String,
    kind: Kind,
    not_null: bool,
    default: Option<Calculation>,
}

enum Kind {
    Value(Type, Size),
    /// `table.column%TYPE`.
    LikeColumn {
        table: String,
        column: String,
    },
    /// `table%ROWTYPE`.
    LikeTable(String),
    /// A row whose columns are those of what is assigned to it.
    Record,
}

enum Step {
    Nothing,
    If {
        /// The first one whose condition is true runs.
        branches: Vec<(Calculation, Vec<Step>)>,
        otherwise: Vec<Step>,
    },
    Assign(Target, Calculation),
    /// Makes a RECORD the same as another row.
    Copy {
        to: String,
        from: String,
    },
    Return(Returned),
    Raise(Raise),
    /// A statement, also a query of PERFORM.
    Run(Box<Prepared>, Option<Into>),
}

#[derive(Clone, Copy)]
enum Returned {
    New,
    Old,
    Null,
}

/// What gets a value.
enum Target {
    Variable(String),
    /// A field of a row, such as `NEW.a`.
    Field(String, String),
}

/// `INTO [STRICT] ...`.
struct Into {
    targets: Targets,
    is_strict: bool,
}

enum Targets {
    Row(String),
    Values(Vec<Target>),
}

/// An expression. In fact it is a query, as in `x := a FROM t WHERE ...`.
enum Calculation {
    /// Needs nothing but variables, so it is not planned.
    Simple(syntax::Expression),
    Query(Box<Prepared>),
}

struct Raise {
    severity: Severity,
    /// The parts of the message. Between them are the values of `values`.
    message: Option<Vec<String>>,
    values: Vec<Calculation>,
    /// A code, or the name of one.
    code: Option<String>,
    options: Vec<(RaiseOption, Calculation)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum RaiseOption {
    Message,
    Detail,
    Hint,
    Code,
}

/// The rows that a trigger is about. Those of a statement have none.
pub struct Rows {
    pub old: Option<Vec<Value>>,
    pub new: Option<Vec<Value>>,
}

impl Body {
    /// Runs the function for a trigger. Returns the row that it returned, or `None` for NULL.
    ///
    /// If this fails, it may have changed some rows already, so the transaction must not be
    /// committed.
    pub async fn call<S: PageStore>(
        &self,
        txn: &mut WriteTxn<'_, S>,
        about: &About<'_>,
        rows: Rows,
        given: Given<'_>,
    ) -> Result<Option<Vec<Value>>> {
        let mut variables = Variables::new(about, rows);
        for each in &self.declarations {
            self.declare(txn, each, &mut variables, given).await?;
        }
        // The steps that are left, for the list that runs and those around it.
        let mut open = vec![self.steps.iter()];
        while let Some(steps) = open.last_mut() {
            let Some(step) = steps.next() else {
                open.pop();
                continue;
            };
            interrupt::check()?;
            match step {
                Step::Nothing => {}
                Step::If {
                    branches,
                    otherwise,
                } => {
                    let mut chosen = otherwise;
                    for (condition, steps) in branches {
                        let condition = self.calculate(txn, condition, None, &variables, given);
                        match condition.await? {
                            Value::Boolean(true) => {
                                chosen = steps;
                                break;
                            }
                            Value::Boolean(false) | Value::Null => {}
                            _ => {
                                let reason = "the condition of IF must be a BOOLEAN";
                                return Err(Error::InvalidQuery(reason.into()));
                            }
                        }
                    }
                    open.push(chosen.iter());
                }
                Step::Assign(target, value) => {
                    let wanted = variables.type_of(target);
                    let value = self.calculate(txn, value, wanted, &variables, given);
                    let value = value.await?;
                    variables.assign(target, value)?;
                }
                Step::Copy { to, from } => variables.copy(to, from)?,
                Step::Return(returned) => {
                    return Ok(match returned {
                        Returned::New => variables.take_row("new"),
                        Returned::Old => variables.take_row("old"),
                        Returned::Null => None,
                    });
                }
                Step::Raise(raise) => {
                    let raised = self.raise(txn, raise, &variables, given).await?;
                    match raised.severity {
                        Severity::Error => return Err(Error::Raised(Box::new(raised))),
                        // PostgreSQL does not send these to clients either.
                        Severity::Debug | Severity::Log => {}
                        _ => given.messages.add(raised),
                    }
                }
                Step::Run(statement, into) => {
                    let given = Given {
                        parameters: &[],
                        variables: Some(&variables),
                        ..given
                    };
                    let is_query =
                        matches!(statement.parsed.statement, syntax::Statement::Select(_));
                    // Boxed, as a statement can run triggers with other functions.
                    let result = match is_query {
                        true => Box::pin(execute::run_read_only(txn, statement, given)).await?,
                        false => execute::run_nested(txn, statement, given).await?,
                    };
                    let is_found = match is_query {
                        true => !result.rows.is_empty(),
                        false => result.changes > 0,
                    };
                    if let Some(into) = into {
                        store(into, result, is_query, &mut variables)?;
                    }
                    variables.set_found(is_found);
                }
            }
        }
        Err(Error::Raised(Box::new(Raised::new(
            "2F005",
            "the function of a trigger ended without RETURN",
        ))))
    }

    async fn declare<S: PageStore>(
        &self,
        txn: &WriteTxn<'_, S>,
        declaration: &Declaration,
        variables: &mut Variables<'_>,
        given: Given<'_>,
    ) -> Result<()> {
        let name = &declaration.name;
        let (value_type, size) = match &declaration.kind {
            Kind::Value(value_type, size) => (*value_type, *size),
            Kind::LikeColumn { table, column } => {
                let table = self.known.table(txn, table).await?;
                let mut columns = table.visible_columns().iter();
                let found = columns.find(|each| each.is_called(column));
                let found = found.ok_or_else(|| Error::ColumnNotFound(column.clone()))?;
                (found.column_type, found.size)
            }
            Kind::LikeTable(table) => {
                let table: Arc<Table> = self.known.table(txn, table).await?;
                variables.add_row(Record::of_table(name, table, None));
                return Ok(());
            }
            Kind::Record => {
                variables.add_row(Record::unassigned(name));
                return Ok(());
            }
        };
        let value = match &declaration.default {
            Some(default) => {
                let wanted = Some(value_type);
                self.calculate(txn, default, wanted, variables, given)
                    .await?
            }
            None => Value::Null,
        };
        variables.add(name, value_type, size, declaration.not_null, value)
    }

    /// Calculates a value. `wanted` is the type of what gets it.
    async fn calculate<S: PageStore>(
        &self,
        txn: &WriteTxn<'_, S>,
        calculation: &Calculation,
        wanted: Option<Type>,
        variables: &Variables<'_>,
        given: Given<'_>,
    ) -> Result<Value> {
        let prepared = match calculation {
            Calculation::Simple(expression) => {
                let context = Context {
                    known: &self.known,
                    sizes: None,
                    subqueries: &[],
                    infos: &[],
                    catalog: None,
                    session: given.session,
                };
                let inputs = Inputs {
                    context: Some(&context),
                    now: txn.started().into(),
                    variables: Some(variables),
                    ..Inputs::default()
                };
                let wanted = match wanted {
                    // It is rounded from the number as it is written: 2.5 becomes 3.
                    Some(wanted) if wanted.is_integer() => Type::Decimal,
                    wanted => wanted.unwrap_or(Type::Text),
                };
                return evaluate(expression, wanted, inputs);
            }
            Calculation::Query(prepared) => prepared,
        };
        let given = Given {
            parameters: &[],
            variables: Some(variables),
            ..given
        };
        let result = Box::pin(execute::run_read_only(txn, prepared, given)).await?;
        if result.columns.len() != 1 {
            let reason = "a value of a function must be one column";
            return Err(Error::InvalidQuery(reason.into()));
        }
        let mut rows = result.rows.into_iter();
        match (rows.next(), rows.next()) {
            (_, Some(_)) => Err(Error::TooManyRows),
            (Some(row), None) => Ok(row.into_iter().next().unwrap_or(Value::Null)),
            (None, None) => Ok(Value::Null),
        }
    }

    async fn raise<S: PageStore>(
        &self,
        txn: &WriteTxn<'_, S>,
        raise: &Raise,
        variables: &Variables<'_>,
        given: Given<'_>,
    ) -> Result<Raised> {
        let mut values = Vec::new();
        for value in &raise.values {
            let value = self.calculate(txn, value, None, variables, given).await?;
            values.push(match value {
                // Not as in a cast, but as PostgreSQL shows it.
                Value::Boolean(value) => if value { "t" } else { "f" }.to_owned(),
                value => as_text(&value).unwrap_or_else(|| "<NULL>".into()),
            });
        }
        let mut message = raise.message.as_ref().map(|parts| {
            let mut values = values.into_iter();
            let parts = parts.iter().enumerate().map(|(position, part)| {
                let value = (position > 0).then(|| values.next()).flatten();
                value.unwrap_or_default() + part
            });
            parts.collect::<String>()
        });
        let mut code = raise.code.clone();
        let (mut detail, mut hint) = (None, None);
        for (option, value) in &raise.options {
            let value = self.calculate(txn, value, None, variables, given).await?;
            let Some(text) = as_text(&value) else {
                let reason = "an option of RAISE cannot be NULL";
                return Err(Error::InvalidQuery(reason.into()));
            };
            let option = match option {
                RaiseOption::Message => &mut message,
                RaiseOption::Detail => &mut detail,
                RaiseOption::Hint => &mut hint,
                RaiseOption::Code => &mut code,
            };
            *option = Some(text);
        }
        let default = match raise.severity {
            Severity::Error => "P0001",
            Severity::Warning => "01000",
            _ => "00000",
        };
        Ok(Raised {
            severity: raise.severity,
            code: match &code {
                Some(code) => codes::find(code)?,
                None => default.to_owned(),
            },
            message: message.or(code).unwrap_or_else(|| default.to_owned()),
            detail,
            hint,
        })
    }
}

/// Puts the first row of a result where INTO says.
fn store(
    into: &Into,
    result: QueryResult,
    is_query: bool,
    variables: &mut Variables<'_>,
) -> Result<()> {
    let count = result.rows.len();
    let raised = |code, message| Err(Error::Raised(Box::new(Raised::new(code, message))));
    if into.is_strict && count == 0 {
        return raised("P0002", "query returned no rows");
    }
    // As in PostgreSQL, rows that were changed are never left out without an error.
    if count > 1 && (into.is_strict || !is_query) {
        return raised("P0003", "query returned more than one row");
    }
    let row = result.rows.into_iter().next();
    match &into.targets {
        Targets::Row(name) => {
            let columns = result.columns.into_iter().zip(result.types).collect();
            variables.assign_row(name, columns, row)
        }
        Targets::Values(targets) => {
            let mut values = row.unwrap_or_default().into_iter();
            targets.iter().try_for_each(|target| {
                variables.assign(target, values.next().unwrap_or(Value::Null))
            })
        }
    }
}
