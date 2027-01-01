//! Queries: `WITH ... SELECT ... UNION ... ORDER BY ... LIMIT ...`.

use super::tree::{
    Alias, Body, Cte, Join, JoinConstraint, JoinKind, Name, Query, Select, SelectItem,
    SetOperation, TableFactor, TableWithJoins, With,
};
use super::{Parser, unsupported};
use crate::Result;
use crate::sql::token::{Symbol, Token};

/// Words that cannot name a column without AS, as they start the next part of the statement.
const NO_COLUMN_ALIAS: [&str; 19] = [
    "FROM",
    "WHERE",
    "GROUP",
    "HAVING",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "RETURNING",
    "INTO",
    "FETCH",
    "FOR",
    "WINDOW",
    "ON",
    "WITH",
    "SELECT",
    "VALUES",
];

/// Words that cannot name a table without AS.
const NO_TABLE_ALIAS: [&str; 28] = [
    "WHERE",
    "GROUP",
    "HAVING",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "RETURNING",
    "FETCH",
    "FOR",
    "WINDOW",
    "ON",
    "WITH",
    "SELECT",
    "FROM",
    "JOIN",
    "INNER",
    "CROSS",
    "LEFT",
    "RIGHT",
    "FULL",
    "NATURAL",
    "USING",
    "OUTER",
    "SET",
    "LATERAL",
];

impl Parser<'_> {
    pub fn query(&mut self) -> Result<Query> {
        self.enter()?;
        let mut with = None;
        if self.take("WITH") {
            with = Some(With {
                recursive: self.take("RECURSIVE"),
                tables: self.list(Self::cte)?,
            });
        }
        let mut query = Query {
            with,
            body: self.body(0)?,
            order: Vec::new(),
            limit: None,
            offset: None,
            offset_first: false,
        };
        if self.take_all(&["ORDER", "BY"]) {
            query.order = self.list(Self::order_term)?;
        }
        loop {
            if self.take("LIMIT") {
                if !self.take("ALL") {
                    query.limit = Some(self.expression()?);
                }
                if self.is_symbol(Symbol::Comma) {
                    return Err(self.error("LIMIT has no comma, write LIMIT 10 OFFSET 20"));
                }
            } else if self.take("OFFSET") {
                query.offset_first = query.limit.is_none();
                query.offset = Some(self.expression()?);
                let _ = self.take("ROWS") || self.take("ROW");
            } else {
                break;
            }
        }
        if self.is_nth(0, "FETCH") {
            return unsupported("FETCH FIRST, use LIMIT");
        }
        // Without a lock, COMMIT fails if someone else has changed the rows that a transaction
        // read. So what FOR UPDATE asks for is always so.
        while self.is_nth(0, "FOR")
            && ["UPDATE", "SHARE", "NO", "KEY"]
                .iter()
                .any(|word| self.is_nth(1, word))
        {
            self.at += 1;
            if !self.take_all(&["NO", "KEY", "UPDATE"]) && !self.take_all(&["KEY", "SHARE"]) {
                self.at += 1;
            }
            for (word, what) in [
                ("OF", "FOR UPDATE OF"),
                ("NOWAIT", "NOWAIT, as no statement waits for a lock"),
                ("SKIP", "SKIP LOCKED, as there are no locks"),
            ] {
                if self.is_nth(0, word) {
                    return unsupported(what);
                }
            }
        }
        self.leave();
        Ok(query)
    }

    /// One query of WITH: `name (columns) AS (query)`.
    fn cte(&mut self) -> Result<Cte> {
        let name = self.name("a name for the query")?;
        let mut columns = Vec::new();
        if self.is_symbol(Symbol::LParen) {
            columns = self.names("a column")?;
        }
        self.expect("AS")?;
        let has_materialized = self.take("MATERIALIZED") || self.take_all(&["NOT", "MATERIALIZED"]);
        self.expect_symbol(Symbol::LParen)?;
        let query = Box::new(self.query()?);
        self.expect_symbol(Symbol::RParen)?;
        Ok(Cte {
            alias: Alias {
                name,
                columns,
                has_types: false,
            },
            query,
            has_materialized,
        })
    }

    /// Reads queries with UNION, EXCEPT and INTERSECT between them, from left to right.
    /// INTERSECT binds more strongly than the others.
    fn body(&mut self, precedence: u8) -> Result<Body> {
        let mut left = self.body_part()?;
        loop {
            let (operation, binds) = if self.is("UNION") {
                (SetOperation::Union, 1)
            } else if self.is("EXCEPT") {
                (SetOperation::Except, 1)
            } else if self.is("INTERSECT") {
                (SetOperation::Intersect, 2)
            } else {
                break;
            };
            if binds <= precedence {
                break;
            }
            self.at += 1;
            let is_all = self.take("ALL");
            if !is_all {
                self.take("DISTINCT");
            }
            left = Body::Combined {
                left: Box::new(left),
                operation,
                is_all,
                right: Box::new(self.body(binds)?),
            };
        }
        Ok(left)
    }

    fn body_part(&mut self) -> Result<Body> {
        if self.is("SELECT") {
            return Ok(Body::Select(Box::new(self.select()?)));
        }
        if self.take("VALUES") {
            let rows = self.list(|parser| {
                parser.expect_symbol(Symbol::LParen)?;
                let row = parser.list(Self::expression)?;
                parser.expect_symbol(Symbol::RParen)?;
                Ok(row)
            })?;
            return Ok(Body::Values(rows));
        }
        if self.take_symbol(Symbol::LParen) {
            let query = Box::new(self.query()?);
            self.expect_symbol(Symbol::RParen)?;
            return Ok(Body::Query(query));
        }
        self.expected("SELECT")
    }

    fn select(&mut self) -> Result<Select> {
        self.expect("SELECT")?;
        let mut select = Select::default();
        if self.take("DISTINCT") {
            if self.take("ON") {
                self.expect_symbol(Symbol::LParen)?;
                select.distinct_on = self.list(Self::expression)?;
                self.expect_symbol(Symbol::RParen)?;
            } else {
                select.distinct = true;
            }
        } else {
            self.take("ALL");
        }
        // `SELECT FROM t` has a row for each one, with no columns.
        // And `SELECT` alone has one row with no columns.
        let is_end = matches!(
            self.peek(),
            None | Some(Token::Symbol(Symbol::SemiColon | Symbol::RParen))
        );
        if !is_end && !self.is("FROM") {
            select.items = self.list(Self::select_item)?;
        }
        if self.is("INTO") {
            return unsupported("SELECT INTO, use INSERT INTO ... SELECT");
        }
        if self.take("FROM") {
            select.from = self.list(Self::table_with_joins)?;
        }
        if self.take("WHERE") {
            select.filter = Some(self.expression()?);
        }
        if self.take_all(&["GROUP", "BY"]) {
            select.group = self.list(Self::expression)?;
        }
        if self.take("HAVING") {
            select.having = Some(self.expression()?);
        }
        if self.is("WINDOW") {
            return unsupported("WINDOW");
        }
        Ok(select)
    }

    /// One of the values that a query returns, also after RETURNING.
    pub(super) fn select_item(&mut self) -> Result<SelectItem> {
        if self.take_symbol(Symbol::Mul) {
            return Ok(SelectItem::All);
        }
        if let Some(length) = self.all_of() {
            let path = self.path("a table")?;
            self.at += 2;
            debug_assert_eq!(path.len() * 2 + 1, length);
            return Ok(SelectItem::AllOf(path));
        }
        let start = self.at;
        let value = self.expression()?;
        let text = self.shown(start, self.at);
        let alias = match self.take("AS") {
            true => Some(self.name("a name for the column")?),
            false => self.alias(&NO_COLUMN_ALIAS)?,
        };
        Ok(SelectItem::Value { value, alias, text })
    }

    /// Reads a name that is written without AS, if there is one.
    fn alias(&mut self, reserved: &[&str]) -> Result<Option<Name>> {
        let is_alias = match self.peek() {
            Some(Token::Word { quoted: true, .. }) => true,
            Some(Token::Word { value, .. }) => {
                !reserved.iter().any(|word| value.eq_ignore_ascii_case(word))
            }
            _ => false,
        };
        match is_alias {
            true => self.name("a name").map(Some),
            false => Ok(None),
        }
    }

    /// `AS name (column, ...)` after a table, if it is there.
    fn table_alias(&mut self) -> Result<Option<Alias>> {
        let name = match self.take("AS") {
            true => Some(self.name("a name for the table")?),
            false => self.alias(&NO_TABLE_ALIAS)?,
        };
        let Some(name) = name else {
            return Ok(None);
        };
        let mut alias = Alias {
            name,
            columns: Vec::new(),
            has_types: false,
        };
        if self.take_symbol(Symbol::LParen) {
            let mut has_types = false;
            alias.columns = self.list(|parser| {
                let name = parser.name("a column")?;
                if !parser.is_symbol(Symbol::Comma) && !parser.is_symbol(Symbol::RParen) {
                    parser.data_type()?;
                    has_types = true;
                }
                Ok(name)
            })?;
            alias.has_types = has_types;
            self.expect_symbol(Symbol::RParen)?;
        }
        Ok(Some(alias))
    }

    fn table_with_joins(&mut self) -> Result<TableWithJoins> {
        let mut tables = TableWithJoins {
            table: self.table()?,
            joins: Vec::new(),
        };
        loop {
            let natural = self.take("NATURAL");
            let outer = |parser: &mut Self| {
                parser.at += 1;
                parser.take("OUTER");
                parser.expect("JOIN")
            };
            let kind = if self.take("JOIN") {
                JoinKind::Inner
            } else if self.is("INNER") || self.is("CROSS") {
                self.at += 1;
                self.expect("JOIN")?;
                JoinKind::Inner
            } else if self.is("LEFT") {
                outer(self)?;
                JoinKind::Left
            } else if self.is("RIGHT") {
                outer(self)?;
                JoinKind::Right
            } else if self.is("FULL") {
                outer(self)?;
                JoinKind::Full
            } else if natural {
                return self.expected("JOIN");
            } else {
                break;
            };
            let table = self.table()?;
            let constraint = if natural {
                JoinConstraint::Natural
            } else if self.take("ON") {
                JoinConstraint::On(self.expression()?)
            } else if self.take("USING") {
                self.expect_symbol(Symbol::LParen)?;
                let names = self.list(|parser| parser.path("a column"))?;
                self.expect_symbol(Symbol::RParen)?;
                match self.is_nth(0, "AS") {
                    true => JoinConstraint::UsingAlias,
                    false => JoinConstraint::Using(names),
                }
            } else {
                JoinConstraint::None
            };
            if constraint == JoinConstraint::UsingAlias {
                self.at += 2;
            }
            tables.joins.push(Join {
                table,
                kind,
                constraint,
            });
        }
        Ok(tables)
    }

    /// One table of FROM: a table, a query or tables in parentheses, or a function.
    pub(super) fn table(&mut self) -> Result<TableFactor> {
        let lateral = self.take("LATERAL");
        if !self.is_symbol(Symbol::LParen) {
            let name = self.path("a table")?;
            let mut arguments = None;
            if self.take_symbol(Symbol::LParen) {
                let mut list = Vec::new();
                if !self.is_symbol(Symbol::RParen) {
                    list =
                        self.list(|parser| parser.expression().map(super::tree::Argument::Value))?;
                }
                self.expect_symbol(Symbol::RParen)?;
                arguments = Some(list);
            }
            return Ok(TableFactor::Table {
                name,
                arguments,
                with_ordinality: self.take_all(&["WITH", "ORDINALITY"]),
                alias: self.table_alias()?,
            });
        }
        // A query, or tables with joins. Both can be in more parentheses.
        let mut open = 1;
        while self.is_symbol_nth(open, Symbol::LParen) {
            open += 1;
        }
        let (start, depth) = (self.at, self.depth);
        if self.is_query_nth(open) {
            self.at += 1;
            let derived = self.query().and_then(|query| {
                self.expect_symbol(Symbol::RParen)?;
                Ok(TableFactor::Derived {
                    lateral,
                    query: Box::new(query),
                    alias: self.table_alias()?,
                })
            });
            // `((SELECT 1) AS a JOIN b ON true)` starts like a query too.
            if derived.is_ok() || open == 1 {
                return derived;
            }
            (self.at, self.depth) = (start, depth);
        }
        self.at += 1;
        self.enter()?;
        let tables = Box::new(self.table_with_joins()?);
        self.leave();
        self.expect_symbol(Symbol::RParen)?;
        Ok(TableFactor::Nested(tables, self.table_alias()?))
    }
}
