//! Statements: what a text of SQL starts with decides what is read.

use super::tree::{
    Action, AlterOperation, AlterTable, Assignment, Check, ColumnDef, ColumnOption, ConflictTarget,
    ConflictUpdate, Copy, CopyOption, CreateIndex, CreateTable, CreateView, Delete, DropKind, Expr,
    ForeignKey, IndexColumn, Insert, Name, OnConflict, Statement, TableConstraint, Take, Update,
};
use super::{Parser, unsupported};
use crate::relational::{KeyPart, queue, series::Keep};
use crate::sql::syntax::{QueueDefinition, SeriesDefinition};
use crate::sql::token::{Symbol, Token};
use crate::{Error, Result};

/// What other databases start a statement with, and we do not have. So it is said to be not
/// supported, and not to be a mistake.
const OTHER_STATEMENTS: [&str; 36] = [
    "CREATE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "GRANT",
    "REVOKE",
    "SET",
    "RESET",
    "SHOW",
    "ANALYZE",
    "VACUUM",
    "REINDEX",
    "CLUSTER",
    "MERGE",
    "CALL",
    "DO",
    "LOCK",
    "PREPARE",
    "EXECUTE",
    "DEALLOCATE",
    "DECLARE",
    "FETCH",
    "CLOSE",
    "LISTEN",
    "NOTIFY",
    "UNLISTEN",
    "REFRESH",
    "DISCARD",
    "CHECKPOINT",
    "COMMENT",
    "REPLACE",
    "ATTACH",
    "DETACH",
    "PRAGMA",
    "ABORT",
    "USE",
];

const SERIES_EXAMPLE: &str = "a time series needs SERIES with its time column once, after the \
                              columns, such as SERIES (device_id, time)";

const RETRY_EXAMPLE: &str = "RETRY takes how many times a message can be taken, such as RETRY 5, \
                             or FOREVER";

const TAKE_EXAMPLE: &str = "TAKE takes a number of messages and a queue, and for how long if \
                            not as the queue says, such as TAKE 10 FROM jobs FOR 5 MINUTES. \
                            After that, WAIT 20 SECONDS waits for a message if there is none";

const KEEP_EXAMPLE: &str = "KEEP takes a whole number and HOURS, DAYS, WEEKS, MONTHS or YEARS, \
                            such as KEEP 30 DAYS, or FOREVER. It is 1000 years at most";

impl Parser<'_> {
    /// Returns the first two words in capitals, such as `DROP SCHEMA`, to say what is not
    /// supported.
    pub fn start(&self) -> String {
        let words = self.tokens.iter().filter_map(|place| match &place.token {
            Token::Word { value, .. } => Some(value.to_uppercase()),
            _ => None,
        });
        words.take(2).collect::<Vec<_>>().join(" ")
    }

    pub fn statement(&mut self) -> Result<Statement> {
        if self.is("SELECT")
            || self.is("WITH")
            || self.is("VALUES")
            || self.is_symbol(Symbol::LParen)
        {
            return Ok(Statement::Query(Box::new(self.query()?)));
        }
        if self.take("INSERT") {
            return Ok(Statement::Insert(Box::new(self.insert()?)));
        }
        if self.take("UPDATE") {
            return Ok(Statement::Update(Box::new(self.update()?)));
        }
        if self.take("DELETE") {
            return Ok(Statement::Delete(Box::new(self.delete()?)));
        }
        if self.is("CREATE") {
            return self.create();
        }
        if self.is("ALTER") {
            return self.alter();
        }
        if self.is("DROP") {
            return self.drop_statement();
        }
        if self.take("COPY") {
            return Ok(Statement::Copy(self.copy()?));
        }
        if self.take("TAKE") {
            return Ok(Statement::Take(self.take_messages()?));
        }
        if self.take("EXPLAIN") {
            self.take_all(&["QUERY", "PLAN"]);
            if self.is_symbol(Symbol::LParen)
                || self.is_nth(0, "ANALYZE")
                || self.is_nth(0, "VERBOSE")
            {
                return unsupported("EXPLAIN with options");
            }
            self.enter()?;
            let statement = self.statement()?;
            self.leave();
            return Ok(Statement::Explain(Box::new(statement)));
        }
        if self.is("BEGIN") || self.is("START") {
            return self.begin();
        }
        if self.take("COMMIT") || self.take("END") {
            let _ = self.take("TRANSACTION") || self.take("WORK");
            self.chain()?;
            return Ok(Statement::Commit);
        }
        if self.take("ROLLBACK") {
            let _ = self.take("TRANSACTION") || self.take("WORK");
            if self.take("TO") {
                self.take("SAVEPOINT");
                return Ok(Statement::RollbackTo(self.name("the name of a savepoint")?));
            }
            self.chain()?;
            return Ok(Statement::Rollback);
        }
        if self.take("SAVEPOINT") {
            return Ok(Statement::Savepoint(self.name("a name for the savepoint")?));
        }
        if self.take("RELEASE") {
            self.take("SAVEPOINT");
            return Ok(Statement::Release(self.name("the name of a savepoint")?));
        }
        self.other_statement()
    }

    /// Fails for a statement that we do not have, or that is none.
    fn other_statement<T>(&self) -> Result<T> {
        let is_known = OTHER_STATEMENTS.iter().any(|word| self.is_nth(0, word));
        match is_known && self.at == 0 {
            true => unsupported(self.start()),
            false => self.expected("an SQL statement"),
        }
    }

    /// `AND CHAIN` after COMMIT or ROLLBACK.
    fn chain(&mut self) -> Result<()> {
        if self.take("AND") {
            if !self.take("NO") {
                return unsupported("AND CHAIN");
            }
            self.expect("CHAIN")?;
        }
        Ok(())
    }

    fn begin(&mut self) -> Result<Statement> {
        if self.take("START") {
            self.expect("TRANSACTION")?;
        } else {
            self.expect("BEGIN")?;
            // As in SQLite. No transaction takes a lock before it needs one.
            if self.is_nth(0, "IMMEDIATE") || self.is_nth(0, "EXCLUSIVE") {
                return unsupported("BEGIN IMMEDIATE or EXCLUSIVE, as there are no locks");
            }
            self.take("DEFERRED");
            let _ = self.take("TRANSACTION") || self.take("WORK");
        }
        // Transactions are always serializable, which is more than any level asks for.
        loop {
            if self.take_all(&["ISOLATION", "LEVEL"]) {
                let _ = self.take_all(&["READ", "UNCOMMITTED"])
                    || self.take_all(&["READ", "COMMITTED"])
                    || self.take_all(&["REPEATABLE", "READ"])
                    || self.take("SERIALIZABLE")
                    || self.take("SNAPSHOT");
            } else if self.take_all(&["READ", "WRITE"]) {
            } else if self.is_nth(0, "READ") && self.is_nth(1, "ONLY") {
                return unsupported("a transaction that is READ ONLY");
            } else if !self.take_symbol(Symbol::Comma) {
                break;
            }
        }
        Ok(Statement::Begin)
    }

    fn drop_statement(&mut self) -> Result<Statement> {
        let kind = if self.is_nth(1, "TABLE") {
            DropKind::Table
        } else if self.is_nth(1, "INDEX") {
            DropKind::Index
        } else if self.is_nth(1, "VIEW") {
            DropKind::View
        } else {
            return self.other_statement();
        };
        self.at += 2;
        let if_exists = self.take_all(&["IF", "EXISTS"]);
        let names = self.list(|parser| parser.path("a name"))?;
        let cascade = self.take("CASCADE");
        if !cascade {
            self.take("RESTRICT");
        }
        Ok(Statement::Drop {
            kind,
            names,
            if_exists,
            cascade,
        })
    }

    fn create(&mut self) -> Result<Statement> {
        let or_replace = self.is_nth(1, "OR") && self.is_nth(2, "REPLACE");
        let after = 1 + 2 * usize::from(or_replace);
        if self.is_nth(after, "VIEW") {
            self.at += after + 1;
            return self.create_view(or_replace).map(Statement::CreateView);
        }
        let is_unique = self.is_nth(1, "UNIQUE");
        if self.is_nth(1 + usize::from(is_unique), "INDEX") {
            self.at += 2 + usize::from(is_unique);
            return Ok(Statement::CreateIndex(Box::new(
                self.create_index(is_unique)?,
            )));
        }
        let is_series = self.is_nth(1, "TIMESERIES");
        let is_queue = self.is_nth(1, "QUEUE");
        if is_series || is_queue || self.is_nth(1, "TABLE") {
            self.at += 1 + usize::from(is_series || is_queue);
            self.expect("TABLE")?;
            let mut table = self.create_table(is_series)?;
            if is_queue {
                table.queue = Some(self.queue()?);
            }
            return Ok(Statement::CreateTable(Box::new(table)));
        }
        self.other_statement()
    }

    /// After VIEW.
    fn create_view(&mut self, or_replace: bool) -> Result<CreateView> {
        let if_not_exists = self.take_all(&["IF", "NOT", "EXISTS"]);
        let name = self.path("a name for the view")?;
        let mut columns = Vec::new();
        if self.is_symbol(Symbol::LParen) {
            columns = self.names("a column")?;
        }
        self.expect("AS")?;
        let start = self.at;
        self.query()?;
        Ok(CreateView {
            name,
            columns,
            query: self.text(start, self.at).to_owned(),
            if_not_exists,
            or_replace,
        })
    }

    /// After TABLE.
    fn create_table(&mut self, is_series: bool) -> Result<CreateTable> {
        let if_not_exists = self.take_all(&["IF", "NOT", "EXISTS"]);
        let mut table = CreateTable {
            name: self.path("a name for the table")?,
            if_not_exists,
            columns: Vec::new(),
            constraints: Vec::new(),
            series: None,
            queue: None,
        };
        let invalid_series = || Error::InvalidTable(SERIES_EXAMPLE.into());
        if is_series && !self.is_symbol(Symbol::LParen) {
            return Err(invalid_series());
        }
        self.expect_symbol(Symbol::LParen)?;
        loop {
            if is_series && self.is_nth(0, "SERIES") && self.is_symbol_nth(1, Symbol::LParen) {
                self.at += 1;
                // Whatever is wrong in it, the example says more than the place.
                let mut columns = self.names("a column").map_err(|_| invalid_series())?;
                let is_end = self.is_symbol(Symbol::Comma) || self.is_symbol(Symbol::RParen);
                if !is_end && !self.is_at_end() {
                    return Err(invalid_series());
                }
                let time = columns.pop().ok_or_else(invalid_series)?.value;
                let series = SeriesDefinition {
                    columns: columns.into_iter().map(|column| column.value).collect(),
                    time,
                    keep: None,
                };
                if table.series.replace(series).is_some() {
                    return Err(invalid_series());
                }
            } else if let Some(constraint) = self.table_constraint()? {
                table.constraints.push(constraint);
            } else {
                table.columns.push(self.column()?);
            }
            if !self.take_symbol(Symbol::Comma) {
                break;
            }
        }
        self.expect_symbol(Symbol::RParen)?;
        if is_series {
            let series = table.series.as_mut().ok_or_else(invalid_series)?;
            if self.take("KEEP") {
                series.keep = self.keep()?;
            }
        }
        Ok(table)
    }

    /// Reads what comes after the columns of a queue: `LEASE` and `RETRY`, each once at most.
    fn queue(&mut self) -> Result<QueueDefinition> {
        let mut queue = QueueDefinition::default();
        let twice = |word: &str| Error::InvalidTable(format!("{word} is there twice"));
        loop {
            if self.take("LEASE") {
                let lease = self.lease()?;
                if queue.lease.replace(lease).is_some() {
                    return Err(twice("LEASE"));
                }
            } else if self.take("RETRY") {
                let retry = self.retry()?;
                if queue.retry.replace(retry).is_some() {
                    return Err(twice("RETRY"));
                }
            } else {
                return Ok(queue);
            }
        }
    }

    /// Reads what comes after `LEASE` or `FOR`: a number and a unit. Returns microseconds.
    fn lease(&mut self) -> Result<i64> {
        let invalid = || Error::InvalidTable(queue::LEASE_EXAMPLE.into());
        let (Some(Token::Number(count)), Some(Token::Word { value: unit, .. })) =
            (self.peek(), self.peek_nth(1))
        else {
            return Err(invalid());
        };
        self.at += 2;
        let count = count.parse().map_err(|_| invalid())?;
        queue::lease(count, unit).ok_or_else(invalid)
    }

    /// Reads what comes after `WAIT`: a number and a unit.
    fn wait(&mut self) -> Result<i64> {
        let invalid = || Error::InvalidQuery(queue::WAIT_EXAMPLE.into());
        let (Some(Token::Number(count)), Some(Token::Word { value: unit, .. })) =
            (self.peek(), self.peek_nth(1))
        else {
            return Err(invalid());
        };
        self.at += 2;
        let count = count.parse().map_err(|_| invalid())?;
        queue::wait(count, unit).ok_or_else(invalid)
    }

    /// Reads what comes after `RETRY`: a number, or `FOREVER`, which is nothing.
    fn retry(&mut self) -> Result<Option<i64>> {
        if self.take("FOREVER") {
            return Ok(None);
        }
        let invalid = || Error::InvalidTable(RETRY_EXAMPLE.into());
        let Some(Token::Number(count)) = self.peek() else {
            return Err(invalid());
        };
        self.at += 1;
        let count: i64 = count.parse().map_err(|_| invalid())?;
        match count >= 1 && count <= i64::from(i32::MAX) {
            true => Ok(Some(count)),
            false => Err(invalid()),
        }
    }

    /// After TAKE.
    fn take_messages(&mut self) -> Result<Take> {
        let invalid = || Error::InvalidQuery(TAKE_EXAMPLE.into());
        let mut count = None;
        if let Some(Token::Number(number)) = self.peek() {
            self.at += 1;
            count = Some(number.parse().map_err(|_| invalid())?);
        }
        if !self.take("FROM") {
            return Err(invalid());
        }
        let table = self.path("the name of a queue")?;
        let lease = match self.take("FOR") {
            true => Some(self.lease().map_err(|_| invalid())?),
            false => None,
        };
        let wait = match self.take("WAIT") {
            true => Some(self.wait()?),
            false => None,
        };
        Ok(Take {
            table,
            count,
            lease,
            wait,
        })
    }

    /// Reads what comes after `KEEP`: a number and a unit, or `FOREVER`, which is nothing.
    fn keep(&mut self) -> Result<Option<Keep>> {
        if self.take("FOREVER") {
            return Ok(None);
        }
        let invalid = || Error::InvalidTable(KEEP_EXAMPLE.into());
        let (Some(Token::Number(count)), Some(Token::Word { value: unit, .. })) =
            (self.peek(), self.peek_nth(1))
        else {
            return Err(invalid());
        };
        self.at += 2;
        let count = count.parse().map_err(|_| invalid())?;
        Keep::new(count, unit).map(Some).ok_or_else(invalid)
    }

    /// Reads a constraint of a table, if one is next: `PRIMARY KEY (a)`, `UNIQUE (a)`,
    /// `FOREIGN KEY (a) REFERENCES ...` or `CHECK (...)`, each with `CONSTRAINT name` before it
    /// or without.
    fn table_constraint(&mut self) -> Result<Option<TableConstraint>> {
        let skip = 2 * usize::from(self.is_nth(0, "CONSTRAINT"));
        let open = |skip| self.is_symbol_nth(skip, Symbol::LParen);
        let is_constraint = skip > 0
            || self.is_nth(0, "PRIMARY") && self.is_nth(1, "KEY")
            || self.is_nth(0, "FOREIGN") && self.is_nth(1, "KEY")
            || (self.is_nth(0, "UNIQUE") || self.is_nth(0, "CHECK")) && open(1);
        if !is_constraint {
            return Ok(None);
        }
        let mut name = None;
        if self.take("CONSTRAINT") {
            name = Some(self.name("a name for the constraint")?);
        }
        let constraint = if self.take_all(&["PRIMARY", "KEY"]) {
            TableConstraint::PrimaryKey(self.key_columns()?)
        } else if self.take("UNIQUE") {
            let columns = self.key_columns()?;
            TableConstraint::Unique { name, columns }
        } else if self.take_all(&["FOREIGN", "KEY"]) {
            let columns = self.names("a column")?;
            self.expect("REFERENCES")?;
            TableConstraint::ForeignKey(self.references(name, columns)?)
        } else if self.is("CHECK") {
            TableConstraint::Check(self.check(name)?)
        } else {
            return self.expected("PRIMARY KEY, UNIQUE, FOREIGN KEY or CHECK");
        };
        if self.is_nth(0, "NOT") && self.is_nth(1, "VALID") {
            return unsupported("a constraint that is NOT VALID");
        }
        Ok(Some(constraint))
    }

    /// The columns of a key, in parentheses.
    fn key_columns(&mut self) -> Result<Vec<Name>> {
        self.expect_symbol(Symbol::LParen)?;
        let columns = self.list(|parser| {
            let name = parser.name("a column")?;
            if parser.is_nth(0, "DESC") {
                return unsupported("DESC in a constraint");
            }
            parser.take("ASC");
            match parser.is_symbol(Symbol::Comma) || parser.is_symbol(Symbol::RParen) {
                true => Ok(name),
                false => unsupported("a key with something else than plain columns"),
            }
        })?;
        self.expect_symbol(Symbol::RParen)?;
        if self.is_nth(0, "INCLUDE") || self.is_nth(0, "WITH") || self.is_nth(0, "USING") {
            return unsupported("this table constraint");
        }
        Ok(columns)
    }

    /// After REFERENCES.
    fn references(&mut self, name: Option<Name>, columns: Vec<Name>) -> Result<ForeignKey> {
        let mut key = ForeignKey {
            name,
            columns,
            parent: self.path("a table")?,
            parent_columns: Vec::new(),
            on_delete: None,
            on_update: None,
        };
        if self.is_symbol(Symbol::LParen) {
            key.parent_columns = self.names("a column")?;
        }
        loop {
            if self.take("MATCH") {
                if !self.take("SIMPLE") {
                    return unsupported("this kind of foreign key");
                }
            } else if self.is_nth(0, "ON") && (self.is_nth(1, "DELETE") || self.is_nth(1, "UPDATE"))
            {
                let is_delete = self.is_nth(1, "DELETE");
                self.at += 2;
                let action = if self.take_all(&["NO", "ACTION"]) {
                    Action::NoAction
                } else if self.take("RESTRICT") {
                    Action::Restrict
                } else if self.take("CASCADE") {
                    Action::Cascade
                } else if self.take_all(&["SET", "NULL"]) {
                    Action::SetNull
                } else if self.take_all(&["SET", "DEFAULT"]) {
                    Action::SetDefault
                } else {
                    return self.expected("NO ACTION, RESTRICT, CASCADE or SET NULL");
                };
                match is_delete {
                    true => key.on_delete = Some(action),
                    false => key.on_update = Some(action),
                }
            // A deferred one is checked at the end of each statement, like the others. That
            // is stricter than PostgreSQL, which waits until COMMIT, but data never breaks it.
            } else if self.take("DEFERRABLE") || self.take_all(&["NOT", "DEFERRABLE"]) {
            } else if self.take("INITIALLY") {
                if !self.take("DEFERRED") {
                    self.expect("IMMEDIATE")?;
                }
            } else if self.is_nth(0, "NOT") && self.is_nth(1, "ENFORCED") {
                return unsupported("this kind of foreign key");
            } else {
                return Ok(key);
            }
        }
    }

    /// At CHECK.
    fn check(&mut self, name: Option<Name>) -> Result<Check> {
        self.expect("CHECK")?;
        self.expect_symbol(Symbol::LParen)?;
        let in_column = std::mem::take(&mut self.in_column);
        let start = self.at;
        let condition = self.expression()?;
        let text = self.kept_text(start, self.at);
        self.in_column = in_column;
        self.expect_symbol(Symbol::RParen)?;
        // No table inherits from another one.
        self.take_all(&["NO", "INHERIT"]);
        if self.is_nth(0, "NOT") && self.is_nth(1, "ENFORCED") {
            return unsupported("a CHECK that is not enforced");
        }
        self.take("ENFORCED");
        Ok(Check {
            name,
            condition,
            text,
        })
    }

    /// See [`kept_text`](crate::sql::token::kept_text).
    fn kept_text(&self, from: usize, to: usize) -> String {
        crate::sql::token::kept_text(self.sql, &self.tokens[from..to])
    }

    /// The definition of a column: its name, its type, and then its options in any order.
    fn column(&mut self) -> Result<ColumnDef> {
        let name = self.name("a name for the column")?;
        let mut column = ColumnDef {
            data_type: self.data_type()?,
            options: Vec::new(),
            name,
        };
        self.in_column = true;
        let options = self.column_options(&mut column);
        self.in_column = false;
        options?;
        Ok(column)
    }

    fn column_options(&mut self, column: &mut ColumnDef) -> Result<()> {
        loop {
            let mut name = None;
            if self.take("CONSTRAINT") {
                name = Some(self.name("a name for the constraint")?);
            }
            let option = if self.take_all(&["NOT", "NULL"]) {
                ColumnOption::NotNull
            } else if self.take("NULL") {
                ColumnOption::Null
            } else if self.take("DEFAULT") {
                ColumnOption::Default(self.expression()?)
            } else if self.take_all(&["PRIMARY", "KEY"]) {
                ColumnOption::PrimaryKey
            } else if self.take("UNIQUE") {
                ColumnOption::Unique(name)
            } else if self.take("REFERENCES") {
                ColumnOption::References(self.references(name, Vec::new())?)
            } else if self.is("CHECK") {
                ColumnOption::Check(self.check(name)?)
            } else if self.take("GENERATED") {
                let always = self.take("ALWAYS");
                if !always {
                    self.expect_all(&["BY", "DEFAULT"])?;
                }
                self.expect("AS")?;
                if !self.take("IDENTITY") {
                    return unsupported("this generated column");
                }
                let mut options = None;
                if self.take_symbol(Symbol::LParen) {
                    let start = self.at;
                    let mut depth = 0_usize;
                    while depth > 0 || !self.is_symbol(Symbol::RParen) {
                        match self.next() {
                            Some(Token::Symbol(Symbol::LParen)) => depth += 1,
                            Some(Token::Symbol(Symbol::RParen)) => depth -= 1,
                            Some(_) => {}
                            None => return self.expected(")"),
                        }
                    }
                    let inside = &self.tokens[start..self.at];
                    options = Some(crate::sql::sequence::identity_options(self.sql, inside)?);
                    self.at += 1;
                }
                ColumnOption::Identity { always, options }
            // Of SQLite and of MySQL. They number rows the same way.
            } else if self.take("AUTOINCREMENT") || self.take("AUTO_INCREMENT") {
                ColumnOption::Identity {
                    always: false,
                    options: None,
                }
            } else if name.is_none()
                && (self.is_symbol(Symbol::Comma)
                    || self.is_symbol(Symbol::RParen)
                    || self.is_symbol(Symbol::SemiColon)
                    || self.is_at_end())
            {
                return Ok(());
            } else {
                let option = match self.tokens.get(self.at) {
                    Some(place) => self.sql[place.start..place.end].to_ascii_uppercase(),
                    None => "nothing".to_owned(),
                };
                let column = &column.name.value;
                return unsupported(format!("the option {option} of column {column:?}"));
            };
            column.options.push(option);
        }
    }

    /// After INDEX.
    fn create_index(&mut self, unique: bool) -> Result<CreateIndex> {
        if self.is_nth(0, "CONCURRENTLY") {
            return unsupported("CREATE INDEX CONCURRENTLY, as no index stops other work");
        }
        let if_not_exists = self.take_all(&["IF", "NOT", "EXISTS"]);
        let mut name = None;
        if !self.is("ON") || self.is_nth(1, "ON") {
            name = Some(self.path("a name for the index")?);
        }
        self.expect("ON")?;
        // No table inherits from another one.
        self.take("ONLY");
        let mut index = CreateIndex {
            name,
            table: self.path("a table")?,
            unique,
            if_not_exists,
            method: None,
            columns: Vec::new(),
            condition: None,
        };
        if self.take("USING") {
            index.method = Some(self.name("a kind of index")?);
        }
        self.expect_symbol(Symbol::LParen)?;
        index.columns = self.list(Self::index_column)?;
        self.expect_symbol(Symbol::RParen)?;
        for word in ["INCLUDE", "WITH", "TABLESPACE", "NULLS"] {
            if self.is_nth(0, word) {
                return unsupported(format!("{word} in CREATE INDEX"));
            }
        }
        if self.take("WHERE") {
            let start = self.at;
            let condition = self.expression()?;
            index.condition = Some((condition, self.kept_text(start, self.at)));
        }
        Ok(index)
    }

    fn index_column(&mut self) -> Result<IndexColumn> {
        let start = self.at;
        let value = self.expression()?;
        let mut column = IndexColumn {
            value,
            text: self.kept_text(start, self.at),
            descending: false,
            nulls_first: None,
            class: None,
        };
        let is_class = |parser: &Self| match parser.peek() {
            Some(Token::Word { quoted: true, .. }) => true,
            Some(token @ Token::Word { .. }) => {
                !["ASC", "DESC", "NULLS"].iter().any(|word| token.is(word))
            }
            _ => false,
        };
        if is_class(self) {
            column.class = Some(self.path("an operator class")?);
        }
        if !self.take("ASC") {
            column.descending = self.take("DESC");
        }
        if self.take("NULLS") {
            column.nulls_first = Some(match self.take("FIRST") {
                true => true,
                false => {
                    self.expect("LAST")?;
                    false
                }
            });
        }
        Ok(column)
    }

    fn alter(&mut self) -> Result<Statement> {
        // Tables and views have no owner.
        if self.is_nth(1, "VIEW") {
            self.at += 2;
            let if_exists = self.take_all(&["IF", "EXISTS"]);
            let name = self.path("a view")?;
            if !self.take_all(&["OWNER", "TO"]) {
                return unsupported("ALTER VIEW");
            }
            self.name("a role")?;
            return Ok(Statement::AlterTable(AlterTable {
                name,
                if_exists,
                operations: Vec::new(),
            }));
        }
        if !self.is_nth(1, "TABLE") {
            return self.other_statement();
        }
        self.at += 2;
        let if_exists = self.take_all(&["IF", "EXISTS"]);
        // No table inherits from another one.
        self.take("ONLY");
        Ok(Statement::AlterTable(AlterTable {
            name: self.path("a table")?,
            if_exists,
            operations: self.list(Self::alter_operation)?,
        }))
    }

    fn alter_operation(&mut self) -> Result<AlterOperation> {
        let if_exists = |parser: &mut Self| parser.take_all(&["IF", "EXISTS"]);
        if self.take("ADD") {
            if let Some(constraint) = self.table_constraint()? {
                return Ok(AlterOperation::AddConstraint(constraint));
            }
            self.take("COLUMN");
            let if_not_exists = self.take_all(&["IF", "NOT", "EXISTS"]);
            let column = self.column()?;
            if self.is_nth(0, "FIRST") || self.is_nth(0, "AFTER") {
                return unsupported("a place for a new column, it is always the last one");
            }
            return Ok(AlterOperation::AddColumn {
                column,
                if_not_exists,
            });
        }
        if self.take("DROP") {
            if self.take("CONSTRAINT") {
                let if_exists = if_exists(self);
                let name = self.name("a constraint")?;
                // A foreign key that needs CASCADE is an error either way.
                let _ = self.take("CASCADE") || self.take("RESTRICT");
                return Ok(AlterOperation::DropConstraint { name, if_exists });
            }
            self.take("COLUMN");
            let if_exists = if_exists(self);
            let name = self.name("a column")?;
            let cascade = self.take("CASCADE");
            if !cascade {
                self.take("RESTRICT");
            }
            return Ok(AlterOperation::DropColumn {
                name,
                if_exists,
                cascade,
            });
        }
        if self.take("RENAME") {
            if self.take("TO") {
                return Ok(AlterOperation::RenameTable(
                    self.path("a name for the table")?,
                ));
            }
            let is_constraint = self.take("CONSTRAINT");
            if !is_constraint {
                self.take("COLUMN");
            }
            let old = self.name("a name")?;
            self.expect("TO")?;
            let new = self.name("a new name")?;
            return Ok(match is_constraint {
                true => AlterOperation::RenameConstraint { old, new },
                false => AlterOperation::RenameColumn { old, new },
            });
        }
        if self.take("ALTER") {
            self.take("COLUMN");
            let column = self.name("a column")?;
            return self.alter_column(column);
        }
        if self.take("KEEP") {
            return self.keep().map(AlterOperation::Keep);
        }
        if self.take("LEASE") {
            return self.lease().map(AlterOperation::Lease);
        }
        if self.take("RETRY") {
            return self.retry().map(AlterOperation::Retry);
        }
        if self.take_all(&["OWNER", "TO"]) {
            self.name("a role")?;
            return Ok(AlterOperation::Nothing);
        }
        let words = [self.peek(), self.peek_nth(1)];
        let words = words
            .iter()
            .flatten()
            .map(|word| word.to_string().to_uppercase());
        unsupported(format!(
            "ALTER TABLE {}",
            words.collect::<Vec<_>>().join(" ")
        ))
    }

    /// After `ALTER COLUMN name`.
    fn alter_column(&mut self, column: Name) -> Result<AlterOperation> {
        if self.take_all(&["SET", "NOT", "NULL"]) || self.take_all(&["DROP", "NOT", "NULL"]) {
            let not_null = self.tokens[self.at - 3].token.is("SET");
            return Ok(AlterOperation::SetNotNull { column, not_null });
        }
        if self.take_all(&["DROP", "DEFAULT"]) {
            return Ok(AlterOperation::SetDefault {
                column,
                default: None,
            });
        }
        if self.take_all(&["SET", "DEFAULT"]) {
            let default = Some(self.expression()?);
            return Ok(AlterOperation::SetDefault { column, default });
        }
        if self.take_all(&["SET", "DATA", "TYPE"]) || self.take("TYPE") {
            let data_type = self.data_type()?;
            let mut using = None;
            if self.take("USING") {
                using = Some(self.expression()?);
            }
            return Ok(AlterOperation::SetType {
                column,
                data_type,
                using,
            });
        }
        let words = [self.peek(), self.peek_nth(1)];
        let words = words
            .iter()
            .flatten()
            .map(|word| word.to_string().to_uppercase());
        unsupported(format!(
            "ALTER COLUMN {}",
            words.collect::<Vec<_>>().join(" ")
        ))
    }

    /// After INSERT.
    fn insert(&mut self) -> Result<Insert> {
        self.expect("INTO")?;
        let table = self.path("a table")?;
        if self.is_nth(0, "AS") {
            return unsupported("another name for the table of INSERT");
        }
        let mut columns = Vec::new();
        if self.is_symbol(Symbol::LParen) && !self.is_query_nth(1) {
            columns = self.names("a column")?;
        }
        if self.is_nth(0, "DEFAULT") && self.is_nth(1, "VALUES") {
            return unsupported("INSERT without VALUES");
        }
        let source = self.query()?;
        let mut on_conflict = None;
        if self.take("ON") {
            if self.is_nth(0, "DUPLICATE") {
                return unsupported("ON DUPLICATE KEY UPDATE, use ON CONFLICT");
            }
            self.expect("CONFLICT")?;
            on_conflict = Some(self.on_conflict()?);
        }
        Ok(Insert {
            table,
            columns,
            source,
            on_conflict,
            returning: self.returning()?,
        })
    }

    fn returning(&mut self) -> Result<Vec<super::tree::SelectItem>> {
        match self.take("RETURNING") {
            true => self.list(Self::select_item),
            false => Ok(Vec::new()),
        }
    }

    /// After ON CONFLICT.
    fn on_conflict(&mut self) -> Result<OnConflict> {
        let mut target = None;
        if self.take_all(&["ON", "CONSTRAINT"]) {
            target = Some(ConflictTarget::Constraint(self.name("a constraint")?));
        } else if self.take_symbol(Symbol::LParen) {
            let parts = self.list(|parser| {
                let start = parser.at;
                Ok(match parser.expression()? {
                    Expr::Name(name) => KeyPart::Column(name.value),
                    _ => KeyPart::Expression(parser.kept_text(start, parser.at)),
                })
            })?;
            self.expect_symbol(Symbol::RParen)?;
            let mut condition = None;
            if self.take("WHERE") {
                condition = Some(self.expression()?);
            }
            target = Some(ConflictTarget::Columns { parts, condition });
        }
        self.expect("DO")?;
        if self.take("NOTHING") {
            return Ok(OnConflict {
                target,
                update: None,
            });
        }
        self.expect_all(&["UPDATE", "SET"])?;
        let assignments = self.list(Self::assignment)?;
        let mut filter = None;
        if self.take("WHERE") {
            filter = Some(self.expression()?);
        }
        Ok(OnConflict {
            target,
            update: Some(ConflictUpdate {
                assignments,
                filter,
            }),
        })
    }

    /// `column = value` after SET.
    fn assignment(&mut self) -> Result<Assignment> {
        if self.is_symbol(Symbol::LParen) {
            return unsupported("setting several columns at once");
        }
        let column = self.path("a column")?;
        self.expect_symbol(Symbol::Eq)?;
        Ok(Assignment {
            column,
            value: self.expression()?,
        })
    }

    /// After UPDATE.
    fn update(&mut self) -> Result<Update> {
        // No table inherits from another one.
        self.take("ONLY");
        let table = self.table()?;
        self.expect("SET")?;
        let assignments = self.list(Self::assignment)?;
        if self.is_nth(0, "FROM") {
            return unsupported("UPDATE with FROM");
        }
        let mut filter = None;
        if self.take("WHERE") {
            filter = Some(self.expression()?);
        }
        Ok(Update {
            table,
            assignments,
            filter,
            returning: self.returning()?,
        })
    }

    /// After DELETE.
    fn delete(&mut self) -> Result<Delete> {
        self.expect("FROM")?;
        self.take("ONLY");
        let table = self.table()?;
        if self.is_nth(0, "USING") {
            return unsupported("DELETE with USING");
        }
        let mut filter = None;
        if self.take("WHERE") {
            filter = Some(self.expression()?);
        }
        Ok(Delete {
            table,
            filter,
            returning: self.returning()?,
        })
    }

    /// After COPY.
    fn copy(&mut self) -> Result<Copy> {
        const ONLY: &str = "COPY with anything else than FROM STDIN";
        if self.is_symbol(Symbol::LParen) {
            return unsupported(ONLY);
        }
        let mut copy = Copy {
            table: self.path("a table")?,
            columns: Vec::new(),
            options: Vec::new(),
        };
        if self.is_symbol(Symbol::LParen) {
            copy.columns = self.names("a column")?;
        }
        if !self.take("FROM") || !self.take("STDIN") {
            return unsupported(ONLY);
        }
        self.take("WITH");
        if self.take_symbol(Symbol::LParen) {
            copy.options = self.list(|parser| parser.copy_option(false))?;
            self.expect_symbol(Symbol::RParen)?;
        }
        // The older form, without parentheses or commas.
        while matches!(self.peek(), Some(Token::Word { .. })) {
            if self.take("CSV") {
                copy.options.push(CopyOption::Format("csv".into()));
            } else {
                let option = self.copy_option(true)?;
                copy.options.push(option);
            }
        }
        Ok(copy)
    }

    fn copy_option(&mut self, is_old: bool) -> Result<CopyOption> {
        let Some(Token::Word { value: name, .. }) = self.next() else {
            self.at -= usize::from(!self.is_at_end());
            return self.expected("an option of COPY");
        };
        let name = name.to_ascii_uppercase();
        if is_old {
            self.take("AS");
        }
        let text = |parser: &mut Self| match parser.next() {
            Some(Token::Text(text)) => Ok(text.clone().into_owned()),
            _ => {
                parser.at -= usize::from(!parser.is_at_end());
                parser.expected("a text in quotes")
            }
        };
        let character = |parser: &mut Self| {
            let text = text(parser)?;
            let mut characters = text.chars();
            match (characters.next(), characters.next()) {
                (Some(only), None) => Ok(only),
                _ => Err(Error::Syntax(format!(
                    "{name} of COPY must be one character"
                ))),
            }
        };
        Ok(match name.as_str() {
            "FORMAT" => match self.next() {
                Some(Token::Word { value, .. }) => CopyOption::Format(value.to_string()),
                Some(Token::Text(text)) => CopyOption::Format(text.to_string()),
                _ => return self.expected("text or csv"),
            },
            "DELIMITER" => CopyOption::Delimiter(character(self)?),
            "NULL" => CopyOption::Null(text(self)?),
            "QUOTE" => CopyOption::Quote(character(self)?),
            "ESCAPE" => CopyOption::Escape(character(self)?),
            "ENCODING" => CopyOption::Encoding(text(self)?),
            "HEADER" => {
                let mut has_header = true;
                if !is_old {
                    if self.take("FALSE") || self.take("OFF") {
                        has_header = false;
                    } else if !self.take("TRUE") && !self.take("ON") && self.is_nth(0, "MATCH") {
                        return unsupported("HEADER MATCH in COPY");
                    }
                }
                CopyOption::Header(has_header)
            }
            _ => CopyOption::Other(name),
        })
    }
}
