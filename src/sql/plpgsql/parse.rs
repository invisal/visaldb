//! Reads the body of a function.
//!
//! Only the statements of PL/pgSQL itself are read here. The text of each expression and SQL
//! statement in them goes to the parser for SQL.

use std::collections::HashSet;

use super::{
    Body, Calculation, Declaration, Into, Kind, Raise, RaiseOption, Returned, Step, Target,
    Targets, codes,
    variables::{argument_name, distinct_name, json_name},
};
use crate::{
    Error, Result, Severity,
    relational::Value,
    sql::{
        parse::parse_type,
        prepared::{Known, Prepared},
        syntax::{Expression, MAX_DEPTH, Select, SelectItem, Statement},
        token::{Place, Symbol, Token, error_at, tokens},
        words::expected,
    },
};

/// What we know of PL/pgSQL, but do not have.
const UNSUPPORTED: [&str; 23] = [
    "DECLARE", "BEGIN", "LOOP", "WHILE", "FOR", "FOREACH", "EXIT", "CONTINUE", "CASE", "EXECUTE",
    "GET", "OPEN", "FETCH", "MOVE", "CLOSE", "CALL", "DO", "COMMIT", "ROLLBACK", "ASSERT", "MERGE",
    "TRUNCATE", "LOCK",
];

/// Reads the body of a function for triggers. Fails for everything that could not run. It does
/// not know the tables yet, so a table or a column that is not there is only found by a call.
pub fn parse(text: &str) -> Result<Body> {
    let mut parser = Parser {
        text,
        tokens: tokens(text)?,
        position: 0,
        names: Names::default(),
    };
    let mut declarations = Vec::new();
    if parser.take("DECLARE") {
        while !parser.is_at("BEGIN") {
            // DECLARE can be there again.
            if !parser.take("DECLARE") {
                declarations.push(parser.declaration()?);
            }
        }
    }
    if parser.is_symbol(0, Symbol::ShiftLeft) {
        return unsupported("labels");
    }
    parser.expect("BEGIN")?;
    let steps = parser.steps(0)?;
    if parser.is_at("EXCEPTION") {
        return unsupported("EXCEPTION");
    }
    parser.expect("END")?;
    parser.take_symbol(Symbol::SemiColon);
    match parser.peek(0) {
        None => Ok(Body {
            declarations,
            steps,
            known: Known::default(),
        }),
        Some(_) => Err(parser.expected("the end of the function")),
    }
}

/// Returns the condition of a trigger with a name in place of each `OLD IS DISTINCT FROM NEW`
/// and the like, which `distinct_name` gives it.
pub fn read_rows(text: &str) -> Result<String> {
    let parser = Parser {
        text,
        tokens: tokens(text)?,
        position: 0,
        names: Names::default(),
    };
    parser.sql((0, parser.tokens.len()))
}

fn unsupported<T>(what: &str) -> Result<T> {
    Err(Error::Unsupported(format!("{what} in a function")))
}

fn syntax<T>(reason: impl std::convert::Into<String>) -> Result<T> {
    Err(Error::Syntax(reason.into()))
}

/// What is declared, in lower case.
#[derive(Default)]
struct Names {
    values: HashSet<String>,
    constants: HashSet<String>,
    /// Rows with the columns of a table.
    rows: HashSet<String>,
    records: HashSet<String>,
}

impl Names {
    fn is_row(&self, name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        ["new", "old"].contains(&name.as_str())
            || self.rows.contains(&name)
            || self.records.contains(&name)
    }

    fn is_known(&self, name: &str) -> bool {
        self.values.contains(name) || self.is_row(name)
    }
}

struct Parser<'a> {
    text: &'a str,
    tokens: Vec<Place<'a>>,
    position: usize,
    names: Names,
}

impl<'a> Parser<'a> {
    /// Returns the token that comes after `skip` others.
    fn peek(&self, skip: usize) -> Option<&Token<'a>> {
        let place = self.tokens.get(self.position + skip);
        place.map(|place| &place.token)
    }

    fn is_symbol(&self, skip: usize, wanted: Symbol) -> bool {
        self.peek(skip).is_some_and(|token| token.is_symbol(wanted))
    }

    fn is_keyword(&self, position: usize, keyword: &str) -> bool {
        self.tokens
            .get(position)
            .is_some_and(|place| place.token.is(keyword))
    }

    fn is_at(&self, keyword: &str) -> bool {
        self.is_keyword(self.position, keyword)
    }

    fn take(&mut self, keyword: &str) -> bool {
        let is_keyword = self.is_at(keyword);
        self.position += usize::from(is_keyword);
        is_keyword
    }

    fn take_symbol(&mut self, wanted: Symbol) -> bool {
        let is_wanted = self.is_symbol(0, wanted);
        self.position += usize::from(is_wanted);
        is_wanted
    }

    /// The error that something else was expected than the next token.
    fn expected(&self, what: &str) -> Error {
        match self.tokens.get(self.position) {
            Some(place) => {
                let found = &self.text[place.start..place.end];
                error_at(
                    self.text,
                    place.start,
                    format!("expected {what}, not {found}"),
                )
            }
            None => expected(what, None),
        }
    }

    fn expect(&mut self, keyword: &str) -> Result<()> {
        match self.take(keyword) {
            true => Ok(()),
            false => Err(self.expected(keyword)),
        }
    }

    fn expect_symbol(&mut self, wanted: Symbol) -> Result<()> {
        match self.take_symbol(wanted) {
            true => Ok(()),
            false => Err(self.expected(wanted.text())),
        }
    }

    fn name(&mut self, what: &str) -> Result<String> {
        match self.peek(0).and_then(Token::name) {
            Some(name) => {
                self.position += 1;
                Ok(name)
            }
            None => Err(self.expected(what)),
        }
    }

    /// Returns a text in quotes, if there is one next.
    fn quoted(&mut self) -> Option<String> {
        let Token::Text(text) = self.peek(0)? else {
            return None;
        };
        let text = text.clone().into_owned();
        self.position += 1;
        Some(text)
    }

    /// Goes to the first token outside of parentheses and CASE for which `is_end` is true, and
    /// returns where that part starts and ends. Never goes past a semicolon.
    fn until(&mut self, is_end: impl Fn(&Self) -> bool) -> (usize, usize) {
        let start = self.position;
        let mut depth = 0_usize;
        while let Some(token) = self.peek(0) {
            if token.is_symbol(Symbol::SemiColon) || depth == 0 && is_end(self) {
                break;
            }
            match token {
                Token::Symbol(Symbol::LParen | Symbol::LBracket) => depth += 1,
                Token::Symbol(Symbol::RParen | Symbol::RBracket) => {
                    depth = depth.saturating_sub(1);
                }
                _ if self.is_at("CASE") => depth += 1,
                _ if self.is_at("END") => depth = depth.saturating_sub(1),
                _ => {}
            }
            self.position += 1;
        }
        (start, self.position)
    }

    /// Returns the text of these tokens as SQL. What only a function can say becomes the name
    /// of a variable.
    fn sql(&self, (start, end): (usize, usize)) -> Result<String> {
        let mut sql = String::new();
        let mut position = start;
        let row = |at: usize| match self.tokens[..end].get(at).map(|place| &place.token) {
            Some(Token::Word { value, .. }) if self.names.is_row(value) => Some(value.as_ref()),
            _ => None,
        };
        let is_symbol = |at: usize, symbol| at < end && self.tokens[at].token.is_symbol(symbol);
        // Where `name` or `name.*` ends.
        let end_of_row = |at: usize| match is_symbol(at + 1, Symbol::Period) {
            false => Some(at + 1),
            true => is_symbol(at + 2, Symbol::Mul).then_some(at + 3),
        };
        while position < end {
            let place = &self.tokens[position];
            let is_first = position == start || !is_symbol(position - 1, Symbol::Period);
            let mut last = position;
            let mut replaced = None;
            if is_first
                && self.is_keyword(position, "TG_ARGV")
                && is_symbol(position + 1, Symbol::LBracket)
            {
                let number = match self.tokens[..end].get(position + 2).map(|each| &each.token) {
                    Some(Token::Number(digits)) => digits.parse().ok(),
                    _ => None,
                };
                let (Some(number), true) = (number, is_symbol(position + 3, Symbol::RBracket))
                else {
                    return unsupported("TG_ARGV with anything but a number");
                };
                replaced = Some(format!("\"{}\"", argument_name(number)));
                last = position + 3;
            } else if is_first
                && let Token::Word {
                    value: function, ..
                } = &place.token
                && is_symbol(position + 1, Symbol::LParen)
                && let Some(row) = row(position + 2)
                && let Some(next) = end_of_row(position + 2)
                && is_symbol(next, Symbol::RParen)
                && let Some(name) = json_name(function, row)
            {
                replaced = Some(format!("\"{name}\""));
                last = next;
            } else if is_first
                && let Some(one) = row(position)
                && let Some(next) = end_of_row(position)
            {
                let negated = self.is_keyword(next, "IS") && self.is_keyword(next + 1, "NOT");
                let distinct = next + 1 + usize::from(negated);
                let other = distinct + 2;
                if self.is_keyword(next, "IS")
                    && self.is_keyword(distinct, "DISTINCT")
                    && self.is_keyword(distinct + 1, "FROM")
                    && let Some(name) = row(other)
                    && let Some(next) = end_of_row(other)
                {
                    let not = if negated { "NOT " } else { "" };
                    replaced = Some(format!("({not}\"{}\")", distinct_name(one, name)));
                    last = next - 1;
                } else if next == position + 1 {
                    return unsupported(&format!("the whole row {} as a value", place.token));
                }
            }
            match replaced {
                Some(name) => sql += &name,
                None => sql += &self.text[place.start..place.end],
            }
            position = last + 1;
            // Also the space in between, where comments are not needed.
            if position < end && self.tokens[position].start > self.tokens[last].end {
                sql.push(' ');
            }
        }
        Ok(sql)
    }

    fn prepare(&self, sql: &str) -> Result<Prepared> {
        let prepared = Prepared::new(sql)?;
        match prepared.parsed.parameters {
            0 => Ok(prepared),
            _ => syntax("a function for triggers has no parameters such as $1"),
        }
    }

    /// Reads an expression up to what `is_end` says.
    fn calculation(&mut self, is_end: impl Fn(&Self) -> bool) -> Result<Calculation> {
        let range = self.until(is_end);
        if range.0 == range.1 {
            return Err(self.expected("an expression"));
        }
        let prepared = self.prepare(&format!("SELECT {}", self.sql(range)?))?;
        let parsed = &prepared.parsed;
        if let Statement::Select(select) = &parsed.statement
            && let [SelectItem::Expression { expression, .. }] = &select.items[..]
            && parsed.subqueries.is_empty()
            && !parsed.uses_catalog
            && !parsed.uses_sizes
        {
            let rest = Select {
                items: Vec::new(),
                ..select.clone()
            };
            if rest == Select::default() {
                return Ok(Calculation::Simple(expression.clone()));
            }
        }
        Ok(Calculation::Query(Box::new(prepared)))
    }

    /// Reads the rest of a statement that is an expression.
    fn last_calculation(&mut self) -> Result<Calculation> {
        let calculation = self.calculation(|_| false)?;
        self.expect_symbol(Symbol::SemiColon)?;
        Ok(calculation)
    }

    fn declaration(&mut self) -> Result<Declaration> {
        if self.is_symbol(0, Symbol::ShiftLeft) {
            return unsupported("labels");
        }
        let name = self.name("a variable or BEGIN")?;
        let key = name.to_ascii_lowercase();
        if ["new", "old", "found"].contains(&key.as_str()) || key.starts_with("tg_") {
            return unsupported(&format!("a variable called {name}"));
        }
        if self.names.is_known(&key) {
            return syntax(format!("variable {name:?} is declared twice"));
        }
        let is_constant = self.take("CONSTANT");
        if self.is_at("ALIAS") || self.is_at("CURSOR") || self.is_at("REFCURSOR") {
            return unsupported("ALIAS and CURSOR");
        }
        let is_end = |parser: &Self| {
            parser.is_symbol(0, Symbol::Assignment)
                || parser.is_symbol(0, Symbol::Eq)
                || ["DEFAULT", "NOT", "COLLATE"]
                    .iter()
                    .any(|word| parser.is_at(word))
        };
        let kind = self.kind(is_end)?;
        if self.is_at("COLLATE") {
            return unsupported("COLLATE");
        }
        let not_null = self.take("NOT");
        if not_null {
            self.expect("NULL")?;
        }
        let is_row = matches!(kind, Kind::LikeTable(_) | Kind::Record);
        let has_default = self.take_symbol(Symbol::Assignment)
            || self.take_symbol(Symbol::Eq)
            || self.take("DEFAULT");
        if is_row && (has_default || not_null || is_constant) {
            return unsupported("a default, NOT NULL or CONSTANT for a row");
        }
        // It can only use those before it.
        let default = has_default.then(|| self.calculation(|_| false));
        let default = default.transpose()?;
        if not_null && default.is_none() {
            return syntax(format!(
                "variable {name:?} is NOT NULL, so it needs a default"
            ));
        }
        self.expect_symbol(Symbol::SemiColon)?;
        match &kind {
            Kind::Record => self.names.records.insert(key),
            Kind::LikeTable(_) => self.names.rows.insert(key),
            _ if is_constant => {
                self.names.constants.insert(key.clone());
                self.names.values.insert(key)
            }
            _ => self.names.values.insert(key),
        };
        Ok(Declaration {
            name,
            kind,
            not_null,
            default,
        })
    }

    fn kind(&mut self, is_end: impl Fn(&Self) -> bool) -> Result<Kind> {
        let start = self.position;
        if self.take("RECORD") {
            return Ok(Kind::Record);
        }
        if matches!(self.peek(0), Some(Token::Word { .. })) {
            let mut path = vec![self.name("a type")?];
            while self.take_symbol(Symbol::Period) {
                path.push(self.name("a name")?);
            }
            if self.take_symbol(Symbol::Mod) {
                if path.len() > 1 && path[0] == "public" {
                    path.remove(0);
                }
                let last = path.pop().unwrap_or_default();
                return match (path.pop(), path.is_empty()) {
                    (None, _) if self.take("ROWTYPE") => Ok(Kind::LikeTable(last)),
                    (Some(table), true) if self.take("TYPE") => Ok(Kind::LikeColumn {
                        table,
                        column: last,
                    }),
                    _ => unsupported("this type"),
                };
            }
            self.position = start;
        }
        let (start, end) = self.until(is_end);
        if start == end {
            return Err(self.expected("a type"));
        }
        let text = &self.text[self.tokens[start].start..self.tokens[end - 1].end];
        let (value_type, size) = parse_type(text)?;
        Ok(Kind::Value(value_type, size))
    }

    /// Reads statements up to END, ELSE and so on.
    fn steps(&mut self, depth: usize) -> Result<Vec<Step>> {
        if depth > MAX_DEPTH {
            return syntax("IF is nested too deeply");
        }
        let mut steps = Vec::new();
        loop {
            let is_assigned = self.is_assignment();
            let ends = ["END", "ELSE", "ELSIF", "ELSEIF", "EXCEPTION"];
            if !is_assigned && ends.iter().any(|end| self.is_at(end)) {
                return Ok(steps);
            }
            steps.push(match is_assigned {
                true => self.assignment()?,
                false => self.step(depth)?,
            });
        }
    }

    /// Returns whether `name :=` or `name.field :=` comes next. PostgreSQL also has `=`.
    fn is_assignment(&self) -> bool {
        let is_word = |skip| matches!(self.peek(skip), Some(Token::Word { .. }));
        let mut skip = 1;
        while self.is_symbol(skip, Symbol::Period) && is_word(skip + 1) {
            skip += 2;
        }
        is_word(0) && (self.is_symbol(skip, Symbol::Assignment) || self.is_symbol(skip, Symbol::Eq))
    }

    fn assignment(&mut self) -> Result<Step> {
        // A whole row.
        if let (Some(Token::Word { value, .. }), false) =
            (self.peek(0), self.is_symbol(1, Symbol::Period))
            && self.names.is_row(value)
        {
            let to = self.name("a variable")?;
            self.position += 1;
            let from = self.name("a row")?;
            let is_record = self.names.records.contains(&to.to_ascii_lowercase());
            if !is_record || !self.names.is_row(&from) || !self.is_symbol(0, Symbol::SemiColon) {
                return unsupported("assigning to a row, except a row to a RECORD");
            }
            self.position += 1;
            return Ok(Step::Copy { to, from });
        }
        let target = self.target()?;
        self.position += 1;
        Ok(Step::Assign(target, self.last_calculation()?))
    }

    fn target(&mut self) -> Result<Target> {
        let name = self.name("a variable")?;
        if self.take_symbol(Symbol::Period) {
            if !self.names.is_row(&name) {
                return syntax(format!("{name:?} is not a row"));
            }
            return Ok(Target::Field(name, self.name("a field")?));
        }
        let key = name.to_ascii_lowercase();
        if self.names.constants.contains(&key) {
            return syntax(format!("{name:?} is a constant"));
        }
        if !self.names.values.contains(&key) {
            return syntax(format!("{name:?} is not a variable that can be assigned"));
        }
        Ok(Target::Variable(name))
    }

    fn step(&mut self, depth: usize) -> Result<Step> {
        if self.take("NULL") {
            self.expect_symbol(Symbol::SemiColon)?;
            return Ok(Step::Nothing);
        }
        if self.take("IF") {
            return self.if_step(depth);
        }
        if self.take("RETURN") {
            return self.return_step();
        }
        if self.take("RAISE") {
            return self.raise();
        }
        if self.take("PERFORM") {
            let range = self.until(|_| false);
            let prepared = self.prepare(&format!("SELECT {}", self.sql(range)?))?;
            self.expect_symbol(Symbol::SemiColon)?;
            return Ok(Step::Run(Box::new(prepared), None));
        }
        if self.is_symbol(0, Symbol::ShiftLeft) {
            return unsupported("labels");
        }
        if let Some(word) = UNSUPPORTED.iter().find(|word| self.is_at(word)) {
            return unsupported(word);
        }
        let is_statement = ["SELECT", "INSERT", "UPDATE", "DELETE", "WITH"]
            .iter()
            .any(|word| self.is_at(word));
        if is_statement || self.is_symbol(0, Symbol::LParen) {
            return self.statement();
        }
        match self.peek(0) {
            Some(Token::Word {
                value,
                quoted: false,
            }) => {
                let word = value.to_string();
                match [
                    "CREATE", "ALTER", "DROP", "COPY", "EXPLAIN", "SET", "VALUES",
                ]
                .iter()
                .any(|each| word.eq_ignore_ascii_case(each))
                {
                    true => unsupported(&word.to_ascii_uppercase()),
                    false => Err(self.expected("a statement")),
                }
            }
            _ => Err(self.expected("a statement or END")),
        }
    }

    fn if_step(&mut self, depth: usize) -> Result<Step> {
        let mut branches = Vec::new();
        loop {
            let condition = self.calculation(|parser| parser.is_at("THEN"))?;
            self.expect("THEN")?;
            branches.push((condition, self.steps(depth + 1)?));
            if !self.take("ELSIF") && !self.take("ELSEIF") {
                break;
            }
        }
        let otherwise = match self.take("ELSE") {
            true => self.steps(depth + 1)?,
            false => Vec::new(),
        };
        self.expect("END")?;
        self.expect("IF")?;
        self.expect_symbol(Symbol::SemiColon)?;
        Ok(Step::If {
            branches,
            otherwise,
        })
    }

    fn return_step(&mut self) -> Result<Step> {
        let returned = if self.take("NEW") {
            Returned::New
        } else if self.take("OLD") {
            Returned::Old
        } else if self.take("NULL") {
            Returned::Null
        } else if self.is_symbol(0, Symbol::SemiColon) {
            return Err(self.expected("NEW, OLD or NULL"));
        } else {
            return unsupported("RETURN of anything but NEW, OLD and NULL");
        };
        self.expect_symbol(Symbol::SemiColon)?;
        Ok(Step::Return(returned))
    }

    fn raise(&mut self) -> Result<Step> {
        let levels = [
            ("DEBUG", Severity::Debug),
            ("LOG", Severity::Log),
            ("INFO", Severity::Info),
            ("NOTICE", Severity::Notice),
            ("WARNING", Severity::Warning),
            ("EXCEPTION", Severity::Error),
        ];
        let level = levels.into_iter().find(|(word, _)| self.take(word));
        let mut raise = Raise {
            severity: level.map_or(Severity::Error, |(_, severity)| severity),
            message: None,
            values: Vec::new(),
            code: None,
            options: Vec::new(),
        };
        if self.is_symbol(0, Symbol::SemiColon) {
            return unsupported("RAISE without a message");
        }
        let is_end = |parser: &Self| parser.is_symbol(0, Symbol::Comma) || parser.is_at("USING");
        if let Some(format) = self.quoted() {
            let parts = message_parts(&format);
            while self.take_symbol(Symbol::Comma) {
                raise.values.push(self.calculation(is_end)?);
            }
            if parts.len() - 1 != raise.values.len() {
                return syntax(format!(
                    "the message of RAISE has {} places for values, but there are {}",
                    parts.len() - 1,
                    raise.values.len()
                ));
            }
            raise.message = Some(parts);
        } else if self.take("SQLSTATE") {
            let Some(code) = self.quoted() else {
                return Err(self.expected("a code"));
            };
            if !codes::is_code(&code) {
                return syntax(format!("{code:?} is not a code of an error"));
            }
            raise.code = Some(code);
        } else if !self.is_at("USING") {
            let name = self.name("a message")?;
            codes::find(&name)?;
            raise.code = Some(name);
        }
        if self.take("USING") {
            loop {
                let name = self.name("an option of RAISE")?;
                let option = match name.as_str() {
                    "message" => RaiseOption::Message,
                    "detail" => RaiseOption::Detail,
                    "hint" => RaiseOption::Hint,
                    "errcode" => RaiseOption::Code,
                    _ => return unsupported(&format!("RAISE with {}", name.to_uppercase())),
                };
                let is_message = option == RaiseOption::Message && raise.message.is_some();
                let is_code = option == RaiseOption::Code && raise.code.is_some();
                if is_message || is_code || raise.options.iter().any(|(each, _)| *each == option) {
                    return syntax(format!("RAISE has {} twice", name.to_uppercase()));
                }
                if !self.take_symbol(Symbol::Assignment) {
                    self.expect_symbol(Symbol::Eq)?;
                }
                let value = self.calculation(|parser| parser.is_symbol(0, Symbol::Comma))?;
                if let (
                    RaiseOption::Code,
                    Calculation::Simple(Expression::Constant(Value::Text(code))),
                ) = (option, &value)
                {
                    codes::find(code)?;
                }
                raise.options.push((option, value));
                if !self.take_symbol(Symbol::Comma) {
                    break;
                }
            }
        }
        self.expect_symbol(Symbol::SemiColon)?;
        Ok(Step::Raise(raise))
    }

    /// Reads a statement of SQL, and what gets its result.
    fn statement(&mut self) -> Result<Step> {
        let start = self.position;
        // INSERT has an INTO of its own.
        if self.take("INSERT") {
            self.take("INTO");
        }
        self.until(|parser| parser.is_at("INTO"));
        let before = (start, self.position);
        let into = match self.take("INTO") {
            true => Some(self.into()?),
            false => None,
        };
        let after = self.until(|parser| parser.is_at("INTO"));
        self.expect_symbol(Symbol::SemiColon)?;
        let sql = format!("{} {}", self.sql(before)?, self.sql(after)?);
        let mut prepared = self.prepare(sql.trim())?;
        let returns = match &mut prepared.parsed.statement {
            Statement::Select(select) => {
                // One more than needed shows whether STRICT is met.
                if let (Some(into), None) = (&into, &select.limit) {
                    let limit = 1 + i64::from(into.is_strict);
                    select.limit = Some(Expression::Constant(Value::Integer(limit)));
                }
                true
            }
            Statement::Insert(insert) => !insert.returning.is_empty(),
            Statement::Update(update) => !update.returning.is_empty(),
            Statement::Delete(delete) => !delete.returning.is_empty(),
            _ => return unsupported("this statement"),
        };
        match (returns, &into) {
            (true, None) => {
                syntax("a query in a function needs INTO, or PERFORM instead of SELECT")
            }
            (false, Some(_)) => syntax("INTO needs a statement that returns rows"),
            _ => Ok(Step::Run(Box::new(prepared), into)),
        }
    }

    fn into(&mut self) -> Result<Into> {
        let is_strict = self.take("STRICT");
        let is_row = matches!(self.peek(0), Some(Token::Word { value, .. }) if self.names.is_row(value))
            && !self.is_symbol(1, Symbol::Period);
        if is_row {
            let name = self.name("a row")?;
            return match self.is_symbol(0, Symbol::Comma) {
                true => syntax(format!("INTO can only have the row {name:?} alone")),
                false => Ok(Into {
                    targets: Targets::Row(name),
                    is_strict,
                }),
            };
        }
        let mut targets = vec![self.target()?];
        while self.take_symbol(Symbol::Comma) {
            targets.push(self.target()?);
        }
        Ok(Into {
            targets: Targets::Values(targets),
            is_strict,
        })
    }
}

/// Splits the message of RAISE at each `%`. `%%` stands for one that stays.
fn message_parts(format: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut characters = format.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '%' && characters.next_if_eq(&'%').is_none() {
            parts.push(String::new());
        } else if let Some(part) = parts.last_mut() {
            part.push(character);
        }
    }
    parts
}
