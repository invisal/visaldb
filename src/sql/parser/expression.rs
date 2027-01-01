//! Expressions. What binds more strongly is lower in this list, as in PostgreSQL:
//!
//! | Binds | What |
//! |---|---|
//! | 10 | `OR` |
//! | 20 | `AND` |
//! | 30 | `NOT` before something |
//! | 40 | `IS`, `NOTNULL` |
//! | 50 | `=` `<>` `<` `<=` `>` `>=` `~` `~~` and those like them |
//! | 60 | `BETWEEN` `IN` `LIKE` `ILIKE` |
//! | 70 | every other operator: `\|\|` `->` `->>` `@@` `&` `\|` |
//! | 80 | `+` `-` |
//! | 90 | `*` `/` `%`, and a sign before something |
//! | 100 | `^` |
//! | 120 | `COLLATE` |
//! | 130 | `[1]` |
//! | 140 | `::` |
//!
//! Operators of the same row are read from left to right.

use super::tree::{
    Access, Argument, Arguments, Binary, Expr, Function, Name, OrderBy, Path, TrimSide, Unary,
    Window,
};
use super::{Parser, unsupported};
use crate::Result;
use crate::sql::token::{Symbol, Token};

const OR: u8 = 10;
const AND: u8 = 20;
const NOT: u8 = 30;
const IS: u8 = 40;
const COMPARISON: u8 = 50;
const BETWEEN: u8 = 60;
const OTHER: u8 = 70;
const PLUS: u8 = 80;
const MULTIPLY: u8 = 90;
const POWER: u8 = 100;
const TIME_ZONE: u8 = 110;
const COLLATE: u8 = 120;
const BRACKET: u8 = 130;
const CAST: u8 = 140;

/// Words that start or end a part of a statement, so they are no names without quotes. This
/// is why `SELECT FROM t` says that an expression is missing, and not that `t` is too much.
const RESERVED: [&str; 24] = [
    "SELECT",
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
    "AS",
    "ON",
    "THEN",
    "ELSE",
    "END",
    "WHEN",
    "AND",
    "OR",
    "INTO",
    "USING",
    "RETURNING",
    "JOIN",
    "IN",
];

/// Functions that are written without parentheses.
const WITHOUT_PARENTHESES: [&str; 8] = [
    "CURRENT_DATE",
    "CURRENT_TIMESTAMP",
    "LOCALTIMESTAMP",
    "CURRENT_TIME",
    "LOCALTIME",
    "USER",
    "CURRENT_CATALOG",
    "CURRENT_SCHEMA",
];

const INTERVAL_UNITS: [&str; 18] = [
    "YEAR",
    "YEARS",
    "MONTH",
    "MONTHS",
    "WEEK",
    "WEEKS",
    "DAY",
    "DAYS",
    "HOUR",
    "HOURS",
    "MINUTE",
    "MINUTES",
    "SECOND",
    "SECONDS",
    "MILLISECOND",
    "MILLISECONDS",
    "MICROSECOND",
    "MICROSECONDS",
];

/// The operator that a symbol is between two values, and how strongly it binds.
fn binary(symbol: Symbol) -> Option<(Binary, u8)> {
    let regex = |negated, ignores_case| Binary::RegexMatch {
        negated,
        ignores_case,
    };
    let like = |negated, ignores_case| Binary::LikeMatch {
        negated,
        ignores_case,
    };
    Some(match symbol {
        Symbol::Eq => (Binary::Eq, COMPARISON),
        Symbol::Neq | Symbol::NotEq => (Binary::NotEq, COMPARISON),
        Symbol::Lt => (Binary::Lt, COMPARISON),
        Symbol::LtEq => (Binary::LtEq, COMPARISON),
        Symbol::Gt => (Binary::Gt, COMPARISON),
        Symbol::GtEq => (Binary::GtEq, COMPARISON),
        Symbol::Tilde => (regex(false, false), COMPARISON),
        Symbol::TildeAsterisk => (regex(false, true), COMPARISON),
        Symbol::NotTilde => (regex(true, false), COMPARISON),
        Symbol::NotTildeAsterisk => (regex(true, true), COMPARISON),
        Symbol::DoubleTilde => (like(false, false), COMPARISON),
        Symbol::DoubleTildeAsterisk => (like(false, true), COMPARISON),
        Symbol::NotDoubleTilde => (like(true, false), COMPARISON),
        Symbol::NotDoubleTildeAsterisk => (like(true, true), COMPARISON),
        Symbol::Spaceship => (Binary::Other("<=>"), COMPARISON),
        Symbol::StringConcat => (Binary::StringConcat, OTHER),
        Symbol::Ampersand => (Binary::BitwiseAnd, OTHER),
        Symbol::Pipe => (Binary::BitwiseOr, OTHER),
        Symbol::Arrow => (Binary::Arrow, OTHER),
        Symbol::LongArrow => (Binary::LongArrow, OTHER),
        Symbol::AtAt => (Binary::AtAt, OTHER),
        Symbol::HashArrow
        | Symbol::HashLongArrow
        | Symbol::AtArrow
        | Symbol::ArrowAt
        | Symbol::Overlap
        | Symbol::Sharp
        | Symbol::ShiftLeft
        | Symbol::ShiftRight
        | Symbol::AtSign => (Binary::Other(symbol.text()), OTHER),
        Symbol::Plus => (Binary::Plus, PLUS),
        Symbol::Minus => (Binary::Minus, PLUS),
        Symbol::Mul => (Binary::Multiply, MULTIPLY),
        Symbol::Div => (Binary::Divide, MULTIPLY),
        Symbol::Mod => (Binary::Modulo, MULTIPLY),
        Symbol::Caret => (Binary::Other("^"), POWER),
        _ => return None,
    })
}

impl<'a> Parser<'a> {
    pub fn expression(&mut self) -> Result<Expr> {
        self.operand(0)
    }

    /// Reads an expression with the operators after it that bind more strongly than
    /// `precedence`.
    fn operand(&mut self, precedence: u8) -> Result<Expr> {
        self.enter()?;
        let mut left = self.prefix()?;
        loop {
            let next = self.next_precedence();
            if next <= precedence {
                break;
            }
            left = self.infix(left, next)?;
        }
        self.leave();
        Ok(left)
    }

    /// How strongly the next token binds what is before it. 0 if it is no operator.
    fn next_precedence(&self) -> u8 {
        let word = match self.peek() {
            Some(Token::Symbol(Symbol::DoubleColon)) => return CAST,
            Some(Token::Symbol(Symbol::LBracket)) => return BRACKET,
            Some(Token::Symbol(symbol)) => return binary(*symbol).map_or(0, |(_, binds)| binds),
            Some(Token::Word {
                value,
                quoted: false,
            }) => value,
            _ => return 0,
        };
        // No keyword here is shorter or longer.
        if !(2..=8).contains(&word.len()) {
            return 0;
        }
        let is = |keyword: &str| word.eq_ignore_ascii_case(keyword);
        if is("AND") {
            AND
        } else if is("OR") {
            OR
        } else if is("IS") || is("NOTNULL") || is("ISNULL") {
            IS
        } else if is("IN") || is("BETWEEN") || is("LIKE") || is("ILIKE") || is("SIMILAR") {
            BETWEEN
        } else if is("NOT") {
            let after = |keyword: &str| self.is_nth(1, keyword);
            if after("IN")
                || after("BETWEEN")
                || after("LIKE")
                || after("ILIKE")
                || after("SIMILAR")
            {
                BETWEEN
            } else if after("NULL") && !self.in_column {
                IS
            } else {
                0
            }
        } else if is("COLLATE") && !self.in_column {
            COLLATE
        } else if is("AT") && self.is_nth(1, "TIME") && self.is_nth(2, "ZONE") {
            TIME_ZONE
        } else if is("OPERATOR") && self.is_symbol_nth(1, Symbol::LParen) {
            self.written_operator()
                .map_or(BETWEEN, |(_, binds, _)| binds)
        } else {
            0
        }
    }

    /// `OPERATOR(pg_catalog.=)`, which is how tools that read the catalog of PostgreSQL
    /// write `=`. Returns the operator, and how many tokens it has.
    fn written_operator(&self) -> Option<(Binary, u8, usize)> {
        let (symbol, length) = match (self.peek_nth(2), self.peek_nth(3), self.peek_nth(4)) {
            (Some(schema), Some(Token::Symbol(Symbol::Period)), Some(Token::Symbol(symbol)))
                if schema.is("pg_catalog") =>
            {
                (*symbol, 6)
            }
            (Some(Token::Symbol(symbol)), ..) => (*symbol, 4),
            _ => return None,
        };
        let (operator, binds) = binary(symbol)?;
        self.is_symbol_nth(length - 1, Symbol::RParen)
            .then_some((operator, binds, length))
    }

    fn prefix(&mut self) -> Result<Expr> {
        let Some(token) = self.peek() else {
            return self.expected("an expression");
        };
        let value = match token {
            Token::Number(digits) => Expr::Number((*digits).to_owned()),
            Token::Text(text) => Expr::Text(text.clone().into_owned()),
            Token::Hex(digits) => Expr::Hex((*digits).to_owned()),
            Token::Parameter(name) => Expr::Parameter((*name).to_owned()),
            Token::Symbol(Symbol::LParen) => return self.parenthesized(),
            Token::Symbol(
                symbol @ (Symbol::Minus | Symbol::Plus | Symbol::Tilde | Symbol::AtSign),
            ) => {
                self.at += 1;
                let operator = match symbol {
                    Symbol::Minus => Unary::Minus,
                    Symbol::Plus => Unary::Plus,
                    other => Unary::Other(other.text()),
                };
                return Ok(Expr::Unary(operator, Box::new(self.operand(MULTIPLY)?)));
            }
            Token::Word {
                value,
                quoted: false,
            } => return self.word(value),
            Token::Word { .. } => return self.name_or_call(),
            Token::Symbol(_) => return self.expected("an expression"),
        };
        self.at += 1;
        Ok(value)
    }

    /// Reads what starts with a word that is not in quotes.
    fn word(&mut self, word: &str) -> Result<Expr> {
        let is = |keyword: &str| word.eq_ignore_ascii_case(keyword);
        let is_call = self.is_symbol_nth(1, Symbol::LParen);
        if is("NULL") || is("TRUE") || is("FALSE") {
            self.at += 1;
            return Ok(match is("NULL") {
                true => Expr::Null,
                false => Expr::Boolean(is("TRUE")),
            });
        }
        if is("NOT") {
            self.at += 1;
            if self.is_nth(0, "EXISTS") && self.is_symbol_nth(1, Symbol::LParen) {
                return self.exists(true);
            }
            return Ok(Expr::Unary(Unary::Not, Box::new(self.operand(NOT)?)));
        }
        if is("CASE") {
            return self.case();
        }
        if is("INTERVAL") && matches!(self.peek_nth(1), Some(Token::Text(_))) {
            return self.interval();
        }
        if is("ARRAY") && self.is_symbol_nth(1, Symbol::LBracket) {
            self.at += 2;
            let mut values = Vec::new();
            if !self.is_symbol(Symbol::RBracket) {
                values = self.list(Self::expression)?;
            }
            self.expect_symbol(Symbol::RBracket)?;
            return Ok(Expr::Array(values));
        }
        if is("DATE") || is("TIMESTAMP") || is("TIMESTAMPTZ") || is("TIME") {
            // `DATE '2026-12-31'`. Without a text after it, it is a name.
            let start = self.at;
            if let Ok(data_type) = self.data_type()
                && let Some(Token::Text(text)) = self.peek()
            {
                self.at += 1;
                return Ok(Expr::TypedText(
                    Box::new(data_type),
                    text.clone().into_owned(),
                ));
            }
            self.at = start;
        }
        if is_call {
            if is("EXISTS") {
                return self.exists(false);
            }
            if is("CAST") {
                self.at += 2;
                let value = self.expression()?;
                self.expect("AS")?;
                let data_type = self.data_type()?;
                self.expect_symbol(Symbol::RParen)?;
                return Ok(Expr::Cast(Box::new(value), Box::new(data_type)));
            }
            if is("EXTRACT") {
                return self.extract();
            }
            if is("POSITION") {
                self.at += 2;
                let wanted = Box::new(self.operand(BETWEEN)?);
                self.expect("IN")?;
                let text = Box::new(self.expression()?);
                self.expect_symbol(Symbol::RParen)?;
                return Ok(Expr::Position { wanted, text });
            }
            if is("SUBSTRING") {
                return self.substring();
            }
            if is("TRIM") {
                return self.trim();
            }
            if is("TRY_CAST") || is("SAFE_CAST") {
                return unsupported(format!("{}, use CAST", word.to_ascii_uppercase()));
            }
        } else if WITHOUT_PARENTHESES.iter().any(|name| is(name)) {
            self.at += 1;
            return Ok(Expr::Function(Box::new(Function {
                name: vec![Name::new(&word.to_ascii_lowercase())],
                arguments: Arguments::None,
                distinct: None,
                order: Vec::new(),
                over: None,
                other: None,
            })));
        }
        if RESERVED.iter().any(|keyword| is(keyword)) {
            return self.expected("an expression");
        }
        self.name_or_call()
    }

    /// Reads a name, such as `a` or `t.a`, or the call of a function.
    fn name_or_call(&mut self) -> Result<Expr> {
        let mut path = self.path("a name")?;
        if self.is_symbol(Symbol::LParen) {
            return Ok(Expr::Function(Box::new(self.call(path)?)));
        }
        Ok(match path.len() {
            1 => Expr::Name(path.remove(0)),
            _ => Expr::Path(path),
        })
    }

    /// Reads what is in parentheses: an expression, a query, or several values.
    fn parenthesized(&mut self) -> Result<Expr> {
        self.expect_symbol(Symbol::LParen)?;
        let inner = if self.is_query_nth(0) {
            Expr::Subquery(Box::new(self.query()?))
        } else {
            let mut values = self.list(Self::expression)?;
            match values.len() {
                1 => Expr::Nested(Box::new(values.remove(0))),
                _ => Expr::Row(values),
            }
        };
        self.expect_symbol(Symbol::RParen)?;
        // `(row).field`
        let mut fields = Vec::new();
        while self.is_symbol(Symbol::Period) && matches!(self.peek_nth(1), Some(Token::Word { .. }))
        {
            self.at += 1;
            fields.push(Access::Field(self.name("a name")?));
        }
        Ok(match fields.is_empty() {
            true => inner,
            false => Expr::Access(Box::new(inner), fields),
        })
    }

    /// At EXISTS.
    fn exists(&mut self, negated: bool) -> Result<Expr> {
        self.at += 2;
        let query = Box::new(self.query()?);
        self.expect_symbol(Symbol::RParen)?;
        Ok(Expr::Exists { query, negated })
    }

    fn case(&mut self) -> Result<Expr> {
        self.expect("CASE")?;
        let mut operand = None;
        if !self.is("WHEN") {
            operand = Some(Box::new(self.expression()?));
        }
        let mut branches = Vec::new();
        self.expect("WHEN")?;
        loop {
            let when = self.expression()?;
            self.expect("THEN")?;
            branches.push((when, self.expression()?));
            if !self.take("WHEN") {
                break;
            }
        }
        let mut otherwise = None;
        if self.take("ELSE") {
            otherwise = Some(Box::new(self.expression()?));
        }
        self.expect("END")?;
        Ok(Expr::Case {
            operand,
            branches,
            otherwise,
        })
    }

    /// `INTERVAL '1 day'` or `INTERVAL '1' DAY`.
    fn interval(&mut self) -> Result<Expr> {
        self.at += 1;
        let value = Box::new(self.prefix()?);
        let mut unit = None;
        if let Some(Token::Word {
            value,
            quoted: false,
        }) = self.peek()
            && INTERVAL_UNITS
                .iter()
                .any(|unit| value.eq_ignore_ascii_case(unit))
        {
            self.at += 1;
            unit = Some(value.to_ascii_uppercase());
        }
        let mut has_more = false;
        if unit.is_some() && self.take_symbol(Symbol::LParen) {
            self.expression()?;
            self.expect_symbol(Symbol::RParen)?;
            has_more = true;
        }
        if unit.is_some() && self.is_nth(0, "TO") {
            self.at += 2;
            has_more = true;
        }
        Ok(Expr::Interval {
            value,
            unit,
            has_more,
        })
    }

    /// `EXTRACT(year FROM time)`.
    fn extract(&mut self) -> Result<Expr> {
        self.at += 2;
        let field = match self.next() {
            Some(Token::Word { value, .. }) => value.to_ascii_uppercase(),
            Some(Token::Text(text)) => text.to_ascii_uppercase(),
            _ => {
                self.at -= 1;
                return self.expected("a part of a time, such as YEAR");
            }
        };
        self.expect("FROM")?;
        let time = Box::new(self.expression()?);
        self.expect_symbol(Symbol::RParen)?;
        Ok(Expr::Extract { field, time })
    }

    /// `SUBSTRING(text FROM 2 FOR 3)` or `SUBSTRING(text, 2, 3)`.
    fn substring(&mut self) -> Result<Expr> {
        self.at += 2;
        let text = Box::new(self.expression()?);
        let mut from = None;
        if self.take("FROM") || self.take_symbol(Symbol::Comma) {
            from = Some(Box::new(self.expression()?));
        }
        let mut length = None;
        if self.take("FOR") || self.take_symbol(Symbol::Comma) {
            length = Some(Box::new(self.expression()?));
        }
        self.expect_symbol(Symbol::RParen)?;
        Ok(Expr::Substring { text, from, length })
    }

    /// `TRIM(text)`, `TRIM(BOTH 'x' FROM text)` or `TRIM(text, 'x')`.
    fn trim(&mut self) -> Result<Expr> {
        self.at += 2;
        let side = if self.take("BOTH") {
            Some(TrimSide::Both)
        } else if self.take("LEADING") {
            Some(TrimSide::Leading)
        } else if self.take("TRAILING") {
            Some(TrimSide::Trailing)
        } else {
            None
        };
        // `TRIM(LEADING FROM text)`
        let only_side = side.is_some() && self.take("FROM");
        let mut text = Box::new(self.expression()?);
        let mut what = None;
        if !only_side && self.take("FROM") {
            what = Some(std::mem::replace(&mut text, Box::new(self.expression()?)));
        } else if self.take_symbol(Symbol::Comma) {
            // The same as the function, which has its arguments in this order.
            let mut arguments = vec![Argument::Value(*text)];
            arguments.extend(
                self.list(Self::expression)?
                    .into_iter()
                    .map(Argument::Value),
            );
            self.expect_symbol(Symbol::RParen)?;
            let name = match side {
                None | Some(TrimSide::Both) => "btrim",
                Some(TrimSide::Leading) => "ltrim",
                Some(TrimSide::Trailing) => "rtrim",
            };
            return Ok(Expr::Function(Box::new(Function {
                name: vec![Name::new(name)],
                arguments: Arguments::List(arguments),
                distinct: None,
                order: Vec::new(),
                over: None,
                other: None,
            })));
        }
        self.expect_symbol(Symbol::RParen)?;
        Ok(Expr::Trim { side, what, text })
    }

    /// Reads the arguments of a call, and what comes after them. At the parenthesis.
    fn call(&mut self, name: Path) -> Result<Function> {
        let shown = || super::tree::shown(&name);
        self.expect_symbol(Symbol::LParen)?;
        let mut function = Function {
            name: Vec::new(),
            arguments: Arguments::List(Vec::new()),
            distinct: None,
            order: Vec::new(),
            over: None,
            other: None,
        };
        if self.is_query_nth(0) {
            function.arguments = Arguments::Query(Box::new(self.query()?));
        } else if !self.is_symbol(Symbol::RParen) {
            if self.take("DISTINCT") {
                function.distinct = Some(true);
            } else if self.is_nth(0, "ALL") && !self.is_symbol_nth(1, Symbol::RParen) {
                self.at += 1;
                function.distinct = Some(false);
            }
            function.arguments = Arguments::List(self.list(Self::argument)?);
            if self.take_all(&["ORDER", "BY"]) {
                function.order = self.list(Self::order_term)?;
            }
            if self.is_nth(0, "LIMIT") || self.is_nth(0, "SEPARATOR") {
                return unsupported(format!("this use of {}", shown()));
            }
        }
        self.expect_symbol(Symbol::RParen)?;
        let open = |parser: &Self| parser.is_symbol_nth(1, Symbol::LParen);
        if self.is_nth(0, "FILTER") && open(self) {
            return unsupported(format!("FILTER after {}", shown()));
        }
        if self.is_nth(0, "WITHIN") && self.is_nth(1, "GROUP") {
            return unsupported(format!("WITHIN GROUP after {}", shown()));
        }
        if self.is_nth(0, "OVER") && open(self) {
            self.at += 2;
            function.over = Some(self.window()?);
        }
        function.name = name;
        Ok(function)
    }

    fn argument(&mut self) -> Result<Argument> {
        if self.take_symbol(Symbol::Mul) {
            return Ok(Argument::All);
        }
        if let Some(length) = self.all_of() {
            self.at += length;
            return Ok(Argument::AllOf);
        }
        if matches!(self.peek(), Some(Token::Word { .. }))
            && matches!(self.peek_nth(1), Some(Token::Symbol(Symbol::Assignment)))
        {
            return unsupported("an argument with a name");
        }
        Ok(Argument::Value(self.expression()?))
    }

    /// Returns how many tokens `t.*` has, if it is next.
    pub(super) fn all_of(&self) -> Option<usize> {
        let mut length = 0;
        while matches!(self.peek_nth(length), Some(Token::Word { .. }))
            && self.is_symbol_nth(length + 1, Symbol::Period)
        {
            length += 2;
        }
        (length > 0 && self.is_symbol_nth(length, Symbol::Mul)).then_some(length + 1)
    }

    /// Reads what is in the parentheses after OVER.
    fn window(&mut self) -> Result<Window> {
        let mut window = Window {
            partition: Vec::new(),
            order: Vec::new(),
            has_more: false,
        };
        if self.take_all(&["PARTITION", "BY"]) {
            window.partition = self.list(Self::expression)?;
        }
        if self.take_all(&["ORDER", "BY"]) {
            window.order = self.list(Self::order_term)?;
        }
        if !self.is_symbol(Symbol::RParen) {
            // A frame, or the name of another window.
            window.has_more = true;
            let mut depth = 0_usize;
            while let Some(token) = self.peek() {
                match token {
                    Token::Symbol(Symbol::LParen) => depth += 1,
                    Token::Symbol(Symbol::RParen) if depth == 0 => break,
                    Token::Symbol(Symbol::RParen) => depth -= 1,
                    _ => {}
                }
                self.at += 1;
            }
        }
        self.expect_symbol(Symbol::RParen)?;
        Ok(window)
    }

    /// One value of ORDER BY.
    pub(super) fn order_term(&mut self) -> Result<OrderBy> {
        let value = self.expression()?;
        let mut term = OrderBy {
            value,
            descending: None,
            nulls_first: None,
            has_using: false,
        };
        if self.take("ASC") {
            term.descending = Some(false);
        } else if self.take("DESC") {
            term.descending = Some(true);
        } else if self.is_nth(0, "USING") && matches!(self.peek_nth(1), Some(Token::Symbol(_))) {
            self.at += 2;
            term.has_using = true;
        }
        if self.take("NULLS") {
            term.nulls_first = Some(match self.take("FIRST") {
                true => true,
                false => {
                    self.expect("LAST")?;
                    false
                }
            });
        }
        Ok(term)
    }

    /// Reads an operator and what is after it. `binds` is what `next_precedence` said.
    fn infix(&mut self, left: Expr, binds: u8) -> Result<Expr> {
        let left = Box::new(left);
        match self.peek() {
            Some(Token::Symbol(Symbol::DoubleColon)) => {
                self.at += 1;
                Ok(Expr::Cast(left, Box::new(self.data_type()?)))
            }
            Some(Token::Symbol(Symbol::LBracket)) => self.subscript(left),
            Some(Token::Symbol(symbol)) => {
                let Some((operator, _)) = binary(*symbol) else {
                    return self.expected("an operator");
                };
                self.at += 1;
                self.binary(left, operator, binds)
            }
            _ => self.word_infix(left, binds),
        }
    }

    /// Reads what is after an operator between two values.
    fn binary(&mut self, left: Box<Expr>, operator: Binary, binds: u8) -> Result<Expr> {
        let is_all = self.is_nth(0, "ALL");
        let is_any = self.is_nth(0, "ANY") || self.is_nth(0, "SOME");
        if (is_all || is_any) && self.is_symbol_nth(1, Symbol::LParen) {
            let is_comparison = matches!(
                operator,
                Binary::Eq
                    | Binary::NotEq
                    | Binary::Lt
                    | Binary::LtEq
                    | Binary::Gt
                    | Binary::GtEq
                    | Binary::RegexMatch { .. }
                    | Binary::LikeMatch { .. }
            );
            if !is_comparison {
                let reason = format!(
                    "{} cannot be before ANY or ALL, only a comparison such as = can",
                    operator.text()
                );
                return Err(self.error(reason));
            }
            self.at += 2;
            let right = match self.is_query_nth(0) {
                true => Expr::Subquery(Box::new(self.query()?)),
                false => self.expression()?,
            };
            self.expect_symbol(Symbol::RParen)?;
            return Ok(Expr::AnyOrAll {
                left,
                operator,
                right: Box::new(right),
                is_all,
            });
        }
        Ok(Expr::Binary(left, operator, Box::new(self.operand(binds)?)))
    }

    /// `[1]` after a value.
    fn subscript(&mut self, left: Box<Expr>) -> Result<Expr> {
        self.at += 1;
        let mut access = Access::Slice;
        if !self.is_symbol(Symbol::Colon) {
            access = Access::Index(self.expression()?);
        }
        if self.take_symbol(Symbol::Colon) {
            access = Access::Slice;
            if !self.is_symbol(Symbol::RBracket) {
                self.expression()?;
            }
        }
        self.expect_symbol(Symbol::RBracket)?;
        Ok(match *left {
            Expr::Access(root, mut all) => {
                all.push(access);
                Expr::Access(root, all)
            }
            root => Expr::Access(Box::new(root), vec![access]),
        })
    }

    /// Reads an operator that is a word, and what is after it.
    fn word_infix(&mut self, left: Box<Expr>, binds: u8) -> Result<Expr> {
        if self.take("AND") {
            return self.binary(left, Binary::And, binds);
        }
        if self.take("OR") {
            return self.binary(left, Binary::Or, binds);
        }
        if self.take("IS") {
            return self.is_something(left, binds);
        }
        if self.take("NOTNULL") {
            return Ok(Expr::IsNotNull(left));
        }
        if self.take("ISNULL") {
            return Ok(Expr::IsNull(left));
        }
        if self.take("COLLATE") {
            let collation = self.path("a collation")?;
            // What a text has anyway.
            let is_default = matches!(&collation[..], [schema, name] if schema.is("pg_catalog") && name.value == "default");
            return Ok(match is_default {
                true => *left,
                false => Expr::Collate(left),
            });
        }
        if self.is_nth(0, "AT") {
            return unsupported("AT TIME ZONE, all times are UTC");
        }
        if self.is_nth(0, "OPERATOR") {
            let Some((operator, binds, length)) = self.written_operator() else {
                self.at += 2;
                return self.expected("an operator of pg_catalog, such as OPERATOR(pg_catalog.=)");
            };
            self.at += length;
            return self.binary(left, operator, binds);
        }
        let negated = self.take("NOT");
        if negated && self.take("NULL") {
            return Ok(Expr::IsNotNull(left));
        }
        if self.take("IN") {
            self.expect_symbol(Symbol::LParen)?;
            let found = match self.is_query_nth(0) {
                true => Expr::InQuery {
                    value: left,
                    query: Box::new(self.query()?),
                    negated,
                },
                false => Expr::InList {
                    value: left,
                    list: self.list(Self::expression)?,
                    negated,
                },
            };
            self.expect_symbol(Symbol::RParen)?;
            return Ok(found);
        }
        if self.take("BETWEEN") {
            let low = Box::new(self.operand(BETWEEN)?);
            self.expect("AND")?;
            let high = Box::new(self.operand(BETWEEN)?);
            return Ok(Expr::Between {
                value: left,
                low,
                high,
                negated,
            });
        }
        let ignores_case = self.is_nth(0, "ILIKE");
        if self.take("LIKE") || self.take("ILIKE") {
            let any = self.is_nth(0, "ANY") && self.is_symbol_nth(1, Symbol::LParen);
            self.at += usize::from(any);
            let pattern = Box::new(self.operand(BETWEEN)?);
            let mut escape = None;
            if self.take("ESCAPE") {
                escape = Some(Box::new(self.operand(BETWEEN)?));
            }
            return Ok(Expr::Like {
                value: left,
                pattern,
                escape,
                any,
                ignores_case,
                negated,
            });
        }
        if self.is_nth(0, "SIMILAR") {
            return unsupported("SIMILAR TO, use LIKE or ~");
        }
        self.expected("an operator")
    }

    /// Reads what is after IS.
    fn is_something(&mut self, left: Box<Expr>, binds: u8) -> Result<Expr> {
        let negated = self.take("NOT");
        if self.take("NULL") {
            return Ok(match negated {
                true => Expr::IsNotNull(left),
                false => Expr::IsNull(left),
            });
        }
        if self.take("DISTINCT") {
            self.expect("FROM")?;
            let right = Box::new(self.operand(binds)?);
            return Ok(Expr::IsDistinct {
                left,
                right,
                negated,
            });
        }
        for word in ["TRUE", "FALSE", "UNKNOWN"] {
            if self.is(word) {
                return unsupported(format!("IS {word}, compare with = or use IS NULL"));
            }
        }
        self.expected("NULL or DISTINCT FROM")
    }
}
