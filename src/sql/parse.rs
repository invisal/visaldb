//! Turns SQL text into our syntax tree. Only this file uses the `sqlparser`
//! crate, so that it can be replaced.
//!
//! The crate understands much more SQL than we do. Ignoring a part that we do not
//! know would give wrong results, so it must be an error. To not miss anything, we
//! take out the parts we know, and compare the rest with an empty statement.

use std::{collections::HashMap, ops::Range, sync::LazyLock};

use sqlparser::{
    ast::{self, Expr, Ident, ObjectName, ObjectNamePart, Spanned},
    dialect::PostgreSqlDialect,
    keywords::Keyword,
    parser::Parser,
    tokenizer::{Token, TokenWithSpan, Tokenizer},
};

use super::branch;
use super::copy::{Copy, Format};
use super::like::Like;
use super::pg::{self, functions::PgFunction};
use super::scalar::{Part, ScalarFunction};
use super::search::SearchFunction;
use super::sequence;
use super::syntax::{
    AlterTable, Arithmetic, CheckDefinition, ColumnDefinition, Combined, Comparison,
    ConflictTarget, ConflictUpdate, Constraint, CreateIndex, CreateTable, CreateView, Delete,
    Direction, Drop, Expression, ForeignKeyDefinition, FromTable, Function, Insert, InsertSource,
    MAX_DEPTH, OnConflict, Operation, OrderTerm, Parsed, Select, SelectItem, SeriesDefinition,
    SizeFunction, Statement, Subquery, TableChange, TableReference, Unique, Update, Wanted,
};
use super::text::{Side, TextFunction};
use super::time::{self, TimeFunction};
use super::trigger;
use super::words::Words;
use crate::relational::series::Keep;
use crate::{
    Error, Result,
    btree::Order,
    relational::{Decimal, KeyPart, MAX_DIGITS, Numbering, OnDelete, Size, Type, Value, series},
};

/// Most tokens in one part of a statement, where commas separate parts. Each could
/// make the tree one level deeper, and a very deep one would overflow the stack.
const MAX_TOKENS: usize = 4_000;

/// Parses one statement.
///
/// Never turn an expression of the crate back into text, for example for an error.
/// This needs so much stack for each level that it can overflow.
pub fn parse(sql: &str) -> Result<Parsed> {
    parse_statement(sql, None).map_err(|error| as_written(error, sql))
}

/// Parses one statement, and returns it with its shape: see [`shape`](super::shape()). Both
/// are made from the same tokens, so the shape costs little more.
pub fn parse_with_shape(sql: &str) -> Result<(Parsed, String)> {
    let mut shape = String::new();
    let parsed = parse_statement(sql, Some(&mut shape));
    Ok((parsed.map_err(|error| as_written(error, sql))?, shape))
}

/// What the tokenizer or the parser of the crate says, in the words of our own errors:
/// `Expected: end of statement, found: users at Line: 1, Column: 15` becomes
/// `expected end of statement, not users, at line 1, column 15`.
pub(super) fn syntax_error(error: impl ToString) -> Error {
    let text = error.to_string();
    let text = text.strip_prefix("sql parser error: ").unwrap_or(&text);
    let place = |text: &str| {
        text.replace(" at Line: ", ", at line ")
            .replace(", Column: ", ", column ")
    };
    let parts = text.strip_prefix("Expected: ");
    Error::Syntax(match parts.and_then(|rest| rest.rsplit_once(", found: ")) {
        Some((expected, "EOF")) => format!("expected {expected}, not the end of the statement"),
        Some((expected, found)) => format!("expected {expected}, not {}", place(found)),
        None => {
            let mut text = place(text);
            if let Some(first) = text.get_mut(..1) {
                first.make_ascii_lowercase();
            }
            text
        }
    })
}

/// Shows the word that an error is about as it was written. The parser gets words without
/// quotes in lower case, so it says `selec` for `SELEC`.
fn as_written(error: Error, sql: &str) -> Error {
    let Error::Syntax(reason) = &error else {
        return error;
    };
    let written = || {
        let (start, place) = reason.rsplit_once(", at line ")?;
        let (before, word) = start.rsplit_once(", not ")?;
        let (line, column) = place.split_once(", column ")?;
        let line = sql
            .lines()
            .nth(line.parse::<usize>().ok()?.checked_sub(1)?)?;
        let from = column.parse::<usize>().ok()?.checked_sub(1)?;
        let original: String = line.chars().skip(from).take(word.chars().count()).collect();
        let is_same = original.eq_ignore_ascii_case(word) && original != word;
        is_same.then(|| format!("{before}, not {original}, at line {place}"))
    };
    written().map_or(error, Error::Syntax)
}

fn parse_statement(sql: &str, shape: Option<&mut String>) -> Result<Parsed> {
    let tokens = written_tokens(sql)?;
    if let Some(shape) = shape {
        // Before anything is changed for the parser: of what was written.
        let written = tokens.iter().map(|token| &token.token);
        *shape = super::shape::of(written, sql.len());
    }
    let mut tokens = for_parser(tokens)?;
    if let Some(statement) = other_statement(sql, &tokens)? {
        return Ok(Parsed {
            statement,
            subqueries: Vec::new(),
            parameters: 0,
            uses_sizes: false,
            uses_catalog: false,
            arrays: Vec::new(),
        });
    }
    // First, as what follows looks at the first words of the statement.
    let series = take_series(&mut tokens)?;
    let view_query = view_query(sql, &tokens);
    let conditions = conditions(sql, &tokens);
    name_conflict_expressions(sql, &mut tokens);
    let identities = take_identity_options(&mut tokens)?;
    let mut converter = Converter {
        series,
        item_names: returned_names(&tokens).into_iter(),
        all_item_names: all_item_names(&tokens),
        start: start(&tokens),
        view_query,
        conditions,
        identities: identities.into_iter(),
        ..Converter::default()
    };
    let mut statements = parse_tokens(tokens)?.into_iter();
    let (Some(statement), None) = (statements.next(), statements.next()) else {
        return Err(Error::Syntax("expected exactly one statement".into()));
    };
    let statement = converter.statement(statement)?;
    if let (Statement::CreateTable(_), [_, ..]) = (&statement, &converter.subqueries[..]) {
        return unsupported("a query inside CREATE TABLE");
    }
    let mut parsed = Parsed {
        statement,
        subqueries: converter.subqueries,
        parameters: converter.parameters,
        uses_sizes: converter.uses_sizes,
        uses_catalog: converter.uses_catalog,
        arrays: converter.arrays,
    };
    if parsed
        .subqueries
        .iter()
        .any(|each| each.wanted == Wanted::Rows)
    {
        parsed.arrange();
    }
    Ok(parsed)
}

/// Reads the condition of a CHECK or of a partial index.
pub fn parse_condition(text: &str) -> Result<Expression> {
    let parsed = parse(&format!("SELECT {text}"))?;
    // Nothing would run the query, or have a value for the parameter.
    if !parsed.subqueries.is_empty() || parsed.parameters > 0 {
        return unsupported("a query or a parameter in a condition of a table");
    }
    if let Statement::Select(mut select) = parsed.statement
        && let Some(SelectItem::Expression { expression, .. }) = select.items.pop()
        && select == Select::default()
    {
        return Ok(expression);
    }
    Err(Error::Syntax(format!("{text} is not a condition")))
}

/// Reads the name of a type, as for a column.
pub fn parse_type(text: &str) -> Result<(Type, Size)> {
    let parser = Parser::new(&PostgreSqlDialect {}).with_recursion_limit(MAX_PARSER_DEPTH);
    let mut parser = parser.with_tokens_with_locations(tokenize(text)?);
    let data_type = parser.parse_data_type();
    let data_type = data_type.map_err(syntax_error)?;
    match parser.peek_token().token {
        Token::EOF => column_type(&data_type),
        _ => Err(Error::Syntax(format!("{text} is not a type"))),
    }
}

/// The parser counts more than one level for each expression in parentheses. It gets more
/// stack when it needs it.
const MAX_PARSER_DEPTH: usize = 3 * MAX_DEPTH;

/// Returns whether an argument of `unnest` is a column of the catalog with an array of
/// numbers, such as `conkey`, whose elements are numbers then.
fn is_number_array(argument: &Expr) -> bool {
    const NUMBERS: [&str; 8] = [
        "conkey",
        "confkey",
        "conpfeqop",
        "indkey",
        "indoption",
        "indclass",
        "indcollation",
        "partattrs",
    ];
    let name = match argument {
        Expr::Identifier(name) => name,
        Expr::CompoundIdentifier(names) => match names.last() {
            Some(name) => name,
            None => return false,
        },
        _ => return false,
    };
    NUMBERS.contains(&name.value.to_ascii_lowercase().as_str())
}

fn tokenize(sql: &str) -> Result<Vec<TokenWithSpan>> {
    for_parser(written_tokens(sql)?)
}

/// The tokens of a text, as it was written.
fn written_tokens(sql: &str) -> Result<Vec<TokenWithSpan>> {
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location();
    let tokens = tokens.map_err(syntax_error)?;
    check_length(&tokens)?;
    Ok(tokens)
}

/// Changes tokens into what the parser of the crate reads as we mean it.
fn for_parser(tokens: Vec<TokenWithSpan>) -> Result<Vec<TokenWithSpan>> {
    let tokens = question_parameters(lower_case_names(tokens))?;
    let tokens = postgresql_tokens(auto_increment_as_identity(tokens));
    refuse_forgotten_options(&tokens)?;
    Ok(tokens)
}

/// Turns every word that is not in quotes into lower case, as PostgreSQL does. So a name is
/// stored and sent as `users`, however it was written, and only `"createdAt"` keeps its
/// capitals. Clients find columns by the name that is sent, and they tell capitals apart.
///
/// Finding a name ignores capitals anyway, so this changes what is stored and shown, not what
/// is found. Keywords are words too, and for them it changes nothing.
fn lower_case_names(mut tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    for token in &mut tokens {
        if let Token::Word(word) = &mut token.token
            && word.quote_style.is_none()
        {
            word.value.make_ascii_lowercase();
        }
    }
    tokens
}

/// Reads `?` and `?1` as parameters, as SQLite does. In PostgreSQL, `?` is a part of operators
/// of JSONB and of geometry, which visaldb does not have, so `?||'a'` or `-?` are read as one
/// operator. Those are split, and each `?` in them is a parameter.
fn question_parameters(tokens: Vec<TokenWithSpan>) -> Result<Vec<TokenWithSpan>> {
    let mut rewritten: Vec<TokenWithSpan> = Vec::with_capacity(tokens.len());
    for token in tokens {
        if let Token::Number(digits, false) = &token.token
            && let Some(last) = rewritten.last_mut()
            && last.token == Token::Placeholder("?".into())
            && digits.bytes().all(|byte| byte.is_ascii_digit())
        {
            last.token = Token::Placeholder(format!("?{digits}"));
            continue;
        }
        let is_operator = !matches!(
            token.token,
            Token::Word(_)
                | Token::Number(..)
                | Token::Whitespace(_)
                | Token::Placeholder(_)
                | Token::SingleQuotedString(_)
                | Token::DoubleQuotedString(_)
                | Token::DollarQuotedString(_)
                | Token::EscapedStringLiteral(_)
                | Token::NationalStringLiteral(_)
                | Token::HexStringLiteral(_)
        );
        let text = token.token.to_string();
        if !is_operator || !text.contains('?') {
            rewritten.push(token);
            continue;
        }
        for (position, part) in text.split('?').enumerate() {
            if position > 0 {
                rewritten.push(TokenWithSpan::new(
                    Token::Placeholder("?".into()),
                    token.span,
                ));
            }
            if part.is_empty() {
                continue;
            }
            let parts = Tokenizer::new(&PostgreSqlDialect {}, part).tokenize();
            let parts = parts.map_err(syntax_error)?;
            let parts = parts.into_iter().filter(|each| *each != Token::EOF);
            rewritten.extend(parts.map(|each| TokenWithSpan::new(each, token.span)));
        }
    }
    Ok(rewritten)
}

/// Rewrites what only PostgreSQL has, and tools that read its catalog write:
///
/// - `a OPERATOR(pg_catalog.=) b` is `a = b`.
/// - `COLLATE pg_catalog.default` is what a text has anyway.
/// - `E'a\nb'` is a text with escapes.
fn postgresql_tokens(tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    let mut rewritten: Vec<TokenWithSpan> = Vec::with_capacity(tokens.len());
    let mut position = 0;
    while position < tokens.len() {
        let token = &tokens[position];
        // The positions of the next tokens that are not spaces.
        let next = |count: usize| {
            let rest = (position + 1..tokens.len())
                .filter(|index| !matches!(tokens[*index].token, Token::Whitespace(_)));
            rest.take(count).collect::<Vec<_>>()
        };
        let is_word = |index: usize, word: &str| matches!(&tokens[index].token, Token::Word(found) if found.quote_style.is_none() && found.value.eq_ignore_ascii_case(word));
        if is_keyword(&token.token, Keyword::OPERATOR)
            && let [open, schema, period, operator, close] = next(5)[..]
            && tokens[open].token == Token::LParen
            && is_word(schema, "pg_catalog")
            && tokens[period].token == Token::Period
            && tokens[close].token == Token::RParen
        {
            rewritten.push(tokens[operator].clone());
            position = close + 1;
            continue;
        }
        if is_keyword(&token.token, Keyword::COLLATE)
            && let [schema, period, name] = next(3)[..]
            && is_word(schema, "pg_catalog")
            && tokens[period].token == Token::Period
            && matches!(&tokens[name].token, Token::Word(found) if found.value.eq_ignore_ascii_case("default"))
        {
            position = name + 1;
            continue;
        }
        // The tokenizer has already turned the escapes of `E'a\nb'` into what they mean.
        if let Token::EscapedStringLiteral(text) = &token.token {
            rewritten.push(TokenWithSpan::new(
                Token::SingleQuotedString(text.clone()),
                token.span,
            ));
            position += 1;
            continue;
        }
        rewritten.push(token.clone());
        position += 1;
    }
    rewritten
}

/// Writes AUTOINCREMENT of SQLite and AUTO_INCREMENT of MySQL as `GENERATED BY DEFAULT AS
/// IDENTITY`, which numbers rows the same way. The parser would read them and then forget
/// them in this dialect.
fn auto_increment_as_identity(tokens: Vec<TokenWithSpan>) -> Vec<TokenWithSpan> {
    if !start(&tokens).starts_with("CREATE") && start(&tokens) != "ALTER TABLE" {
        return tokens;
    }
    let mut rewritten = Vec::with_capacity(tokens.len());
    let mut can_be_name = true;
    for token in tokens {
        let is_option = !can_be_name
            && (is_keyword(&token.token, Keyword::AUTO_INCREMENT)
                || is_keyword(&token.token, Keyword::AUTOINCREMENT));
        match &token.token {
            Token::Whitespace(_) => {}
            _ if is_option => {
                for (position, word) in ["GENERATED", "BY", "DEFAULT", "AS", "IDENTITY"]
                    .into_iter()
                    .enumerate()
                {
                    if position > 0 {
                        rewritten.push(TokenWithSpan::new(
                            Token::Whitespace(sqlparser::tokenizer::Whitespace::Space),
                            token.span,
                        ));
                    }
                    rewritten.push(TokenWithSpan::new(Token::make_keyword(word), token.span));
                }
                can_be_name = false;
                continue;
            }
            other => {
                can_be_name = matches!(other, Token::LParen | Token::Comma)
                    || is_keyword(other, Keyword::ADD)
                    || is_keyword(other, Keyword::COLUMN);
            }
        }
        rewritten.push(token);
    }
    rewritten
}

/// Refuses options of a column that the parser reads and then forgets in this dialect:
/// `ASC` and `DESC` of SQLite, `IDENTITY` of SQL Server and `SRID` of MySQL. They are options
/// where they follow something other than the start of a column, and are not in parentheses
/// inside its definition.
fn refuse_forgotten_options(tokens: &[TokenWithSpan]) -> Result<()> {
    let depth_of_columns = match start(tokens).as_str() {
        "CREATE TABLE" => 1,
        "ALTER TABLE" => 0,
        _ => return Ok(()),
    };
    let starts_name = [
        Keyword::ADD,
        Keyword::COLUMN,
        Keyword::TO,
        Keyword::DROP,
        Keyword::RENAME,
        Keyword::EXISTS,
        Keyword::TABLE,
        Keyword::ONLY,
    ];
    let mut depth = 0_usize;
    let mut before: Option<&Token> = None;
    for token in tokens.iter().map(|token| &token.token) {
        match token {
            Token::Whitespace(_) => continue,
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            Token::Word(word) if word.quote_style.is_none() && depth == depth_of_columns => {
                let forgotten = match word.keyword {
                    Keyword::ASC | Keyword::DESC | Keyword::SRID => true,
                    Keyword::IDENTITY => {
                        !before.is_some_and(|before| is_keyword(before, Keyword::AS))
                    }
                    _ => false,
                };
                let is_name = before.is_none_or(|before| {
                    matches!(before, Token::LParen | Token::Comma | Token::Period)
                        || starts_name
                            .iter()
                            .any(|keyword| is_keyword(before, *keyword))
                });
                if forgotten && !is_name {
                    return unsupported(format!("{} in the definition of a column", word.value));
                }
            }
            _ => {}
        }
        before = Some(token);
    }
    Ok(())
}

/// Fails for options of an identity column of CREATE TABLE that it cannot have: only those
/// that PostgreSQL would choose anyway are possible.
fn identity(table: &str, column: &ColumnDefinition, options: &sequence::Options) -> Result<()> {
    let default_name = format!("{table}_{}_seq", column.name);
    if options
        .name
        .as_ref()
        .is_some_and(|name| *name != default_name)
    {
        return unsupported(format!(
            "another name for the sequence than {default_name:?}"
        ));
    }
    if options.start != 1 {
        return unsupported("START WITH in CREATE TABLE");
    }
    options.check_max(column.column_type)
}

/// Removes the parentheses after `AS IDENTITY` in CREATE TABLE, and returns what each says,
/// in the order of the columns. The parser does not know `SEQUENCE NAME`, which tools such as
/// Drizzle write there.
fn take_identity_options(tokens: &mut Vec<TokenWithSpan>) -> Result<Vec<sequence::Options>> {
    if start(tokens) != "CREATE TABLE" {
        return Ok(Vec::new());
    }
    let is_word = |token: &Token, word: &str| matches!(token, Token::Word(found) if found.quote_style.is_none() && found.value.eq_ignore_ascii_case(word));
    let mut found = Vec::new();
    let mut kept: Vec<TokenWithSpan> = Vec::with_capacity(tokens.len());
    let mut rest = std::mem::take(tokens).into_iter().peekable();
    while let Some(token) = rest.next() {
        let mut words = kept.iter().rev().map(|each| &each.token);
        let before = words.find(|each| !matches!(each, Token::Whitespace(_)));
        let follows_as = before.is_some_and(|before| is_word(before, "AS"));
        let is_identity = follows_as && is_word(&token.token, "IDENTITY");
        kept.push(token);
        if !is_identity {
            continue;
        }
        while rest
            .next_if(|next| matches!(next.token, Token::Whitespace(_)))
            .is_some()
        {}
        if rest.next_if(|next| next.token == Token::LParen).is_none() {
            continue;
        }
        let mut inside = Vec::new();
        let mut depth = 1_usize;
        for token in rest.by_ref() {
            match token.token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                break;
            }
            inside.push(token);
        }
        found.push(sequence::identity_options(&inside)?);
    }
    *tokens = kept;
    Ok(found)
}

/// Makes a normal CREATE TABLE of `CREATE TIMESERIES TABLE t (..., SERIES (a, time))`, which
/// the parser does not know, and returns what `SERIES` says. It stands where PRIMARY KEY would:
/// the columns that say what a row belongs to, and then the time.
fn take_series(tokens: &mut Vec<TokenWithSpan>) -> Result<Option<SeriesDefinition>> {
    const EXAMPLE: &str = "a time series needs SERIES with its time column once, after the \
                           columns, such as SERIES (device_id, time)";
    let is_word = |token: &Token, word: &str| matches!(token, Token::Word(found) if found.quote_style.is_none() && found.value.eq_ignore_ascii_case(word));
    let is_space = |token: &TokenWithSpan| matches!(token.token, Token::Whitespace(_));
    let mut words = tokens
        .iter()
        .enumerate()
        .filter(|(_, token)| !is_space(token));
    let (Some((_, create)), Some((at, mark))) = (words.next(), words.next()) else {
        return Ok(None);
    };
    if !is_word(&create.token, "CREATE") || !is_word(&mark.token, "TIMESERIES") {
        return Ok(None);
    }
    if !words
        .next()
        .is_some_and(|(_, next)| is_word(&next.token, "TABLE"))
    {
        return Err(Error::Syntax("after CREATE TIMESERIES comes TABLE".into()));
    }
    tokens.remove(at);
    let invalid = || Err(Error::InvalidTable(EXAMPLE.into()));
    let Some(open) = tokens.iter().position(|token| token.token == Token::LParen) else {
        return invalid();
    };
    let Some(end) = end_of(tokens, open) else {
        return Err(Error::Syntax("the list of columns does not end".into()));
    };
    // KEEP comes after the columns, where the parser expects nothing that it could be.
    let keep = {
        let mut after = Words::new(&tokens[end + 1..]);
        match after.take("KEEP") {
            true => {
                let keep = keep(&mut after)?;
                after.end()?;
                Some(keep)
            }
            false => None,
        }
    };
    if keep.is_some() {
        tokens.truncate(end + 1);
    }
    let keep = keep.flatten();
    let words = |item: &Range<usize>| {
        let words = tokens[item.clone()].iter().filter(|token| !is_space(token));
        words.map(|token| &token.token).collect::<Vec<_>>()
    };
    let is_series = |item: &Range<usize>| matches!(words(item)[..], [word, Token::LParen, ..] if is_word(word, "SERIES"));
    let found: Vec<_> = items(tokens, open).into_iter().filter(is_series).collect();
    let [item] = &found[..] else {
        return invalid();
    };
    let [_, _, names @ .., Token::RParen] = &words(item)[..] else {
        return invalid();
    };
    let mut columns = Vec::new();
    for name in names.split(|token| **token == Token::Comma) {
        match name {
            [Token::Word(name)] => columns.push(name.value.clone()),
            _ => return invalid(),
        }
    }
    let Some(time) = columns.pop() else {
        return invalid();
    };
    // With the comma before it, or the one after it.
    let range = match tokens[item.end].token {
        Token::Comma => item.start..item.end + 1,
        _ if item.start > open + 1 => item.start - 1..item.end,
        _ => item.clone(),
    };
    tokens.drain(range);
    Ok(Some(SeriesDefinition {
        columns,
        time,
        keep,
    }))
}

/// Reads what comes after `KEEP`: a number and a unit, or `FOREVER`, which is nothing.
fn keep(words: &mut Words<'_>) -> Result<Option<Keep>> {
    const EXAMPLE: &str = "KEEP takes a whole number and HOURS, DAYS, WEEKS, MONTHS or YEARS, \
                           such as KEEP 30 DAYS, or FOREVER. It is 1000 years at most";
    if words.take("FOREVER") {
        return Ok(None);
    }
    let invalid = || Error::InvalidTable(EXAMPLE.into());
    let count = words.integer().map_err(|_| invalid())?;
    let Some(Token::Word(unit)) = words.next() else {
        return Err(invalid());
    };
    Keep::new(count, &unit.value).map(Some).ok_or_else(invalid)
}

/// Reads `ALTER TABLE readings KEEP 90 DAYS`, which the parser does not know.
fn keep_statement(tokens: &[TokenWithSpan]) -> Result<Option<Statement>> {
    let Some(mut words) = Words::after(tokens, &["ALTER", "TABLE"]) else {
        return Ok(None);
    };
    let if_exists = words.take_all(&["IF", "EXISTS"]);
    // Any other ALTER TABLE is for the parser, also one with a mistake in it.
    let Ok(name) = words.table_name("a table") else {
        return Ok(None);
    };
    if !words.take("KEEP") {
        return Ok(None);
    }
    let keep = keep(&mut words)?;
    words.end()?;
    Ok(Some(Statement::AlterTable(AlterTable {
        name,
        if_exists,
        changes: vec![TableChange::Keep(keep)],
    })))
}

/// Reads the statements that the parser does not know.
fn other_statement(sql: &str, tokens: &[TokenWithSpan]) -> Result<Option<Statement>> {
    if let Some(statement) = branch::parse(tokens)? {
        return Ok(Some(Statement::Branch(statement)));
    }
    if let Some(statement) = sequence::parse(tokens)? {
        return Ok(Some(Statement::Sequence(statement)));
    }
    if let Some(statement) = keep_statement(tokens)? {
        return Ok(Some(statement));
    }
    let condition = || conditions(sql, tokens).into_iter().next();
    if let Some(statement) = trigger::parse(tokens, condition)? {
        return Ok(Some(Statement::Trigger(statement)));
    }
    if sequence::is_comment(tokens)? || sequence::is_public_schema(tokens)? {
        return Ok(Some(Statement::Comment));
    }
    Ok(new_owner(tokens))
}

/// Reads ALTER TABLE or VIEW ... OWNER TO, which the parser does not know. It changes nothing,
/// as tables have no owner here.
fn new_owner(tokens: &[TokenWithSpan]) -> Option<Statement> {
    if !["ALTER TABLE", "ALTER VIEW"].contains(&start(tokens).as_str()) {
        return None;
    }
    let tokens = tokens.iter().map(|token| &token.token);
    let is_empty = |token: &&Token| matches!(token, Token::Whitespace(_) | Token::EOF);
    let mut tokens: Vec<_> = tokens.filter(|token| !is_empty(token)).collect();
    tokens.pop_if(|last| **last == Token::SemiColon);
    let mut rest = &tokens[..];
    let end = [Keyword::OWNER, Keyword::TO];
    let (Token::Word(_), others) = rest.split_last()? else {
        return None;
    };
    rest = others;
    for keyword in end.iter().rev() {
        let (last, others) = rest.split_last()?;
        rest = others;
        is_keyword(last, *keyword).then_some(())?;
    }
    rest = rest.get(2..)?;
    let if_exists = matches!(rest, [a, b, _, ..] if is_keyword(a, Keyword::IF) && is_keyword(b, Keyword::EXISTS));
    if if_exists {
        rest = &rest[2..];
    }
    if let [only, name @ ..] = rest
        && is_keyword(only, Keyword::ONLY)
        && !name.is_empty()
    {
        rest = name;
    }
    let name = match rest {
        [Token::Word(name)] => name,
        [Token::Word(schema), Token::Period, Token::Word(name)]
            if schema.value.eq_ignore_ascii_case("public") =>
        {
            name
        }
        _ => return None,
    };
    Some(Statement::AlterTable(AlterTable {
        name: name.value.clone(),
        if_exists,
        changes: Vec::new(),
    }))
}

fn parse_tokens(tokens: Vec<TokenWithSpan>) -> Result<Vec<ast::Statement>> {
    if tokens.iter().any(|token| token.token == Token::Spaceship) {
        return unsupported("operator <=>");
    }
    let parser = Parser::new(&PostgreSqlDialect {}).with_recursion_limit(MAX_PARSER_DEPTH);
    let mut parser = parser.with_tokens_with_locations(tokens);
    let statements = parser.parse_statements();
    let mut statements = statements.map_err(syntax_error)?;
    for statement in &mut statements {
        unnest_as_function(statement);
    }
    Ok(statements)
}

/// Writes `unnest(...)` in FROM, which the parser reads as a kind of its own, as the function
/// in FROM that it is, like `generate_series(...)`.
fn unnest_as_function(statement: &mut ast::Statement) {
    use ast::{FunctionArg, FunctionArgExpr, TableFunctionArgs, VisitMut, VisitorMut};
    use std::ops::ControlFlow;

    struct Unnest;

    impl VisitorMut for Unnest {
        type Break = ();

        fn post_visit_table_factor(
            &mut self,
            factor: &mut ast::TableFactor,
        ) -> ControlFlow<Self::Break> {
            let ast::TableFactor::UNNEST {
                alias,
                array_exprs,
                with_offset: false,
                with_offset_alias: None,
                with_ordinality,
            } = factor
            else {
                return ControlFlow::Continue(());
            };
            let args = std::mem::take(array_exprs).into_iter();
            let args = args.map(|each| FunctionArg::Unnamed(FunctionArgExpr::Expr(each)));
            *factor = ast::TableFactor::Table {
                name: ObjectName::from(vec![Ident::new("unnest")]),
                alias: alias.take(),
                args: Some(TableFunctionArgs {
                    args: args.collect(),
                    settings: None,
                }),
                with_hints: Vec::new(),
                version: None,
                with_ordinality: *with_ordinality,
                partitions: Vec::new(),
                json_path: None,
                sample: None,
                index_directives: Vec::new(),
                inheritance: None,
            };
            ControlFlow::Continue(())
        }
    }

    let _ = statement.visit(&mut Unnest);
}

/// Returns the position of the parenthesis that belongs to the one at `open`.
fn end_of(tokens: &[TokenWithSpan], open: usize) -> Option<usize> {
    let mut depth = 0;
    let end = tokens[open..].iter().position(|token| {
        match token.token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ => {}
        }
        depth == 0
    });
    end.map(|length| open + length)
}

/// Returns where the parts of a list are, of which the parenthesis at `open` is the start.
fn items(tokens: &[TokenWithSpan], open: usize) -> Vec<Range<usize>> {
    let mut items = Vec::new();
    let Some(end) = end_of(tokens, open) else {
        return items;
    };
    let (mut start, mut depth) = (open + 1, 0);
    for (position, token) in tokens.iter().enumerate().take(end).skip(open + 1) {
        match token.token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            Token::Comma if depth == 0 => {
                items.push(start..position);
                start = position + 1;
            }
            _ => {}
        }
    }
    items.push(start..end);
    items
}

/// Starts names that stand for an expression, see `name_conflict_expressions`.
const EXPRESSION_MARK: char = '\0';

/// The parser only knows names in `ON CONFLICT (a, lower(b))`, so this puts the text of each
/// expression into one.
fn name_conflict_expressions(sql: &str, tokens: &mut Vec<TokenWithSpan>) {
    let words = tokens.iter().enumerate();
    let mut words = words.filter(|(_, token)| !matches!(token.token, Token::Whitespace(_)));
    let mut before = None;
    let open = words.find_map(|(position, token)| {
        let is_open = before == Some(Keyword::CONFLICT) && token.token == Token::LParen;
        before = match (&token.token, before) {
            (Token::Word(word), Some(Keyword::ON)) if word.keyword == Keyword::CONFLICT => {
                Some(Keyword::CONFLICT)
            }
            (Token::Word(word), _) if word.keyword == Keyword::ON => Some(Keyword::ON),
            _ => None,
        };
        is_open.then_some(position)
    });
    let Some(open) = open else { return };
    for item in items(tokens, open).into_iter().rev() {
        let inner = trim(tokens, item.clone());
        if inner.len() < 2 {
            continue; // A name, or nothing.
        }
        let end = offset(sql, &tokens[inner.end]);
        let text = sql[offset(sql, &tokens[inner.start])..end].trim();
        let word = Token::Word(sqlparser::tokenizer::Word {
            value: format!("{EXPRESSION_MARK}{text}"),
            quote_style: Some('"'),
            keyword: Keyword::NoKeyword,
        });
        let word = TokenWithSpan::new(word, tokens[item.start].span);
        tokens.splice(item, [word]);
    }
}

/// Returns the first two words, such as `DROP TABLE`.
fn start(tokens: &[TokenWithSpan]) -> String {
    let words = tokens.iter().filter_map(|token| match &token.token {
        Token::Word(word) => Some(word.value.to_uppercase()),
        _ => None,
    });
    words.take(2).collect::<Vec<_>>().join(" ")
}

/// Returns the text of the query in CREATE VIEW, or nothing for other statements.
fn view_query(sql: &str, tokens: &[TokenWithSpan]) -> String {
    let words = tokens.iter().filter_map(|token| match &token.token {
        Token::Word(word) => Some(word.keyword),
        _ => None,
    });
    let mut words = words.take(5);
    if words.next() != Some(Keyword::CREATE) || !words.any(|word| word == Keyword::VIEW) {
        return String::new();
    }
    let is_query = |token: &TokenWithSpan| is_keyword(&token.token, Keyword::SELECT);
    let is_end = |token: &&TokenWithSpan| matches!(token.token, Token::SemiColon);
    let Some(select) = tokens.iter().position(is_query) else {
        return String::new();
    };
    // It can be in parentheses.
    let is_before =
        |token: &&TokenWithSpan| matches!(token.token, Token::Whitespace(_) | Token::LParen);
    let before = tokens[..select].iter().rev().take_while(is_before).count();
    let start = &tokens[select - before];
    let end = tokens.iter().find(is_end);
    let offset = |token| offset(sql, token);
    sql[offset(start)..end.map_or(sql.len(), offset)]
        .trim()
        .to_owned()
}

/// Returns where a token starts. It only knows its line and its position in that, both counted
/// from 1.
fn offset(sql: &str, token: &TokenWithSpan) -> usize {
    let (mut line, mut column) = (1, 1);
    let wanted = (token.span.start.line, token.span.start.column);
    let found = sql.char_indices().find(|(_, character)| {
        let is_found = (line, column) == wanted;
        match character {
            '\n' => (line, column) = (line + 1, 1),
            _ => column += 1,
        }
        is_found
    });
    found.map_or(sql.len(), |(offset, _)| offset)
}

/// Returns the text of each CHECK, or of what comes after WHERE in CREATE INDEX or WHEN in
/// CREATE TRIGGER. There can be others too, as in `check (a)`, where `check` is a name.
fn conditions(sql: &str, tokens: &[TokenWithSpan]) -> Vec<String> {
    let is_comment = |token: &Token| {
        use sqlparser::tokenizer::Whitespace::{MultiLineComment, SingleLineComment};
        let comment = matches!(
            token,
            Token::Whitespace(SingleLineComment { .. } | MultiLineComment(_))
        );
        comment
    };
    let text_of = |range: Range<usize>| {
        let range = trim(tokens, range);
        let mut text = String::new();
        let mut from = range.start;
        // Without comments, as one could go on to the end of a line.
        let comments = range
            .clone()
            .filter(|each| is_comment(&tokens[*each].token));
        for to in comments.chain([range.end]) {
            let until = tokens.get(to).map_or(sql.len(), |token| offset(sql, token));
            if from < to {
                text += &sql[offset(sql, &tokens[from])..until];
            }
            text.push(' ');
            from = to + 1;
        }
        text.trim().to_owned()
    };
    // The text from a token up to the next one that ends the parentheses around it.
    let text_from = |start: usize| {
        let mut depth = 0_usize;
        let end = tokens[start..].iter().position(|token| {
            match token.token {
                Token::LParen => depth += 1,
                Token::RParen if depth == 0 => return true,
                Token::RParen => depth -= 1,
                Token::SemiColon => return true,
                _ => {}
            }
            false
        });
        let end = end.map_or(tokens.len(), |length| start + length);
        text_of(start..end)
    };
    let is_index = {
        let start = start(tokens);
        start.starts_with("CREATE") && start.ends_with(" INDEX") || start == "CREATE UNIQUE"
    };
    let is_trigger = Words::after(tokens, &["CREATE", "TRIGGER"]).is_some()
        || Words::after(tokens, &["CREATE", "OR", "REPLACE", "TRIGGER"]).is_some();
    let has_checks = ["CREATE TABLE", "ALTER TABLE"].contains(&&*start(tokens));
    let mut texts = Vec::new();
    let is_open = |token: &TokenWithSpan| token.token == Token::LParen;
    if is_index && let Some(open) = tokens.iter().position(is_open) {
        for item in items(tokens, open) {
            // Without what comes after it, such as DESC.
            let end = tokens[item.clone()].iter().position(is_open);
            let end = end.and_then(|open| end_of(tokens, item.start + open));
            texts.extend(end.map(|end| text_of(item.start..end + 1)));
        }
    }
    for (position, token) in tokens.iter().enumerate() {
        if has_checks && is_keyword(&token.token, Keyword::CHECK)
            || is_trigger && is_keyword(&token.token, Keyword::WHEN)
        {
            let mut next = tokens[position + 1..].iter();
            let next = next.position(|token| !matches!(token.token, Token::Whitespace(_)));
            if let Some(next) = next.map(|next| position + 1 + next)
                && tokens[next].token == Token::LParen
            {
                texts.push(text_from(next + 1));
            }
        } else if is_index && is_keyword(&token.token, Keyword::WHERE) {
            texts.push(text_from(position + 1));
        }
    }
    texts
}

/// Leaves out space and parentheses that are around all of these tokens.
fn trim(tokens: &[TokenWithSpan], mut range: Range<usize>) -> Range<usize> {
    // Where the parenthesis at each position ends.
    let (mut open, mut ends) = (Vec::new(), HashMap::new());
    for position in range.clone() {
        match tokens[position].token {
            Token::LParen => open.push(position),
            Token::RParen => {
                open.pop().map(|start| ends.insert(start, position));
            }
            _ => {}
        }
    }
    let is_space = |position: usize| matches!(tokens[position].token, Token::Whitespace(_));
    loop {
        while !range.is_empty() && is_space(range.start) {
            range.start += 1;
        }
        while !range.is_empty() && is_space(range.end - 1) {
            range.end -= 1;
        }
        if range.is_empty() || ends.get(&range.start) != Some(&(range.end - 1)) {
            return range;
        }
        range = range.start + 1..range.end - 1;
    }
}

/// Returns the text of everything that is selected, to name the result columns. There is a
/// list for each SELECT, in the order of the text.
fn all_item_names(tokens: &[TokenWithSpan]) -> HashMap<(u64, u64), Vec<String>> {
    let is_select = |token: &TokenWithSpan| is_keyword(&token.token, Keyword::SELECT);
    let positions = (0..tokens.len()).filter(|position| is_select(&tokens[*position]));
    positions
        .map(|position| {
            let start = tokens[position].span.start;
            (
                (start.line, start.column),
                item_names_after(tokens, position),
            )
        })
        .collect()
}

/// Returns the text of everything that an INSERT returns.
fn returned_names(tokens: &[TokenWithSpan]) -> Vec<String> {
    let is_returning = |token: &TokenWithSpan| is_keyword(&token.token, Keyword::RETURNING);
    match tokens.iter().rposition(is_returning) {
        Some(returning)
            if ["INSERT", "UPDATE", "DELETE"]
                .iter()
                .any(|each| start(tokens).starts_with(each)) =>
        {
            item_names_after(tokens, returning)
        }
        _ => Vec::new(),
    }
}

/// Returns the names of the items that follow the word at `start`.
fn item_names_after(tokens: &[TokenWithSpan], start: usize) -> Vec<String> {
    /// What can come after the items.
    const END: [Keyword; 10] = [
        Keyword::FROM,
        Keyword::WHERE,
        Keyword::GROUP,
        Keyword::HAVING,
        Keyword::ORDER,
        Keyword::LIMIT,
        Keyword::RETURNING,
        Keyword::UNION,
        Keyword::EXCEPT,
        Keyword::INTERSECT,
    ];

    let mut names = vec![String::new()];
    let mut depth = 0;
    for token in &tokens[start + 1..] {
        let token = &token.token;
        match token {
            Token::LParen => depth += 1,
            Token::RParen if depth == 0 => break, // The end of a subquery.
            Token::RParen => depth -= 1,
            Token::Comma if depth == 0 => {
                names.push(String::new());
                continue;
            }
            Token::SemiColon | Token::EOF => break,
            Token::Word(word) if depth == 0 && END.contains(&word.keyword) => break,
            // This belongs to SELECT, and not to the first item.
            Token::Word(word)
                if matches!(word.keyword, Keyword::DISTINCT | Keyword::ALL) && names == [""] =>
            {
                continue;
            }
            _ => {}
        }
        if let Some(name) = names.last_mut() {
            match token {
                Token::Whitespace(_) if name.is_empty() || name.ends_with(' ') => {}
                Token::Whitespace(_) => name.push(' '),
                token => name.push_str(&token.to_string()),
            }
        }
    }
    for name in &mut names {
        name.truncate(name.trim_end().len());
    }
    names
}

fn is_keyword(token: &Token, keyword: Keyword) -> bool {
    matches!(token, Token::Word(word) if word.keyword == keyword)
}

fn check_length(tokens: &[TokenWithSpan]) -> Result<()> {
    // The number of tokens since the last comma, for each open parenthesis.
    let mut counts = vec![0];
    let mut total = 0;
    for token in tokens {
        match token.token {
            Token::Whitespace(_) => continue,
            Token::LParen => counts.push(0),
            Token::RParen if counts.len() > 1 => total -= counts.pop().unwrap_or(0),
            Token::Comma => total -= counts.last_mut().map_or(0, std::mem::take),
            _ => {}
        }
        if let Some(count) = counts.last_mut() {
            *count += 1;
            total += 1;
        }
        if total > MAX_TOKENS {
            return Err(Error::Syntax("expression is too long".into()));
        }
    }
    Ok(())
}

/// There is no type for it, so it cannot be a value.
const INTERVAL_ALONE: &str =
    "an interval that is not added to a time, taken from one, or the width of time_bucket";

fn unsupported<T>(what: impl ToString) -> Result<T> {
    Err(Error::Unsupported(what.to_string()))
}

/// Returns an error if `rest`, from which all known parts were removed, still has
/// something that `empty` does not have.
fn check_rest<T: PartialEq>(rest: &T, empty: &T, statement: &str) -> Result<()> {
    if rest == empty {
        return Ok(());
    }
    unsupported(format!("a part of this {statement}"))
}

/// What the definition of a column says about its table.
#[derive(Debug, Default, PartialEq)]
struct ColumnConstraints {
    is_primary_key: bool,
    /// What `AS IDENTITY (...)` says, which is checked once the name of the table is known.
    identity: Option<sequence::Options>,
    unique: Vec<Unique>,
    foreign_keys: Vec<ForeignKeyDefinition>,
    checks: Vec<CheckDefinition>,
}

/// The syntax trees of statements in which everything optional is missing, and from
/// which the known parts were removed.
struct Empty {
    create_table: ast::CreateTable,
    create_index: ast::CreateIndex,
    insert: ast::Insert,
    update: ast::Update,
    delete: ast::Delete,
    query: ast::Query,
    select: ast::Select,
    from: ast::TableFactor,
}

static EMPTY: LazyLock<Empty> = LazyLock::new(|| {
    let parse = |sql| {
        let statements = tokenize(sql).and_then(parse_tokens);
        let mut statements = statements.expect("template is valid");
        statements.pop().expect("template has a statement")
    };
    let (
        ast::Statement::CreateTable(mut create_table),
        ast::Statement::CreateIndex(mut create_index),
        ast::Statement::Insert(mut insert),
        ast::Statement::Update(mut update),
        ast::Statement::Delete(mut delete),
        ast::Statement::Query(mut query),
    ) = (
        parse("CREATE TABLE t (a INT)"),
        parse("CREATE INDEX t ON t (a)"),
        parse("INSERT INTO t VALUES (1)"),
        parse("UPDATE t SET a = 1"),
        parse("DELETE FROM t"),
        parse("SELECT 1 FROM t"),
    )
    else {
        unreachable!("templates are these statements");
    };
    create_table.columns.clear();
    create_index.name = None;
    create_index.columns.clear();
    insert.source = None;
    update.assignments.clear();
    delete.from = ast::FromTable::WithFromKeyword(Vec::new());
    let body = std::mem::replace(&mut *query.body, no_body());
    let ast::SetExpr::Select(mut select) = body else {
        unreachable!("template is a SELECT");
    };
    select.projection.clear();
    let from = select.from.remove(0).relation;
    Empty {
        create_table,
        create_index,
        insert,
        update,
        delete,
        query: *query,
        select: *select,
        from,
    }
});

/// The name of the table in all templates.
fn no_name() -> ObjectName {
    ObjectName::from(vec![Ident::new("t")])
}

fn no_body() -> ast::SetExpr {
    ast::SetExpr::Values(ast::Values {
        explicit_row: false,
        value_keyword: false,
        rows: Vec::new(),
    })
}

#[derive(Default)]
struct Converter {
    /// The text of each selected item.
    item_names: std::vec::IntoIter<String>,
    /// The first words of the statement.
    start: String,
    /// The texts of the items of each SELECT, by where it is in the statement. A query of
    /// WITH can be used more than once, or nowhere.
    all_item_names: HashMap<(u64, u64), Vec<String>>,
    subqueries: Vec<Subquery>,
    /// For CREATE VIEW, the text of the query.
    view_query: String,
    /// For CREATE TIMESERIES TABLE, what `take_series` found.
    series: Option<SeriesDefinition>,
    /// The text of each condition that a table keeps.
    conditions: Vec<String>,
    /// Number of parameters found so far.
    parameters: usize,
    /// How often the current time was used so far.
    times: usize,
    /// How often there was a random value so far.
    randoms: usize,
    /// Whether there was a function for sizes.
    uses_sizes: bool,
    /// Whether the statement reads the catalog.
    uses_catalog: bool,
    /// The parameters that are arrays, with the type of their elements if it is known.
    arrays: Vec<(usize, Option<Type>)>,
    /// For each column of CREATE TABLE with `AS IDENTITY (...)`, what is in the parentheses.
    identities: std::vec::IntoIter<sequence::Options>,
    /// Set by the first parameter: whether they have numbers.
    numbered: Option<bool>,
    /// Number of expressions around the current one.
    depth: usize,
}

impl Converter {
    fn statement(&mut self, statement: ast::Statement) -> Result<Statement> {
        Ok(match statement {
            ast::Statement::CreateTable(create) => {
                Statement::CreateTable(self.create_table(create)?)
            }
            ast::Statement::CreateIndex(create) => {
                Statement::CreateIndex(self.create_index(create)?)
            }
            ast::Statement::AlterTable(alter) => Statement::AlterTable(self.alter_table(alter)?),
            ast::Statement::CreateView(create) => Statement::CreateView(self.create_view(create)?),
            ast::Statement::Drop {
                object_type,
                if_exists,
                names,
                cascade,
                restrict: _, // The same as without it.
                purge: false,
                temporary: false,
                table: None,
            } => {
                let names = names.into_iter().map(table_name);
                let drop = Drop {
                    names: names.collect::<Result<_>>()?,
                    if_exists,
                    cascade,
                };
                match object_type {
                    ast::ObjectType::Table => Statement::DropTable(drop),
                    ast::ObjectType::Index if !cascade => Statement::DropIndex(drop),
                    ast::ObjectType::View if !cascade => Statement::DropView(drop),
                    _ => return unsupported(&self.start),
                }
            }
            ast::Statement::Insert(insert) => Statement::Insert(self.insert(insert)?),
            ast::Statement::Copy {
                source:
                    ast::CopySource::Table {
                        table_name: name,
                        columns,
                    },
                to: false,
                target: ast::CopyTarget::Stdin,
                options,
                legacy_options,
                payload: None,
            } => Statement::Copy(Copy {
                table: table_name(name)?,
                columns: columns.into_iter().map(|column| column.value).collect(),
                format: copy_format(options, legacy_options)?,
            }),
            ast::Statement::Copy { .. } => {
                return unsupported("COPY with anything else than FROM STDIN");
            }
            ast::Statement::Update(update) => Statement::Update(self.update(update)?),
            ast::Statement::Delete(delete) => Statement::Delete(self.delete(delete)?),
            ast::Statement::Query(query) => Statement::Select(self.query(*query)?),
            ast::Statement::Explain {
                describe_alias: ast::DescribeAlias::Explain,
                analyze: false,
                verbose: false,
                query_plan: _, // SQLite has these words, and they mean the same here.
                estimate: false,
                statement,
                format: None,
                options: None,
            } => match self.statement(*statement)? {
                statement
                @ (Statement::Select(_) | Statement::Update(_) | Statement::Delete(_)) => {
                    Statement::Explain(Box::new(statement))
                }
                _ => return unsupported("EXPLAIN for this statement"),
            },
            ast::Statement::StartTransaction {
                modes,
                begin: _,
                transaction: _,
                modifier: None | Some(ast::TransactionModifier::Deferred),
                statements,
                exception: None,
                has_end_keyword: false,
            } if modes.iter().all(is_default_mode) && statements.is_empty() => Statement::Begin,
            ast::Statement::Commit {
                chain: false,
                end: _,
                modifier: None,
            } => Statement::Commit,
            ast::Statement::Rollback {
                chain: false,
                savepoint: None,
            } => Statement::Rollback,
            ast::Statement::Rollback {
                chain: false,
                savepoint: Some(name),
            } => Statement::RollbackTo(name.value),
            ast::Statement::Savepoint { name } => Statement::Savepoint(name.value),
            ast::Statement::ReleaseSavepoint { name } => Statement::Release(name.value),
            _ => return unsupported(&self.start),
        })
    }

    fn create_view(&mut self, create: ast::CreateView) -> Result<CreateView> {
        let is_plain = !create.or_alter
            && !create.materialized
            && !create.secure
            && !create.with_no_schema_binding
            && !create.temporary
            && !create.copy_grants
            && create.options == ast::CreateTableOptions::None
            && create.cluster_by.is_empty()
            && create.comment.is_none()
            && create.to.is_none()
            && create.params.is_none()
            && (create.columns.iter())
                .all(|column| column.data_type.is_none() && column.options.is_none());
        if !is_plain {
            return unsupported("a part of this CREATE VIEW");
        }
        let query = std::mem::take(&mut self.view_query);
        let parsed = parse(&query)?;
        if !matches!(parsed.statement, Statement::Select(_)) {
            return unsupported("a view without SELECT");
        }
        if parsed.parameters > 0 {
            return unsupported("a parameter in a view");
        }
        let columns = create.columns.into_iter();
        Ok(CreateView {
            name: table_name(create.name)?,
            columns: columns.map(|column| column.name.value).collect(),
            query,
            if_not_exists: create.if_not_exists,
            or_replace: create.or_replace,
        })
    }

    fn create_table(&mut self, mut create: ast::CreateTable) -> Result<CreateTable> {
        let name = std::mem::replace(&mut create.name, no_name());
        let columns = std::mem::take(&mut create.columns);
        let constraints = std::mem::take(&mut create.constraints);
        let if_not_exists = std::mem::take(&mut create.if_not_exists);
        check_rest(&create, &EMPTY.create_table, "CREATE TABLE")?;

        let mut table = CreateTable {
            name: table_name(name)?,
            if_not_exists,
            columns: Vec::new(),
            primary_key: Vec::new(),
            unique: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            series: self.series.take(),
        };
        let mut has_primary_key = false;
        let mut set_primary_key = |table: &mut CreateTable, columns| {
            if std::mem::replace(&mut has_primary_key, true) {
                let reason = "there is more than one primary key";
                return Err(Error::InvalidTable(reason.into()));
            }
            table.primary_key = columns;
            Ok(())
        };
        for column in columns {
            let (definition, constraints) = self.column(column)?;
            if let Some(options) = &constraints.identity {
                identity(&table.name, &definition, options)?;
            }
            if constraints.is_primary_key {
                set_primary_key(&mut table, vec![definition.name.clone()])?;
            }
            table.unique.extend(constraints.unique);
            table.foreign_keys.extend(constraints.foreign_keys);
            table.checks.extend(constraints.checks);
            table.columns.push(definition);
        }
        for each in constraints {
            match self.constraint(each)? {
                Constraint::PrimaryKey(columns) => set_primary_key(&mut table, columns)?,
                Constraint::Unique(unique) => table.unique.push(unique),
                Constraint::ForeignKey(key) => table.foreign_keys.push(key),
                Constraint::Check(check) => table.checks.push(check),
            }
        }
        if table.series.is_some() {
            if has_primary_key || !table.unique.is_empty() {
                return Err(Error::InvalidTable(series::NO_DUPLICATES.into()));
            }
            if !table.foreign_keys.is_empty() {
                let reason = "a time series cannot have a foreign key. A JOIN works without one";
                return Err(Error::InvalidTable(reason.into()));
            }
        }
        Ok(table)
    }

    /// Returns a column, and what it says about the table.
    fn column(&mut self, column: ast::ColumnDef) -> Result<(ColumnDefinition, ColumnConstraints)> {
        let mut constraints = ColumnConstraints::default();
        let name = column.name.value;
        let serial = serial_type(&column.data_type);
        let is_serial = serial.is_some();
        let (column_type, size) = match serial {
            Some(serial) => (serial, Size::Any),
            None => column_type(&column.data_type)?,
        };
        let mut definition = ColumnDefinition {
            name: name.clone(),
            column_type,
            size,
            not_null: is_serial,
            default: None,
            numbering: match is_serial {
                true => Numbering::Serial,
                false => Numbering::None,
            },
        };
        for option in column.options {
            match option.option {
                ast::ColumnOption::Null => definition.not_null = false,
                ast::ColumnOption::NotNull => definition.not_null = true,
                ast::ColumnOption::Default(value) => {
                    let times = self.times;
                    let default = self.expression(value)?;
                    // A column with dates only takes the day of the time.
                    let default = match column_type {
                        Type::Date if default == today() => Expression::Now,
                        _ if default == local_now() => Expression::Now,
                        _ => default,
                    };
                    if self.times > times && default != Expression::Now {
                        return unsupported("a calculation with the time in DEFAULT");
                    }
                    definition.default = Some(default);
                }
                ast::ColumnOption::Generated {
                    generated_as,
                    sequence_options,
                    generation_expr: None,
                    generation_expr_mode: None,
                    generated_keyword: true,
                } if sequence_options.as_ref().is_none_or(Vec::is_empty) => {
                    definition.numbering = match generated_as {
                        ast::GeneratedAs::Always => Numbering::Always,
                        ast::GeneratedAs::ByDefault => Numbering::IfMissing,
                        ast::GeneratedAs::ExpStored => {
                            return unsupported("this generated column");
                        }
                    };
                    constraints.identity = self.identities.next();
                }
                // Anything more than this would be in the text.
                ref key @ ast::ColumnOption::PrimaryKey(_) if key.to_string() == "PRIMARY KEY" => {
                    if std::mem::replace(&mut constraints.is_primary_key, true) {
                        let reason = "there is more than one primary key";
                        return Err(Error::InvalidTable(reason.into()));
                    }
                }
                ref key @ ast::ColumnOption::Unique(_) if key.to_string() == "UNIQUE" => {
                    constraints.unique.push(Unique {
                        name: option.name.map(|name| name.value),
                        columns: vec![name.clone()],
                    });
                }
                ast::ColumnOption::ForeignKey(mut key) if key.columns.is_empty() => {
                    key.name = key.name.or(option.name);
                    let mut key = foreign_key(key)?;
                    key.columns = vec![name.clone()];
                    constraints.foreign_keys.push(key);
                }
                ast::ColumnOption::Check(mut check) => {
                    check.name = check.name.or(option.name);
                    constraints.checks.push(self.check(check)?);
                }
                _ => return unsupported(format!("an option of column {name:?}")),
            }
        }
        Ok((definition, constraints))
    }

    fn constraint(&mut self, added: ast::TableConstraint) -> Result<Constraint> {
        match added {
            ast::TableConstraint::Check(check) => self.check(check).map(Constraint::Check),
            other => constraint(other),
        }
    }

    fn check(&mut self, check: ast::CheckConstraint) -> Result<CheckDefinition> {
        let ast::CheckConstraint {
            name,
            expr: condition,
            no_inherit: _, // No table inherits from another one.
            enforced: None | Some(true),
        } = check
        else {
            return unsupported("a CHECK that is not enforced");
        };
        let (condition, text) = self.condition(*condition)?;
        Ok(CheckDefinition {
            name: name.map(|name| name.value),
            condition,
            text,
        })
    }

    /// Returns a condition that a table keeps, and its text.
    fn condition(&mut self, condition: Expr) -> Result<(Expression, String)> {
        let before = (self.subqueries.len(), self.parameters);
        let condition = self.expression(condition)?;
        if before != (self.subqueries.len(), self.parameters) {
            return unsupported("a query or a parameter in a condition of a table");
        }
        // The text is what the table keeps, so it must mean the same. The order can be another
        // one, as the parser puts the constraints of columns first.
        let mut texts = self.conditions.iter();
        let text = texts.find(|text| parse_condition(text).ok().as_ref() == Some(&condition));
        let text = text.ok_or_else(|| Error::Unsupported("this condition of a table".into()))?;
        Ok((condition, text.clone()))
    }

    fn create_index(&mut self, mut create: ast::CreateIndex) -> Result<CreateIndex> {
        let condition = create.predicate.take();
        let columns = std::mem::take(&mut create.columns);
        let mut index = create_index(create)?;
        let before = (self.times, self.randoms);
        for column in columns {
            let (mut value, order) = ordered_column(column)?;
            while let Expr::Nested(inner) = value {
                value = *inner;
            }
            let part = match value {
                Expr::Identifier(name) => KeyPart::Column(name.value),
                value => KeyPart::Expression(self.condition(value)?.1),
            };
            index.columns.push((part, order));
        }
        if let Some(condition) = condition {
            index.condition = Some(self.condition(condition)?.1);
        }
        if before != (self.times, self.randoms) {
            let reason = "an index cannot depend on the time or a random value";
            return Err(Error::InvalidTable(reason.into()));
        }
        let is_plain = index.columns.len() == 1 && !index.unique && index.condition.is_none();
        if index.is_full_text && !is_plain {
            return unsupported(
                "a full-text index that is unique, has a condition or has several columns",
            );
        }
        Ok(index)
    }

    fn alter_table(&mut self, alter: ast::AlterTable) -> Result<AlterTable> {
        let ast::AlterTable {
            name,
            if_exists,
            only: _, // No table inherits from another one.
            operations,
            location: None,
            on_cluster: None,
            table_type: None,
            end_token: _,
        } = alter
        else {
            return unsupported("this ALTER TABLE");
        };
        let mut changes = Vec::new();
        for operation in operations {
            if let ast::AlterTableOperation::AddConstraint {
                constraint: added,
                not_valid: false,
            } = operation
            {
                changes.push(TableChange::AddConstraint(self.constraint(added)?));
                continue;
            }
            let (column_def, column_position, if_not_exists) = match operation {
                ast::AlterTableOperation::AddColumn {
                    column_keyword: _,
                    if_not_exists,
                    column_def,
                    column_position,
                } => (column_def, column_position, if_not_exists),
                operation => {
                    changes.extend(self.table_change(operation)?);
                    continue;
                }
            };
            if let Some(position) = column_position {
                return unsupported(format!("{position} for a new column"));
            }
            let (column, mut constraints) = self.column(column_def)?;
            let checks = std::mem::take(&mut constraints.checks);
            if constraints != ColumnConstraints::default() {
                return unsupported("PRIMARY KEY, UNIQUE or REFERENCES in ADD COLUMN");
            }
            if column.numbering != Numbering::None {
                return unsupported("numbers in ADD COLUMN");
            }
            changes.push(TableChange::AddColumn {
                column,
                if_not_exists,
                checks,
            });
        }
        Ok(AlterTable {
            name: table_name(name)?,
            if_exists,
            changes,
        })
    }

    /// The changes of ALTER TABLE besides ADD.
    fn table_change(&mut self, operation: ast::AlterTableOperation) -> Result<Vec<TableChange>> {
        use ast::{AlterColumnOperation, AlterTableOperation};
        let is_cascade = |behavior| matches!(behavior, Some(ast::DropBehavior::Cascade));
        let changes = match operation {
            AlterTableOperation::DropColumn {
                has_column_keyword: _,
                column_names,
                if_exists,
                drop_behavior,
            } => (column_names.into_iter())
                .map(|name| TableChange::DropColumn {
                    name: name.value,
                    if_exists,
                    cascade: is_cascade(drop_behavior),
                })
                .collect(),
            AlterTableOperation::RenameColumn {
                old_column_name,
                new_column_name,
            } => vec![TableChange::RenameColumn {
                old: old_column_name.value,
                new: new_column_name.value,
            }],
            AlterTableOperation::RenameTable {
                table_name: ast::RenameTableNameKind::To(name),
            } => vec![TableChange::RenameTable(table_name(name)?)],
            AlterTableOperation::DropConstraint {
                if_exists,
                name,
                drop_behavior: _, // A foreign key that needs it is an error either way.
            } => vec![TableChange::DropConstraint {
                name: name.value,
                if_exists,
            }],
            AlterTableOperation::RenameConstraint { old_name, new_name } => {
                vec![TableChange::RenameConstraint {
                    old: old_name.value,
                    new: new_name.value,
                }]
            }
            AlterTableOperation::AlterColumn { column_name, op } => {
                let column = column_name.value;
                vec![match op {
                    AlterColumnOperation::SetNotNull => TableChange::SetNotNull {
                        column,
                        not_null: true,
                    },
                    AlterColumnOperation::DropNotNull => TableChange::SetNotNull {
                        column,
                        not_null: false,
                    },
                    AlterColumnOperation::DropDefault => TableChange::SetDefault {
                        column,
                        default: None,
                    },
                    AlterColumnOperation::SetDefault { value } => {
                        let times = self.times;
                        let default = self.expression(value)?;
                        let default = match default == today() || default == local_now() {
                            true => Expression::Now,
                            false => default,
                        };
                        if self.times > times && default != Expression::Now {
                            return unsupported("a calculation with the time in DEFAULT");
                        }
                        TableChange::SetDefault {
                            column,
                            default: Some(default),
                        }
                    }
                    AlterColumnOperation::SetDataType {
                        data_type,
                        using,
                        had_set: _,
                    } => {
                        let (column_type, size) = column_type(&data_type)?;
                        let using = using.map(|using| self.using(using)).transpose()?;
                        TableChange::SetType {
                            column,
                            column_type,
                            size,
                            using,
                        }
                    }
                    op => return unsupported(format!("ALTER COLUMN {op}")),
                }]
            }
            operation => return unsupported(format!("ALTER TABLE {operation}")),
        };
        Ok(changes)
    }

    /// Reads the USING of ALTER COLUMN ... TYPE, which can only use the row.
    fn using(&mut self, using: Expr) -> Result<Expression> {
        let (subqueries, parameters) = (self.subqueries.len(), self.parameters);
        let using = self.expression(using)?;
        if self.subqueries.len() != subqueries || self.parameters != parameters {
            return unsupported("a query or a parameter in USING");
        }
        Ok(using)
    }

    fn insert(&mut self, mut insert: ast::Insert) -> Result<Insert> {
        let table = std::mem::replace(&mut insert.table, ast::TableObject::TableName(no_name()));
        let columns = std::mem::take(&mut insert.columns);
        let source = insert.source.take();
        let returning = insert.returning.take().unwrap_or_default();
        let on_conflict = match insert.on.take() {
            Some(ast::OnInsert::OnConflict(conflict)) => Some(conflict),
            None => None,
            _ => return unsupported("ON DUPLICATE KEY UPDATE"),
        };
        check_rest(&insert, &EMPTY.insert, "INSERT")?;

        let ast::TableObject::TableName(table) = table else {
            return unsupported("INSERT into something else than a table");
        };
        let Some(source) = source else {
            return unsupported("INSERT without VALUES");
        };
        let columns: Vec<_> = columns
            .into_iter()
            .map(single_name)
            .collect::<Result<_>>()?;
        let source = match &*source.body {
            ast::SetExpr::Values(_) => {
                let ast::SetExpr::Values(values) = query_body(*source)? else {
                    unreachable!("was checked above");
                };
                let rows = values.rows.into_iter().map(|row| {
                    let values = row.content.into_iter();
                    let value = |value| match value {
                        ast::Expr::Identifier(Ident {
                            ref value,
                            quote_style: None,
                            ..
                        }) if value.eq_ignore_ascii_case("DEFAULT") => Ok(None),
                        value => self.expression(value).map(Some),
                    };
                    values.map(value).collect()
                });
                InsertSource::Values(rows.collect::<Result<_>>()?)
            }
            _ => InsertSource::Query(Box::new(self.query(*source)?)),
        };
        Ok(Insert {
            table: table_name(table)?,
            columns: (!columns.is_empty()).then_some(columns),
            source,
            // After the source, as these also number the parameters.
            on_conflict: (on_conflict.map(|conflict| self.on_conflict(conflict))).transpose()?,
            returning: (returning.into_iter())
                .map(|item| self.select_item(item))
                .collect::<Result<_>>()?,
        })
    }

    fn on_conflict(&mut self, conflict: ast::OnConflict) -> Result<OnConflict> {
        let target = match conflict.conflict_target {
            None => None,
            Some(ast::ConflictTarget::OnConstraint(name)) => {
                Some(ConflictTarget::Constraint(single_name(name)?))
            }
            Some(ast::ConflictTarget::Columns { columns, predicate }) => {
                let condition = predicate.map(|condition| self.expression(condition));
                Some(ConflictTarget::Columns {
                    parts: (columns.into_iter())
                        .map(|name| match name.value.strip_prefix(EXPRESSION_MARK) {
                            Some(text) => KeyPart::Expression(text.to_owned()),
                            None => KeyPart::Column(name.value),
                        })
                        .collect(),
                    condition: condition.transpose()?,
                })
            }
        };
        let update = match conflict.action {
            ast::OnConflictAction::DoNothing => None,
            ast::OnConflictAction::DoUpdate(_) if target.is_none() => {
                let reason = "ON CONFLICT DO UPDATE needs the columns of a unique index";
                return Err(Error::Syntax(reason.into()));
            }
            ast::OnConflictAction::DoUpdate(update) => Some(ConflictUpdate {
                assignments: self.assignments(update.assignments)?,
                filter: (update.selection)
                    .map(|filter| self.expression(filter))
                    .transpose()?,
            }),
        };
        Ok(OnConflict { target, update })
    }

    fn assignments(
        &mut self,
        assignments: Vec<ast::Assignment>,
    ) -> Result<Vec<(String, Expression)>> {
        let assignments = assignments.into_iter().map(|assignment| {
            let ast::AssignmentTarget::ColumnName(column) = assignment.target else {
                return unsupported("setting several columns at once");
            };
            Ok((single_name(column)?, self.expression(assignment.value)?))
        });
        assignments.collect()
    }

    fn update(&mut self, mut update: ast::Update) -> Result<Update> {
        let table = std::mem::replace(&mut update.table, EMPTY.update.table.clone());
        let assignments = std::mem::take(&mut update.assignments);
        let filter = update.selection.take();
        let returning = update.returning.take().unwrap_or_default();
        check_rest(&update, &EMPTY.update, "UPDATE")?;

        Ok(Update {
            assignments: self.assignments(assignments)?,
            table: without_joins(table)?,
            filter: filter.map(|filter| self.expression(filter)).transpose()?,
            returning: (returning.into_iter())
                .map(|item| self.select_item(item))
                .collect::<Result<_>>()?,
        })
    }

    fn delete(&mut self, mut delete: ast::Delete) -> Result<Delete> {
        let ast::FromTable::WithFromKeyword(from) = &mut delete.from else {
            return unsupported("DELETE without FROM");
        };
        let from = std::mem::take(from);
        let filter = delete.selection.take();
        let returning = delete.returning.take().unwrap_or_default();
        check_rest(&delete, &EMPTY.delete, "DELETE")?;
        Ok(Delete {
            table: single_table(from)?.ok_or_else(|| Error::Syntax("no table".into()))?,
            filter: filter.map(|filter| self.expression(filter)).transpose()?,
            returning: (returning.into_iter())
                .map(|item| self.select_item(item))
                .collect::<Result<_>>()?,
        })
    }

    fn query(&mut self, mut query: ast::Query) -> Result<Select> {
        let (order, limit) = (query.order_by.take(), query.limit_clause.take());
        // Without a lock, COMMIT fails if someone else has changed the rows that a
        // transaction read. So what FOR UPDATE asks for is always so.
        query
            .locks
            .retain(|lock| lock.of.is_some() || lock.nonblock.is_some());
        let mut select = match query_body(query)? {
            // These also have an order and a limit of their own.
            ast::SetExpr::Query(query) if order.is_none() && limit.is_none() => {
                return self.nested_query(*query);
            }
            ast::SetExpr::Query(query) => {
                let inner = self.add_query(|this| this.nested_query(*query), Wanted::Rows)?;
                all_of_query(inner)
            }
            body => self.body(body)?,
        };
        if let Some(order) = order {
            select.order = self.order(order)?;
        }
        if let Some(limit) = limit {
            (select.limit, select.offset) = self.limit(limit)?;
        }
        Ok(select)
    }

    fn nested_query(&mut self, query: ast::Query) -> Result<Select> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(Error::InvalidQuery("queries are nested too deeply".into()));
        }
        let select = self.query(query);
        self.depth -= 1;
        select
    }

    /// Converts the part of a query before ORDER BY.
    fn body(&mut self, body: ast::SetExpr) -> Result<Select> {
        match body {
            ast::SetExpr::Select(select) => self.select(*select),
            ast::SetExpr::Query(query) => self.nested_query(*query),
            ast::SetExpr::SetOperation { .. } => self.combined(body),
            _ => unsupported("this kind of query"),
        }
    }

    /// Like `body`, for a part of UNION and the others. That can also be one row of VALUES,
    /// such as in `... UNION ALL VALUES (1, 2)`, which psql writes.
    fn combined_part(&mut self, body: ast::SetExpr) -> Result<Select> {
        let ast::SetExpr::Values(ast::Values {
            explicit_row: false,
            rows,
            ..
        }) = &body
        else {
            return self.body(body);
        };
        let [row] = rows.as_slice() else {
            return unsupported("VALUES with more than one row here");
        };
        let items = (0..row.len())
            .map(|position| format!("visaldb_slot_{position} AS column{}", position + 1));
        let sql = format!("SELECT {}", items.collect::<Vec<_>>().join(", "));
        let mut query = template_query(&sql)?;
        fill_query(&mut query, row);
        self.body(*query.body)
    }

    /// Converts UNION, EXCEPT and INTERSECT to a query of all rows that they return.
    fn combined(&mut self, mut body: ast::SetExpr) -> Result<Select> {
        // `a UNION b UNION c` is `(a UNION b) UNION c`. This is one list, as there can be
        // hundreds, which would be a very deep tree.
        let mut parts = Vec::new();
        while let ast::SetExpr::SetOperation {
            left,
            op,
            right,
            set_quantifier,
        } = body
        {
            let operation = match op {
                ast::SetOperator::Union => Operation::Union,
                ast::SetOperator::Except => Operation::Except,
                ast::SetOperator::Intersect => Operation::Intersect,
                _ => return unsupported(op),
            };
            let is_all = match set_quantifier {
                ast::SetQuantifier::All => true,
                ast::SetQuantifier::None | ast::SetQuantifier::Distinct => false,
                _ => return unsupported(set_quantifier),
            };
            parts.push((operation, is_all, *right));
            body = *left;
        }
        parts.push((Operation::Union, true, body));

        let first = self.subqueries.len();
        let mut combined = Vec::new();
        for (operation, is_all, body) in parts.into_iter().rev() {
            combined.push(Combined {
                query: self.add_query(|this| this.combined_part(body), Wanted::Rows)?,
                operation,
                is_all,
            });
        }
        let position = self.subqueries.len();
        for part in &combined {
            self.subqueries[part.query].parent = Some(position);
        }
        debug_assert!(
            self.subqueries[first..]
                .iter()
                .all(|each| each.parent.is_some())
        );
        self.subqueries.push(Subquery {
            combined,
            name: "the combined rows".to_owned(),
            ..Subquery::new(Select::default(), Wanted::Rows)
        });
        Ok(all_of_query(position))
    }

    /// Converts a query inside an expression, and returns its position in the list.
    fn subquery(&mut self, query: ast::Query, wanted: Wanted) -> Result<usize> {
        self.add_query(|this| this.query(query), wanted)
    }

    /// Adds a query to the list, after those inside of it.
    fn add_query(
        &mut self,
        convert: impl FnOnce(&mut Self) -> Result<Select>,
        wanted: Wanted,
    ) -> Result<usize> {
        let first = self.subqueries.len();
        let select = convert(self)?;
        let position = self.subqueries.len();
        for inner in &mut self.subqueries[first..] {
            inner.parent.get_or_insert(position);
        }
        self.subqueries.push(Subquery::new(select, wanted));
        Ok(position)
    }

    fn order(&mut self, order: ast::OrderBy) -> Result<Vec<OrderTerm>> {
        let ast::OrderBy {
            kind: ast::OrderByKind::Expressions(terms),
            interpolate: None,
        } = order
        else {
            return unsupported("this kind of ORDER BY");
        };
        let terms = terms.into_iter().map(|term| {
            let descending = match term.options.sort {
                None | Some(ast::OrderBySort::Asc) => false,
                Some(ast::OrderBySort::Desc) => true,
                Some(ast::OrderBySort::Using(_)) => return unsupported("ORDER BY USING"),
            };
            if term.with_fill.is_some() {
                return unsupported("ORDER BY WITH FILL");
            }
            let direction = Direction {
                descending,
                // NULL is the smallest value, unless the query says otherwise.
                nulls_first: term.options.nulls_first.unwrap_or(!descending),
            };
            Ok(OrderTerm {
                expression: self.expression(term.expr)?,
                direction,
            })
        });
        terms.collect()
    }

    /// Returns the limit and the offset.
    fn limit(
        &mut self,
        clause: ast::LimitClause,
    ) -> Result<(Option<Expression>, Option<Expression>)> {
        let (limit, offset, offset_first) = match clause {
            ast::LimitClause::LimitOffset {
                limit,
                offset,
                limit_by,
            } if limit_by.is_empty() => {
                let offset = offset.map(|offset| offset.value);
                let start = |part: &Option<Expr>| part.as_ref().map(|part| part.span().start);
                let offset_first = start(&offset) < start(&limit);
                (limit, offset, offset_first)
            }
            ast::LimitClause::OffsetCommaLimit { offset, limit } => {
                (Some(limit), Some(offset), true)
            }
            _ => return unsupported("LIMIT BY"),
        };
        // In the order of the text, as this also numbers the parameters.
        let mut convert = |part: Option<Expr>| part.map(|e| self.expression(e)).transpose();
        if offset_first {
            let offset = convert(offset)?;
            return Ok((convert(limit)?, offset));
        }
        Ok((convert(limit)?, convert(offset)?))
    }

    fn select(&mut self, mut select: ast::Select) -> Result<Select> {
        let mut items = std::mem::take(&mut select.projection);
        let mut from = std::mem::take(&mut select.from);
        if let Some(functions) = set_functions_in_items(&mut items)? {
            from.push(functions);
        }
        let filter = select.selection.take();
        let mut distinct_on = Vec::new();
        let distinct = match select.distinct.take() {
            None | Some(ast::Distinct::All) => false,
            Some(ast::Distinct::Distinct) => true,
            Some(ast::Distinct::On(keys)) => {
                distinct_on = keys;
                false
            }
        };
        let no_group = EMPTY.select.group_by.clone();
        let group = match std::mem::replace(&mut select.group_by, no_group) {
            ast::GroupByExpr::Expressions(group, modifiers) if modifiers.is_empty() => group,
            _ => return unsupported("this kind of GROUP BY"),
        };
        let having = select.having.take();
        check_rest(&select, &EMPTY.select, "SELECT")?;

        // Those that this writes have no place in the statement.
        let start = select.select_token.0.span.start;
        let names = match start.line {
            0 => Vec::new(),
            _ => (self
                .all_item_names
                .get(&(start.line, start.column))
                .cloned())
            .unwrap_or_default(),
        };
        let names = names.into_iter();
        // Before the items, as it comes before them, for the numbers of parameters.
        let distinct_on = distinct_on.into_iter().map(|key| self.expression(key));
        let distinct_on = distinct_on.collect::<Result<Vec<_>>>()?;
        let outer_names = std::mem::replace(&mut self.item_names, names);
        let items = items.into_iter().map(|item| self.select_item(item));
        let items = items.collect::<Result<_>>()?;
        self.item_names = outer_names;
        Ok(Select {
            distinct,
            distinct_on,
            items,
            from: self.from(from)?,
            filter: filter.map(|filter| self.expression(filter)).transpose()?,
            group: (group.into_iter())
                .map(|key| self.expression(key))
                .collect::<Result<_>>()?,
            having: having.map(|having| self.expression(having)).transpose()?,
            order: Vec::new(),
            limit: None,
            offset: None,
        })
    }

    fn from(&mut self, from: Vec<ast::TableWithJoins>) -> Result<Vec<FromTable>> {
        let mut tables = Vec::new();
        for first in from {
            self.joined_tables(first, &mut tables)?;
        }
        Ok(tables)
    }

    fn joined_tables(
        &mut self,
        first: ast::TableWithJoins,
        tables: &mut Vec<FromTable>,
    ) -> Result<()> {
        self.table_or_query(first.relation, tables)?;
        for join in first.joins {
            self.join(join, tables)?;
        }
        Ok(())
    }

    /// Adds one table, or all that are in parentheses.
    fn table_or_query(
        &mut self,
        relation: ast::TableFactor,
        tables: &mut Vec<FromTable>,
    ) -> Result<()> {
        let is_function = matches!(&relation, ast::TableFactor::Table { args: Some(_), .. });
        let relation = set_function(relation)?;
        let (table, query) = match relation {
            ast::TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => {
                self.depth += 1;
                if self.depth > MAX_DEPTH {
                    return Err(Error::InvalidQuery("FROM is nested too deeply".into()));
                }
                self.joined_tables(*table_with_joins, tables)?;
                self.depth -= 1;
                return Ok(());
            }
            ast::TableFactor::Derived {
                lateral,
                subquery,
                alias,
                sample: None,
            } => {
                let query = self.subquery(*subquery, Wanted::Rows)?;
                self.subqueries[query].is_lateral = is_function || lateral;
                let mut name = None;
                if let Some(alias) = alias {
                    let mut columns = alias.columns.into_iter();
                    if alias.at.is_some() || columns.clone().any(|each| each.data_type.is_some()) {
                        return unsupported("this kind of alias");
                    }
                    let subquery = &mut self.subqueries[query];
                    subquery.columns = columns.by_ref().map(|each| each.name.value).collect();
                    subquery.name.clone_from(&alias.name.value);
                    name = Some(alias.name.value);
                }
                let table = TableReference {
                    name: String::new(),
                    alias: name,
                };
                (table, Some(query))
            }
            relation => {
                let table = table_reference(relation)?;
                if pg::catalog::table_name(&table.name).is_some() {
                    self.uses_catalog = true;
                }
                (table, None)
            }
        };
        tables.push(FromTable {
            table,
            query,
            is_left: false,
            on: None,
            using: Vec::new(),
        });
        Ok(())
    }

    fn join(&mut self, join: ast::Join, tables: &mut Vec<FromTable>) -> Result<()> {
        use ast::{JoinConstraint, JoinOperator};

        let (is_left, constraint) = match join.join_operator {
            JoinOperator::Join(on) | JoinOperator::Inner(on) | JoinOperator::CrossJoin(on) => {
                (false, on)
            }
            JoinOperator::Left(on) | JoinOperator::LeftOuter(on) => (true, on),
            JoinOperator::Right(_) | JoinOperator::RightOuter(_) => {
                return unsupported("RIGHT JOIN");
            }
            JoinOperator::FullOuter(_) => return unsupported("FULL JOIN"),
            _ => return unsupported("this kind of JOIN"),
        };
        if join.global {
            return unsupported("GLOBAL JOIN");
        }
        let first = tables.len();
        self.table_or_query(join.relation, tables)?;
        let mut using = Vec::new();
        let on = match constraint {
            JoinConstraint::On(on) => Some(self.expression(on)?),
            JoinConstraint::Using(names) => {
                for name in names {
                    match &name.0[..] {
                        [ObjectNamePart::Identifier(only)] => using.push(only.value.clone()),
                        _ => return Err(Error::Syntax(format!("{name} in USING"))),
                    }
                }
                None
            }
            JoinConstraint::None if is_left => {
                return Err(Error::Syntax("LEFT JOIN needs ON".into()));
            }
            JoinConstraint::None => None,
            JoinConstraint::Natural => return unsupported("NATURAL JOIN"),
            JoinConstraint::UsingAlias(..) => return unsupported("USING (...) AS"),
        };
        if !using.is_empty() && tables.len() - first != 1 {
            return unsupported("USING with several tables in parentheses");
        }
        match &mut tables[first..] {
            [table] => {
                table.is_left = is_left;
                table.on = on;
                table.using = using;
            }
            _ if is_left => return unsupported("LEFT JOIN with several tables in parentheses"),
            [.., last] => match (last.on.take(), on) {
                (inner, None) => last.on = inner,
                // That ON only decides which rows match.
                (Some(_), Some(_)) if last.is_left => {
                    return unsupported("ON after a LEFT JOIN in parentheses");
                }
                (None, on) => last.on = on,
                (Some(inner), Some(on)) => last.on = Some(Expression::And(vec![inner, on])),
            },
            [] => {}
        }
        Ok(())
    }

    fn select_item(&mut self, item: ast::SelectItem) -> Result<SelectItem> {
        Ok(match item {
            ast::SelectItem::UnnamedExpr(expression) => SelectItem::Expression {
                name: self.item_names.next().unwrap_or_default(),
                expression: self.expression(expression)?,
                has_alias: false,
            },
            ast::SelectItem::ExprWithAlias { expr, alias } => {
                self.item_names.next();
                SelectItem::Expression {
                    expression: self.expression(expr)?,
                    name: alias.value,
                    has_alias: true,
                }
            }
            ast::SelectItem::Wildcard(options)
                if options == ast::WildcardAdditionalOptions::default() =>
            {
                self.item_names.next();
                SelectItem::All
            }
            ast::SelectItem::QualifiedWildcard(
                ast::SelectItemQualifiedWildcardKind::ObjectName(name),
                options,
            ) if options == ast::WildcardAdditionalOptions::default() => {
                self.item_names.next();
                SelectItem::AllOf(table_name(name)?)
            }
            _ => return unsupported("this kind of SELECT item"),
        })
    }

    fn expression(&mut self, expression: Expr) -> Result<Expression> {
        if self.depth == MAX_DEPTH {
            return Err(Error::Syntax("an expression is nested too deeply".into()));
        }
        self.depth += 1;
        let result = self.nested_expression(expression);
        self.depth -= 1;
        result
    }

    fn nested_expression(&mut self, expression: Expr) -> Result<Expression> {
        let boxed = |converter: &mut Self, expression: Box<Expr>| {
            converter.expression(*expression).map(Box::new)
        };
        let not = |expression, negated| match negated {
            true => Expression::Not(Box::new(expression)),
            false => expression,
        };
        Ok(match expression {
            // Functions without parentheses, as in standard SQL.
            Expr::Identifier(name)
                if name.quote_style.is_none()
                    && ["session_user", "current_user", "current_role"]
                        .contains(&name.value.to_ascii_lowercase().as_str()) =>
            {
                Expression::Pg(PgFunction::User, Vec::new())
            }
            Expr::Identifier(name) => Expression::Column {
                table: None,
                name: name.value,
            },
            Expr::CompoundIdentifier(mut parts)
                if parts.len() == 2 || parts.len() == 3 && is_public(&parts[0]) =>
            {
                let name = parts.pop().map(|part| part.value).unwrap_or_default();
                let table = parts.pop().map(|part| part.value);
                Expression::Column { table, name }
            }
            Expr::Value(value) => self.value(value.value, "")?,
            Expr::Nested(inner) => self.expression(*inner)?,
            Expr::IsNull(value) => Expression::IsNull(boxed(self, value)?),
            Expr::IsDistinctFrom(left, right) => {
                let (left, right) = (boxed(self, left)?, boxed(self, right)?);
                Expression::Compare(Comparison::Distinct, left, right)
            }
            Expr::IsNotDistinctFrom(left, right) => {
                let (left, right) = (boxed(self, left)?, boxed(self, right)?);
                Expression::Compare(Comparison::NotDistinct, left, right)
            }
            Expr::IsNotNull(value) => not(Expression::IsNull(boxed(self, value)?), true),
            Expr::UnaryOp { op, expr } => match (op, *expr) {
                (ast::UnaryOperator::Not, expr) => not(self.expression(expr)?, true),
                // The smallest integer only fits together with its sign.
                (ast::UnaryOperator::Minus, Expr::Value(value))
                    if matches!(value.value, ast::Value::Number(..)) =>
                {
                    self.value(value.value, "-")?
                }
                (ast::UnaryOperator::Minus, expr) => {
                    Expression::Negate(Box::new(self.expression(expr)?))
                }
                (ast::UnaryOperator::Plus, expr) => {
                    Expression::Plus(Box::new(self.expression(expr)?))
                }
                (op, _) => return unsupported(format!("operator {op}")),
            },
            Expr::Between {
                expr,
                negated,
                low,
                high,
            } => {
                let value = boxed(self, expr)?;
                let (low, high) = (boxed(self, low)?, boxed(self, high)?);
                not(Expression::Between(value, low, high), negated)
            }
            Expr::In {
                expr,
                target: ast::InTarget::List(list),
                negated,
                global: false,
            } => {
                let value = boxed(self, expr)?;
                let list = list.into_iter().map(|item| self.expression(item));
                not(Expression::In(value, list.collect::<Result<_>>()?), negated)
            }
            Expr::BinaryOp { left, op, right } => self.binary(*left, op, *right)?,
            Expr::Substring {
                expr,
                substring_from,
                substring_for,
                special: _,
                shorthand: _,
            } => {
                let mut arguments = vec![self.expression(*expr)?];
                arguments.push(match substring_from {
                    Some(start) => self.expression(*start)?,
                    None => Expression::Constant(Value::Integer(1)),
                });
                if let Some(length) = substring_for {
                    arguments.push(self.expression(*length)?);
                }
                Expression::Text(TextFunction::Substring, arguments)
            }
            Expr::Trim {
                trim_where,
                trim_what,
                expr,
                trim_characters,
            } => {
                let side = match trim_where {
                    None | Some(ast::TrimWhereField::Both) => Side::Both,
                    Some(ast::TrimWhereField::Leading) => Side::Start,
                    Some(ast::TrimWhereField::Trailing) => Side::End,
                };
                let mut before = trim_what.map(|what| self.expression(*what)).transpose()?;
                let mut arguments = vec![self.expression(*expr)?];
                arguments.extend(before.take());
                for each in trim_characters.into_iter().flatten() {
                    arguments.push(self.expression(each)?);
                }
                Expression::Text(TextFunction::Trim(side), arguments)
            }
            Expr::Position { expr, r#in } => {
                let wanted = self.expression(*expr)?;
                let text = self.expression(*r#in)?;
                Expression::Text(TextFunction::Position, vec![text, wanted])
            }
            // An array in a column of the catalog, or a parameter, as a text.
            Expr::AnyOp {
                left,
                compare_op: ast::BinaryOperator::Eq,
                right,
                is_some: _,
            } if matches!(*right, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
                || is_array_parameter(&right) =>
            {
                let value = self.expression(*left)?;
                let array = self.expression(*right)?;
                if let Expression::Parameter(position) = array {
                    self.arrays.push((position, None));
                }
                Expression::Pg(PgFunction::ArrayContains, vec![value, array])
            }
            // This is how PostgreSQL shows `a IN (1, 2)`.
            Expr::AnyOp {
                left,
                compare_op: ast::BinaryOperator::Eq,
                right,
                is_some: _,
            } => {
                let value = boxed(self, left)?;
                Expression::In(value, self.array(*right)?)
            }
            Expr::AllOp {
                left,
                compare_op: ast::BinaryOperator::NotEq,
                right,
            } => {
                let value = boxed(self, left)?;
                not(Expression::In(value, self.array(*right)?), true)
            }
            Expr::AnyOp {
                left,
                compare_op,
                right,
                is_some: _,
            } => {
                let like = like_operator(&compare_op)?;
                let value = self.expression(*left)?;
                Expression::Or(self.like_each(value, *right, like)?)
            }
            Expr::AllOp {
                left,
                compare_op,
                right,
            } => {
                let like = like_operator(&compare_op)?;
                let value = self.expression(*left)?;
                Expression::And(self.like_each(value, *right, like)?)
            }
            Expr::Like {
                negated,
                any,
                expr,
                pattern,
                escape_char,
            } => self.like(*expr, *pattern, escape_char, any, (false, negated))?,
            Expr::ILike {
                negated,
                any,
                expr,
                pattern,
                escape_char,
            } => self.like(*expr, *pattern, escape_char, any, (true, negated))?,
            Expr::Case {
                case_token: _,
                end_token: _,
                operand,
                conditions,
                else_result,
            } => {
                // In the order of the text, as this also numbers the parameters.
                let operand = operand.map(|operand| boxed(self, operand)).transpose()?;
                let branches = conditions.into_iter().map(|branch| {
                    let when = self.expression(branch.condition)?;
                    Ok((when, self.expression(branch.result)?))
                });
                let branches = branches.collect::<Result<_>>()?;
                let otherwise = else_result.map(|result| boxed(self, result)).transpose()?;
                Expression::Case {
                    operand,
                    branches,
                    otherwise,
                }
            }
            // `$1::int[]`: an array of integers.
            Expr::Cast {
                kind: ast::CastKind::Cast | ast::CastKind::DoubleColon,
                expr,
                data_type:
                    ast::DataType::Array(
                        ast::ArrayElemTypeDef::Qualified(element, None)
                        | ast::ArrayElemTypeDef::SquareBracket(element, None),
                    ),
                format: None,
            } if matches!(
                &*expr,
                Expr::Value(ast::ValueWithSpan {
                    value: ast::Value::Placeholder(_),
                    ..
                })
            ) && (catalog_type(&element).is_some() || cast_type(&element).is_ok()) =>
            {
                let parameter = self.expression(*expr)?;
                if let Expression::Parameter(position) = parameter {
                    let element = match catalog_type(&element) {
                        Some(CatalogType::Same(found)) => Some(found),
                        _ => cast_type(&element).ok().map(|(found, _)| found),
                    };
                    self.arrays.push((position, element));
                }
                Expression::Cast(Box::new(parameter), Type::Text, Size::Any)
            }
            // A `tsvector` or a `tsquery` that is written as PostgreSQL shows them.
            Expr::Cast {
                kind: ast::CastKind::Cast | ast::CastKind::DoubleColon,
                expr,
                data_type,
                format: None,
            } if let Some(function) = search_cast(&data_type) => {
                Expression::Search(function, vec![self.expression(*expr)?])
            }
            Expr::Cast {
                kind: ast::CastKind::Cast | ast::CastKind::DoubleColon,
                expr,
                data_type,
                format: None,
            } if let Some(found) = type_oids(&expr, &data_type) => Expression::Constant(found?),
            Expr::Cast {
                kind: ast::CastKind::Cast | ast::CastKind::DoubleColon,
                expr,
                data_type,
                format: None,
            } => match catalog_type(&data_type) {
                Some(CatalogType::Relation) => {
                    let function = match &*expr {
                        Expr::Value(value)
                            if matches!(value.value, ast::Value::SingleQuotedString(_)) =>
                        {
                            PgFunction::RelationOid
                        }
                        _ => PgFunction::RelationName,
                    };
                    self.uses_catalog = true;
                    Expression::Pg(function, vec![self.expression(*expr)?])
                }
                Some(CatalogType::Function(function)) => {
                    Expression::Pg(function, vec![self.expression(*expr)?])
                }
                Some(CatalogType::Procedure { has_arguments }) => match *expr {
                    // Only names of functions, which are compared with others.
                    Expr::Value(ast::ValueWithSpan {
                        value: ast::Value::SingleQuotedString(name),
                        ..
                    }) => {
                        let name = name.strip_prefix("pg_catalog.").unwrap_or(&name);
                        Expression::Constant(Value::Text(name.to_owned()))
                    }
                    other => {
                        self.uses_catalog = true;
                        let function = PgFunction::FunctionName { has_arguments };
                        Expression::Pg(function, vec![self.expression(other)?])
                    }
                },
                Some(CatalogType::Same(to)) => Expression::Cast(boxed(self, expr)?, to, Size::Any),
                None => {
                    let (to, size) = cast_type(&data_type)?;
                    Expression::Cast(boxed(self, expr)?, to, size)
                }
            },
            Expr::Cast { .. } => return unsupported("this kind of CAST"),
            Expr::TypedString(text) if !text.uses_odbc_syntax => {
                let (to, size) = match text.data_type {
                    ast::DataType::Timestamp(..) | ast::DataType::Date => {
                        column_type(&text.data_type)?
                    }
                    other => return unsupported(format!("a text after {other}")),
                };
                let text = self.value(text.value.value, "")?;
                Expression::Cast(Box::new(text), to, size)
            }
            Expr::Collate { .. } => return unsupported("COLLATE"),
            Expr::Function(function) => self.function(function)?,
            // `indkey[0]`, for the arrays of numbers in the catalog.
            // `c.conkey[1]` is `c`, then `.conkey`, then `[1]`.
            Expr::CompoundFieldAccess {
                root,
                mut access_chain,
            } if matches!(
                access_chain.last(),
                Some(ast::AccessExpr::Subscript(ast::Subscript::Index { .. }))
            ) && (access_chain.len() == 1
                || matches!(&*root, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
                    && access_chain[..access_chain.len() - 1]
                        .iter()
                        .all(|each| matches!(each, ast::AccessExpr::Dot(Expr::Identifier(_))))) =>
            {
                let Some(ast::AccessExpr::Subscript(ast::Subscript::Index { index })) =
                    access_chain.pop()
                else {
                    unreachable!("was matched above");
                };
                let root = match (*root, access_chain.is_empty()) {
                    (root, true) => root,
                    (Expr::Identifier(name), false) => {
                        let mut names = vec![name];
                        names.extend(access_chain.into_iter().filter_map(|each| match each {
                            ast::AccessExpr::Dot(Expr::Identifier(name)) => Some(name),
                            _ => None,
                        }));
                        Expr::CompoundIdentifier(names)
                    }
                    (Expr::CompoundIdentifier(mut names), false) => {
                        names.extend(access_chain.into_iter().filter_map(|each| match each {
                            ast::AccessExpr::Dot(Expr::Identifier(name)) => Some(name),
                            _ => None,
                        }));
                        Expr::CompoundIdentifier(names)
                    }
                    _ => unreachable!("was matched above"),
                };
                let element = match is_schemas(&root) {
                    true => PgFunction::Element,
                    false => PgFunction::ArrayElement,
                };
                let arguments = vec![self.expression(root)?, self.expression(index)?];
                Expression::Pg(element, arguments)
            }
            // `(keys).n`, where `keys` is from `_pg_expandarray`.
            Expr::CompoundFieldAccess { root, access_chain }
                if let (Expr::Nested(_), Some(field)) = (&*root, expanded_field(&access_chain)) =>
            {
                Expression::Pg(field, vec![self.expression(*root)?])
            }
            Expr::In {
                expr,
                target: ast::InTarget::Subquery(query),
                negated,
                global: false,
            } => {
                let value = boxed(self, expr)?;
                let subquery = self.subquery(*query, Wanted::List)?;
                not(Expression::InSubquery(value, subquery), negated)
            }
            Expr::Subquery(query) => Expression::Subquery(self.subquery(*query, Wanted::Value)?),
            Expr::Exists { subquery, negated } => {
                let subquery = self.subquery(*subquery, Wanted::Exists)?;
                not(Expression::Subquery(subquery), negated)
            }
            Expr::In { .. } => return unsupported("this kind of IN"),
            Expr::Interval(_) => return unsupported(INTERVAL_ALONE),
            Expr::Extract { field, expr, .. } => {
                let Some(part) = Part::named(&field.to_string()) else {
                    return unsupported(format!("EXTRACT of {field}"));
                };
                let function = ScalarFunction::Part(part, true);
                Expression::Scalar(function, vec![self.expression(*expr)?])
            }
            // Without `TO` a unit of time, and without a scale.
            Expr::Floor {
                expr,
                field: ast::CeilFloorKind::DateTimeField(ast::DateTimeField::NoDateTime),
            } => Expression::Scalar(ScalarFunction::Floor, vec![self.expression(*expr)?]),
            Expr::Ceil {
                expr,
                field: ast::CeilFloorKind::DateTimeField(ast::DateTimeField::NoDateTime),
            } => Expression::Scalar(ScalarFunction::Ceiling, vec![self.expression(*expr)?]),
            _ => return unsupported("this kind of expression"),
        })
    }

    /// `date_trunc('hour', time)` and `time_bucket('1 hour', time)`.
    fn time_function(&mut self, name: &str, function: ast::Function) -> Result<Expression> {
        use ast::{FunctionArg, FunctionArgExpr, FunctionArguments};

        let ast::Function {
            name: _,
            uses_odbc_syntax: false,
            parameters: FunctionArguments::None,
            args: FunctionArguments::List(list),
            filter: None,
            null_treatment: None,
            over: None,
            within_group,
        } = function
        else {
            return unsupported(format!("this use of {name}"));
        };
        if !within_group.is_empty()
            || !list.clauses.is_empty()
            || list.duplicate_treatment.is_some()
        {
            return unsupported(format!("this use of {name}"));
        }
        let arguments = list.args.into_iter().map(|argument| match argument {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(argument)) => Ok(argument),
            _ => unsupported(format!("this argument of {name}")),
        });
        let arguments: Vec<Expr> = arguments.collect::<Result<_>>()?;
        let Ok([first, time]) = <[Expr; 2]>::try_from(arguments) else {
            let reason = match name {
                "date_trunc" => "date_trunc needs a unit and a time",
                _ => "time_bucket needs a width and a time",
            };
            return Err(Error::InvalidQuery(reason.into()));
        };
        let function = match name {
            "date_trunc" => TimeFunction::Truncate(time::unit(&first)?),
            _ => TimeFunction::Bucket(time::width(&first)?),
        };
        Ok(Expression::Time(function, Box::new(self.expression(time)?)))
    }

    /// Converts a function of full-text search. The configuration, such as `'english'`, comes
    /// first if there is one, and must be written as a text.
    fn search_call(
        &mut self,
        name: &str,
        found: SearchFunction,
        function: ast::Function,
    ) -> Result<Expression> {
        use ast::{FunctionArg, FunctionArgExpr, FunctionArguments};

        let ast::Function {
            uses_odbc_syntax: false,
            parameters: FunctionArguments::None,
            args: FunctionArguments::List(list),
            filter: None,
            null_treatment: None,
            over: None,
            within_group,
            ..
        } = function
        else {
            return unsupported(format!("this use of {name}"));
        };
        if !within_group.is_empty()
            || !list.clauses.is_empty()
            || list.duplicate_treatment.is_some()
        {
            return unsupported(format!("this use of {name}"));
        }
        let mut arguments = Vec::new();
        for argument in list.args {
            match argument {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(argument)) => arguments.push(argument),
                _ => return unsupported(format!("this argument of {name}")),
            }
        }
        // How many arguments there can be without a configuration.
        let (least, most) = match found {
            SearchFunction::Rank | SearchFunction::Headline(_) => (2, 3),
            _ => (1, 1),
        };
        let has_config = match found {
            SearchFunction::Rank => false,
            // With three arguments, the last can be the options, or the first the
            // configuration. PostgreSQL knows it from their types.
            SearchFunction::Headline(_) if arguments.len() == most => {
                is_search_config(&arguments[0]) && !is_search_query(&arguments[1])
            }
            _ => arguments.len() == most + 1,
        };
        let mut found = found;
        if has_config {
            found = found.with(search_config(&arguments.remove(0))?);
        }
        if !(least..=most).contains(&arguments.len()) {
            let reason = format!("{name} has the wrong number of arguments");
            return Err(Error::InvalidQuery(reason));
        }
        let arguments = arguments.into_iter().map(|each| self.expression(each));
        Ok(Expression::Search(found, arguments.collect::<Result<_>>()?))
    }

    fn function(&mut self, function: ast::Function) -> Result<Expression> {
        use ast::{DuplicateTreatment, FunctionArg, FunctionArgExpr, FunctionArguments};

        let name = function.name.to_string();
        // PostgreSQL shows some names in quotes, such as `"left"`.
        let lower_name = match &function.name.0[..] {
            [ObjectNamePart::Identifier(name)] => name.value.to_ascii_lowercase(),
            [
                ObjectNamePart::Identifier(schema),
                ObjectNamePart::Identifier(name),
            ] if schema.value.eq_ignore_ascii_case("pg_catalog") => name.value.to_ascii_lowercase(),
            _ => name.to_ascii_lowercase(),
        };
        if let Some(found) = pg::functions::find(&lower_name) {
            return self.pg_call(function, found);
        }
        if let Some(found) = SearchFunction::named(&lower_name) {
            return self.search_call(&name, found, function);
        }
        if lower_name == "row_number" {
            return self.row_number(function);
        }
        if ["date_trunc", "time_bucket"].contains(&lower_name.as_str()) {
            return self.time_function(&lower_name, function);
        }
        if lower_name == "array"
            && let ast::FunctionArguments::Subquery(query) = function.args
        {
            return self.array_of_rows(*query);
        }
        if ["current_timestamp", "localtimestamp", "now"].contains(&lower_name.as_str()) {
            // With an argument, it would have fewer digits.
            let text = function.to_string().to_ascii_lowercase();
            let is_call = lower_name == "now";
            if text != if is_call { "now()" } else { &lower_name } {
                return unsupported(format!("this use of {name}"));
            }
            self.times += 1;
            return Ok(match lower_name.as_str() {
                "localtimestamp" => local_now(),
                _ => Expression::Now,
            });
        }
        // The second one is of the extension uuid-ossp.
        let is_random = ["gen_random_uuid", "uuid_generate_v4"].iter().any(|each| {
            let text = function.to_string().to_ascii_lowercase();
            let text = text.strip_prefix("public.").unwrap_or(&text);
            let text = text.strip_prefix("pg_catalog.").unwrap_or(text);
            text.strip_suffix("()") == Some(each)
        });
        if is_random {
            self.randoms += 1;
            return Ok(Expression::RandomUuid);
        }
        if lower_name == "current_date" {
            if !function.to_string().eq_ignore_ascii_case(&name) {
                return unsupported(format!("this use of {name}"));
            }
            self.times += 1;
            return Ok(today());
        }
        let found = match lower_name.as_str() {
            "count" => Some(Function::Count),
            "sum" => Some(Function::Sum),
            "avg" => Some(Function::Average),
            "min" => Some(Function::Min),
            "max" => Some(Function::Max),
            "string_agg" => Some(Function::StringAgg),
            "array_agg" => Some(Function::ArrayAgg),
            "coalesce" | "nullif" | "abs" | "mod" | "date_part" => None,
            name if ScalarFunction::named(name).is_some() => None,
            name if text_function(name).is_some() || size_function(name).is_some() => None,
            _ => return unsupported(format!("function {name}")),
        };
        let ast::Function {
            name: _,
            uses_odbc_syntax: false,
            parameters: FunctionArguments::None,
            args: FunctionArguments::List(mut list),
            filter: None,
            null_treatment: None,
            over: None,
            within_group,
        } = function
        else {
            return unsupported(format!("this use of {name}"));
        };
        let Some(found) = found else {
            let has_more = !within_group.is_empty() || !list.clauses.is_empty();
            if has_more || list.duplicate_treatment.is_some() {
                return unsupported(format!("this use of {name}"));
            }
            let is_size = size_function(&lower_name).is_some();
            let arguments = list.args.into_iter().map(|argument| match argument {
                // A name of a table as PostgreSQL has it: 'users'::regclass.
                FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Cast {
                    expr, data_type, ..
                })) if is_size && data_type.to_string().eq_ignore_ascii_case("regclass") => {
                    self.expression(*expr)
                }
                FunctionArg::Unnamed(FunctionArgExpr::Expr(argument)) => self.expression(argument),
                _ => unsupported(format!("this argument of {name}")),
            });
            let mut arguments: Vec<_> = arguments.collect::<Result<_>>()?;
            if let Some(function) = size_function(&lower_name) {
                let (Some(argument), true) = (arguments.pop(), arguments.is_empty()) else {
                    let reason = format!("{name} has the wrong number of arguments");
                    return Err(Error::InvalidQuery(reason));
                };
                self.uses_sizes = true;
                return Ok(Expression::Size(function, Box::new(argument)));
            }
            if let Some(function) = text_function(&lower_name) {
                return match function.arguments(arguments.len()) {
                    Some(_) => Ok(Expression::Text(function, arguments)),
                    None => {
                        let reason = format!("{name} has the wrong number of arguments");
                        Err(Error::InvalidQuery(reason))
                    }
                };
            }
            let wrong_count = || {
                let reason = format!("{name} has the wrong number of arguments");
                Error::InvalidQuery(reason)
            };
            if lower_name == "mod" {
                let (Some(right), Some(left), true) =
                    (arguments.pop(), arguments.pop(), arguments.is_empty())
                else {
                    return Err(wrong_count());
                };
                let (left, right) = (Box::new(left), Box::new(right));
                return Ok(Expression::Arithmetic(Arithmetic::Remainder, left, right));
            }
            if lower_name == "date_part" {
                let (Some(time), Some(Expression::Constant(Value::Text(part))), true) =
                    (arguments.pop(), arguments.pop(), arguments.is_empty())
                else {
                    let reason = "date_part needs a part that is written in the statement, \
                                  such as 'year', and a time";
                    return Err(Error::InvalidQuery(reason.into()));
                };
                let Some(part) = Part::named(&part) else {
                    return unsupported(format!("date_part of {part}"));
                };
                return Ok(Expression::Scalar(
                    ScalarFunction::Part(part, false),
                    vec![time],
                ));
            }
            if let Some(function) = ScalarFunction::named(&lower_name) {
                if !function.takes(arguments.len()) {
                    return Err(wrong_count());
                }
                if function == ScalarFunction::Random {
                    self.randoms += 1;
                }
                return Ok(Expression::Scalar(function, arguments));
            }
            let last = arguments.pop().map(Box::new);
            return match (
                lower_name.as_str(),
                last,
                arguments.pop(),
                arguments.is_empty(),
            ) {
                ("abs", Some(value), None, _) => Ok(Expression::Absolute(value)),
                ("nullif", Some(other), Some(value), true) => {
                    Ok(Expression::NullIf(Box::new(value), other))
                }
                ("coalesce", Some(last), before, _) => {
                    arguments.extend(before);
                    arguments.push(*last);
                    Ok(Expression::Coalesce(arguments))
                }
                _ => {
                    let reason = format!("{name} has the wrong number of arguments");
                    Err(Error::InvalidQuery(reason))
                }
            };
        };
        let mut separator = None;
        if found == Function::StringAgg {
            let last = list.args.pop();
            let Some(FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(
                ast::ValueWithSpan {
                    value: ast::Value::SingleQuotedString(text),
                    ..
                },
            )))) = last
            else {
                return unsupported(format!("{name} without a text in quotes after the value"));
            };
            separator = Some(text);
        }
        let argument = match (list.args.pop(), list.args.is_empty()) {
            (Some(FunctionArg::Unnamed(argument)), true) => argument,
            _ => return unsupported(format!("{name} without exactly one argument")),
        };
        let mut order = Vec::new();
        for clause in std::mem::take(&mut list.clauses) {
            let ast::FunctionArgumentClause::OrderBy(terms) = clause else {
                return unsupported(format!("this use of {name}"));
            };
            order.extend(self.order(ast::OrderBy {
                kind: ast::OrderByKind::Expressions(terms),
                interpolate: None,
            })?);
        }
        if !within_group.is_empty() {
            return unsupported(format!("this use of {name}"));
        }
        let distinct = list.duplicate_treatment == Some(DuplicateTreatment::Distinct);
        let argument = match argument {
            FunctionArgExpr::Expr(argument) => Some(Box::new(self.expression(argument)?)),
            FunctionArgExpr::Wildcard
                if found == Function::Count && list.duplicate_treatment.is_none() =>
            {
                None
            }
            _ => return unsupported(format!("this argument of {name}")),
        };
        Ok(Expression::Aggregate {
            function: found,
            argument,
            distinct,
            separator,
            order,
        })
    }

    fn row_number(&mut self, mut function: ast::Function) -> Result<Expression> {
        const NAME: &str = "row_number";

        let over = function.over.take();
        if !function
            .to_string()
            .to_ascii_lowercase()
            .ends_with("row_number()")
        {
            return unsupported(format!("this use of {NAME}"));
        }
        let Some(ast::WindowType::WindowSpec(ast::WindowSpec {
            window_name: None,
            partition_by,
            order_by,
            window_frame: None,
        })) = over
        else {
            return unsupported(format!(
                "{NAME} without OVER (PARTITION BY ... ORDER BY ...)"
            ));
        };
        let partition = partition_by.into_iter().map(|key| self.expression(key));
        Ok(Expression::RowNumber {
            partition: partition.collect::<Result<_>>()?,
            order: self.order(ast::OrderBy {
                kind: ast::OrderByKind::Expressions(order_by),
                interpolate: None,
            })?,
        })
    }

    /// Converts a function of PostgreSQL for its catalog.
    /// `array(SELECT ...)`: the values of the rows as an array, written as PostgreSQL writes it,
    /// such as `{a,b}`.
    fn array_of_rows(&mut self, mut query: ast::Query) -> Result<Expression> {
        let ast::SetExpr::Select(select) = &mut *query.body else {
            return unsupported("array with something else than a SELECT");
        };
        let [ast::SelectItem::UnnamedExpr(_) | ast::SelectItem::ExprWithAlias { .. }] =
            select.projection.as_slice()
        else {
            return unsupported("array of a query without exactly one value");
        };
        let (ast::SelectItem::UnnamedExpr(value)
        | ast::SelectItem::ExprWithAlias { expr: value, .. }) = select.projection.remove(0)
        else {
            unreachable!("was matched above");
        };
        select.projection.push(ast::SelectItem::ExprWithAlias {
            expr: value,
            alias: Ident::with_quote('"', "element"),
        });
        let sql = "SELECT '{' || COALESCE(string_agg(CAST(element AS TEXT), ','), '') || '}' \
                   FROM (SELECT 1) AS elements";
        let mut template = template_query(sql)?;
        let ast::SetExpr::Select(select) = &mut *template.body else {
            unreachable!("it is a SELECT");
        };
        let ast::TableFactor::Derived { subquery, .. } = &mut select.from[0].relation else {
            unreachable!("it is a query in FROM");
        };
        **subquery = query;
        self.expression(Expr::Subquery(template))
    }

    fn pg_call(
        &mut self,
        function: ast::Function,
        found: pg::functions::Found,
    ) -> Result<Expression> {
        use ast::{FunctionArg, FunctionArgExpr, FunctionArguments};
        use pg::functions::Found;

        let name = function.name.to_string();
        let ast::Function {
            uses_odbc_syntax: false,
            parameters: FunctionArguments::None,
            filter: None,
            null_treatment: None,
            over: None,
            within_group,
            args,
            ..
        } = function
        else {
            return unsupported(format!("this use of {name}"));
        };
        let arguments = match args {
            FunctionArguments::None => Vec::new(),
            FunctionArguments::List(list)
                if list.duplicate_treatment.is_none() && list.clauses.is_empty() =>
            {
                list.args
            }
            _ => return unsupported(format!("this use of {name}")),
        };
        if !within_group.is_empty() {
            return unsupported(format!("this use of {name}"));
        }
        // All of them, also where they are not used, so that the parameters are counted.
        let arguments = arguments.into_iter().map(|argument| match argument {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(argument)) => self.expression(argument),
            _ => unsupported(format!("this argument of {name}")),
        });
        let mut arguments: Vec<_> = arguments.collect::<Result<_>>()?;
        Ok(match found {
            Found::Function(function) => {
                if function.uses_catalog() {
                    self.uses_catalog = true;
                }
                Expression::Pg(function, arguments)
            }
            Found::Constant(value) => Expression::Constant(value),
            Found::First if !arguments.is_empty() => arguments.swap_remove(0),
            Found::First => {
                return Err(Error::InvalidQuery(format!("{name} needs an argument")));
            }
        })
    }

    /// Converts a chain of operators, such as `a AND b AND c`. The parser nests the
    /// first ones most deeply, so this goes down in a loop.
    fn binary(&mut self, left: Expr, op: ast::BinaryOperator, right: Expr) -> Result<Expression> {
        let mut first = left;
        let mut others = vec![(op, right)];
        while let Expr::BinaryOp { left, op, right } = first {
            others.push((op, *right));
            first = *left;
        }
        let mut result = match time::interval(&first)? {
            // `interval '1 day' + time`
            Some(length) => {
                let Some((ast::BinaryOperator::Plus, time)) = others.pop() else {
                    return unsupported(INTERVAL_ALONE);
                };
                if time::interval(&time)?.is_some() {
                    return unsupported(INTERVAL_ALONE);
                }
                let time = Box::new(self.expression(time)?);
                Expression::Time(TimeFunction::Shift(length), time)
            }
            None => self.expression(first)?,
        };
        for (op, right) in others.into_iter().rev() {
            let length = match op {
                ast::BinaryOperator::Plus => time::interval(&right)?,
                ast::BinaryOperator::Minus => {
                    time::interval(&right)?.map(|length| length.negated())
                }
                _ => None,
            };
            if let Some(length) = length {
                result = Expression::Time(TimeFunction::Shift(length), Box::new(result));
                continue;
            }
            result = match like_operator(&op) {
                Ok(like) => self.like_one(result, right, None, like)?,
                Err(_) => combine(result, op, self.expression(right)?)?,
            };
        }
        Ok(result)
    }

    fn like(
        &mut self,
        value: Expr,
        pattern: Expr,
        escape: Option<Box<Expr>>,
        any: bool,
        like: (bool, bool),
    ) -> Result<Expression> {
        let value = self.expression(value)?;
        match (any, escape) {
            (false, escape) => self.like_one(value, pattern, escape.map(|each| *each), like),
            (true, None) => Ok(Expression::Or(self.like_each(value, pattern, like)?)),
            (true, Some(_)) => unsupported("LIKE ANY with ESCAPE"),
        }
    }

    /// `ignores_case` and `negated` are for ILIKE and NOT.
    fn like_one(
        &mut self,
        value: Expression,
        mut pattern: Expr,
        mut escape: Option<Expr>,
        (ignores_case, negated): (bool, bool),
    ) -> Result<Expression> {
        while let Expr::Nested(inner) = pattern {
            pattern = *inner;
        }
        // This is how PostgreSQL shows ESCAPE.
        if escape.is_none()
            && let Expr::Function(function) = &mut pattern
            && let [ObjectNamePart::Identifier(name)] = &function.name.0[..]
            && name.value.eq_ignore_ascii_case("like_escape")
            && let ast::FunctionArguments::List(list) = &mut function.args
            && let [_, _] = &list.args[..]
            && let Some(ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(second))) =
                list.args.pop()
            && let Some(ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(first))) =
                list.args.pop()
        {
            (pattern, escape) = (first, Some(second));
        }
        let pattern = self.expression(pattern)?;
        let escape = match escape.map(|escape| self.expression(escape)).transpose()? {
            None => Some('\\'),
            Some(escape) => {
                let text = match escape {
                    Expression::Cast(text, Type::Text, Size::Any) => *text,
                    other => other,
                };
                let Expression::Constant(Value::Text(text)) = text else {
                    return unsupported("ESCAPE with something else than a text");
                };
                let mut characters = text.chars();
                match (characters.next(), characters.next()) {
                    (escape, None) => escape,
                    _ => {
                        let reason = "ESCAPE needs one character, or none";
                        return Err(Error::InvalidQuery(reason.into()));
                    }
                }
            }
        };
        let like = Like {
            escape,
            ignores_case,
        };
        let like = Expression::Like(Box::new(value), Box::new(pattern), like);
        Ok(match negated {
            true => Expression::Not(Box::new(like)),
            false => like,
        })
    }

    /// Compares a value with each pattern in an array.
    fn like_each(
        &mut self,
        value: Expression,
        patterns: Expr,
        (ignores_case, negated): (bool, bool),
    ) -> Result<Vec<Expression>> {
        // Each pattern gets a copy. That must not double anything large, again and again.
        let mut inner = &value;
        while let Expression::Cast(value, ..) = inner {
            inner = value;
        }
        if !matches!(inner, Expression::Column { .. } | Expression::Constant(_)) {
            return unsupported("LIKE ANY for something else than a column");
        }
        let like = Like {
            escape: Some('\\'),
            ignores_case,
        };
        let patterns = self.array(patterns)?.into_iter().map(|pattern| {
            let like = Expression::Like(Box::new(value.clone()), Box::new(pattern), like);
            match negated {
                true => Expression::Not(Box::new(like)),
                false => like,
            }
        });
        Ok(patterns.collect())
    }

    /// Returns the values of an `ARRAY[1, 2]`. It can also be cast, such as to `INT[]`.
    fn array(&mut self, mut array: Expr) -> Result<Vec<Expression>> {
        // The types of the values, the last one first.
        let mut types = Vec::new();
        loop {
            array = match array {
                Expr::Nested(inner) => *inner,
                // '{int,int8}'::regtype[]: the OIDs of types.
                Expr::Cast {
                    kind: ast::CastKind::Cast | ast::CastKind::DoubleColon,
                    ref expr,
                    ref data_type,
                    format: None,
                } if types.is_empty()
                    && let Some(found) = type_oids(expr, data_type) =>
                {
                    let elements = pg::functions::elements_or_null(&found?);
                    let oids = elements.into_iter().flatten().map(|oid| {
                        let oid = oid.parse().expect("written by type_oids");
                        Expression::Constant(Value::Integer(oid))
                    });
                    return Ok(oids.collect());
                }
                Expr::Cast {
                    kind: ast::CastKind::Cast | ast::CastKind::DoubleColon,
                    expr,
                    data_type:
                        ast::DataType::Array(
                            ast::ArrayElemTypeDef::Qualified(to, None)
                            | ast::ArrayElemTypeDef::SquareBracket(to, None),
                        ),
                    format: None,
                } => {
                    types.push(match catalog_type(&to) {
                        Some(CatalogType::Same(to)) => (to, Size::Any),
                        _ => cast_type(&to)?,
                    });
                    *expr
                }
                // An array as PostgreSQL writes it: '{a,b}'::text[].
                Expr::Value(ast::ValueWithSpan {
                    value: ast::Value::SingleQuotedString(text),
                    ..
                }) if !types.is_empty() => {
                    let elements = pg::functions::elements_or_null(&Value::Text(text));
                    let values = elements.into_iter().map(|element| {
                        let value = Expression::Constant(element.map_or(Value::Null, Value::Text));
                        let types = types.iter().rev();
                        types.fold(value, |value, (to, size)| {
                            Expression::Cast(Box::new(value), *to, *size)
                        })
                    });
                    return Ok(values.collect());
                }
                Expr::Array(ast::Array { elem, named: true }) => {
                    let values = elem.into_iter().map(|value| {
                        let value = self.expression(value)?;
                        let types = types.iter().rev();
                        Ok(types.fold(value, |value, (to, size)| {
                            Expression::Cast(Box::new(value), *to, *size)
                        }))
                    });
                    return values.collect();
                }
                _ => return unsupported("ANY or ALL with something else than ARRAY[...]"),
            }
        }
    }

    /// `sign` is put before a number.
    fn value(&mut self, value: ast::Value, sign: &str) -> Result<Expression> {
        let constant = match value {
            ast::Value::Null => Value::Null,
            ast::Value::Boolean(value) => Value::Boolean(value),
            ast::Value::SingleQuotedString(text) => Value::Text(text),
            ast::Value::HexStringLiteral(digits) => Value::Blob(decode_hex(&digits)?),
            ast::Value::Number(digits, false) => number(&format!("{sign}{digits}"))?,
            ast::Value::Placeholder(name) => return self.parameter(&name),
            other => return unsupported(other),
        };
        Ok(Expression::Constant(constant))
    }

    /// Either all parameters are `?`, or all have a number, such as `?1` or `$1`.
    fn parameter(&mut self, name: &str) -> Result<Expression> {
        let is_numbered = name != "?";
        if *self.numbered.get_or_insert(is_numbered) != is_numbered {
            let reason = "either all parameters or none must have a number";
            return Err(Error::Syntax(reason.into()));
        }
        let number = if is_numbered {
            // More could not be passed anyway, and would need a lot of memory.
            let number = name[1..].parse().ok().filter(|n| (1..=65_535).contains(n));
            number.ok_or_else(|| Error::Syntax(format!("invalid parameter {name}")))?
        } else {
            self.parameters + 1
        };
        self.parameters = self.parameters.max(number);
        Ok(Expression::Parameter(number - 1))
    }
}

fn combine(left: Expression, op: ast::BinaryOperator, right: Expression) -> Result<Expression> {
    use ast::BinaryOperator as Op;

    let compare = |op, left, right| Expression::Compare(op, Box::new(left), Box::new(right));
    let arithmetic = |op, left, right| Expression::Arithmetic(op, Box::new(left), Box::new(right));
    Ok(match op {
        Op::And => match left {
            Expression::And(mut all) => {
                all.push(right);
                Expression::And(all)
            }
            left => Expression::And(vec![left, right]),
        },
        Op::Or => match left {
            Expression::Or(mut all) => {
                all.push(right);
                Expression::Or(all)
            }
            left => Expression::Or(vec![left, right]),
        },
        Op::Eq => compare(Comparison::Equal, left, right),
        Op::PGRegexMatch | Op::PGRegexNotMatch | Op::PGRegexIMatch | Op::PGRegexNotIMatch => {
            let negated = matches!(op, Op::PGRegexNotMatch | Op::PGRegexNotIMatch);
            let ignores_case = matches!(op, Op::PGRegexIMatch | Op::PGRegexNotIMatch);
            Expression::Pg(
                PgFunction::Match {
                    negated,
                    ignores_case,
                },
                vec![left, right],
            )
        }
        Op::NotEq => compare(Comparison::NotEqual, left, right),
        Op::Lt => compare(Comparison::Less, left, right),
        Op::LtEq => compare(Comparison::LessOrEqual, left, right),
        Op::Gt => compare(Comparison::Greater, left, right),
        Op::GtEq => compare(Comparison::GreaterOrEqual, left, right),
        Op::Plus => arithmetic(Arithmetic::Add, left, right),
        Op::Minus => arithmetic(Arithmetic::Subtract, left, right),
        Op::Multiply => arithmetic(Arithmetic::Multiply, left, right),
        Op::Divide => arithmetic(Arithmetic::Divide, left, right),
        Op::Modulo => arithmetic(Arithmetic::Remainder, left, right),
        Op::BitwiseAnd => arithmetic(Arithmetic::BitAnd, left, right),
        Op::BitwiseOr => arithmetic(Arithmetic::BitOr, left, right),
        Op::StringConcat => match left {
            Expression::Text(TextFunction::Join, mut all) => {
                all.push(right);
                Expression::Text(TextFunction::Join, all)
            }
            left => Expression::Text(TextFunction::Join, vec![left, right]),
        },
        Op::Arrow => Expression::Member(Box::new(left), Box::new(right)),
        Op::LongArrow => Expression::MemberText(Box::new(left), Box::new(right)),
        Op::AtAt => Expression::Search(SearchFunction::Matches, vec![left, right]),
        other => return unsupported(format!("operator {other}")),
    })
}

/// Returns what a cast to this type does, if it is one of full-text search.
fn search_cast(data_type: &ast::DataType) -> Option<SearchFunction> {
    match data_type.to_string().to_ascii_lowercase().as_str() {
        "tsvector" => Some(SearchFunction::ReadVector),
        "tsquery" => Some(SearchFunction::ReadQuery),
        _ => None,
    }
}

/// Returns the name of a text search configuration, if the expression is one: `'english'` or
/// `'english'::regconfig`. Also whether the cast says so.
fn search_config_name(expression: &Expr) -> Option<(&str, bool)> {
    match expression {
        Expr::Nested(inner) => search_config_name(inner),
        Expr::Cast {
            expr, data_type, ..
        } if data_type.to_string().eq_ignore_ascii_case("regconfig") => {
            Some((search_config_name(expr)?.0, true))
        }
        Expr::Value(ast::ValueWithSpan {
            value: ast::Value::SingleQuotedString(name),
            ..
        }) => Some((name, false)),
        _ => None,
    }
}

/// Returns whether the first argument of `ts_headline` is its configuration, and not its
/// document.
fn is_search_config(expression: &Expr) -> bool {
    match search_config_name(expression) {
        Some((name, is_cast)) => is_cast || crate::search::Config::named(name).is_some(),
        None => false,
    }
}

/// Returns whether an expression is certainly a `tsquery`.
fn is_search_query(expression: &Expr) -> bool {
    search_value(expression).is_some_and(SearchFunction::is_query)
}

/// Returns what makes the `tsvector` or `tsquery` that an expression is, if it is one.
fn search_value(expression: &Expr) -> Option<SearchFunction> {
    let found = match expression {
        Expr::Nested(inner) => return search_value(inner),
        Expr::Cast { data_type, .. } => search_cast(data_type)?,
        Expr::Function(function) => {
            let name = function.name.to_string().to_ascii_lowercase();
            let name = name.strip_prefix("pg_catalog.").unwrap_or(&name);
            SearchFunction::named(name)?
        }
        _ => return None,
    };
    (found.is_vector() || found.is_query()).then_some(found)
}

fn search_config(expression: &Expr) -> Result<crate::search::Config> {
    let Some((name, _)) = search_config_name(expression) else {
        return unsupported("a text search configuration that is not written as a text");
    };
    let found = crate::search::Config::named(name);
    found.ok_or_else(|| {
        let reason =
            format!("the text search configuration {name:?}, there are simple and english");
        Error::Unsupported(reason)
    })
}

fn size_function(name: &str) -> Option<SizeFunction> {
    let name = name.strip_prefix("pg_catalog.").unwrap_or(name);
    Some(match name {
        "pg_database_size" => SizeFunction::Database,
        "pg_table_size" => SizeFunction::Table,
        "pg_indexes_size" => SizeFunction::Indexes,
        "pg_relation_size" => SizeFunction::Relation,
        "pg_total_relation_size" => SizeFunction::TotalRelation,
        _ => return None,
    })
}

fn text_function(name: &str) -> Option<TextFunction> {
    Some(match name {
        "concat" => TextFunction::Concat,
        "concat_ws" => TextFunction::ConcatWithSeparator,
        "lower" => TextFunction::Lower,
        "upper" => TextFunction::Upper,
        "length" | "char_length" | "character_length" => TextFunction::Length,
        "octet_length" => TextFunction::OctetLength,
        "substr" | "substring" => TextFunction::Substring,
        "btrim" => TextFunction::Trim(Side::Both),
        "ltrim" => TextFunction::Trim(Side::Start),
        "rtrim" => TextFunction::Trim(Side::End),
        "replace" => TextFunction::Replace,
        "left" => TextFunction::Left,
        "right" => TextFunction::Right,
        "strpos" => TextFunction::Position,
        "starts_with" => TextFunction::StartsWith,
        "md5" => TextFunction::Md5,
        "split_part" => TextFunction::SplitPart,
        "lpad" => TextFunction::Pad(Side::Start),
        "rpad" => TextFunction::Pad(Side::End),
        "initcap" => TextFunction::InitCap,
        "reverse" => TextFunction::Reverse,
        "repeat" => TextFunction::Repeat,
        _ => return None,
    })
}

/// Returns whether an operator for LIKE ignores case, and whether it is negated.
fn like_operator(op: &ast::BinaryOperator) -> Result<(bool, bool)> {
    use ast::BinaryOperator as Op;
    Ok(match op {
        Op::PGLikeMatch => (false, false),
        Op::PGNotLikeMatch => (false, true),
        Op::PGILikeMatch => (true, false),
        Op::PGNotILikeMatch => (true, true),
        other => return unsupported(format!("operator {other} with ANY or ALL")),
    })
}

/// Returns a query for all rows of another one.
fn all_of_query(query: usize) -> Select {
    Select {
        items: vec![SelectItem::All],
        from: vec![FromTable {
            table: TableReference {
                name: String::new(),
                alias: None,
            },
            query: Some(query),
            is_left: false,
            on: None,
            using: Vec::new(),
        }],
        ..Select::default()
    }
}

impl Subquery {
    fn new(select: Select, wanted: Wanted) -> Self {
        Self {
            select,
            combined: Vec::new(),
            wanted,
            parent: None,
            name: String::new(),
            columns: Vec::new(),
            is_view: false,
            is_lateral: false,
        }
    }
}

/// Returns the main part of a query that has nothing else. The queries of WITH are put
/// where their names are used.
fn query_body(mut query: ast::Query) -> Result<ast::SetExpr> {
    if let Some(with) = query.with.take() {
        inline_with(with, &mut query.body)?;
    }
    let body = std::mem::replace(&mut *query.body, no_body());
    check_rest(&query, &EMPTY.query, "query")?;
    Ok(body)
}

/// Puts the queries of `WITH a AS (...)` where `a` is in FROM, also in the later ones, as
/// if they were written there.
fn inline_with(with: ast::With, body: &mut ast::SetExpr) -> Result<()> {
    use ast::{VisitMut, VisitorMut};
    use std::ops::ControlFlow;

    struct Inline<'a>(&'a ast::Cte);

    impl VisitorMut for Inline<'_> {
        type Break = ();

        fn post_visit_table_factor(
            &mut self,
            factor: &mut ast::TableFactor,
        ) -> ControlFlow<Self::Break> {
            let ast::TableFactor::Table {
                name,
                alias,
                args: None,
                ..
            } = factor
            else {
                return ControlFlow::Continue(());
            };
            let wanted = &self.0.alias.name;
            let is_it = match name.0.as_slice() {
                [ObjectNamePart::Identifier(name)] => {
                    match (name.quote_style, wanted.quote_style) {
                        (None, None) => name.value.eq_ignore_ascii_case(&wanted.value),
                        _ => name.value == wanted.value,
                    }
                }
                _ => false,
            };
            if !is_it {
                return ControlFlow::Continue(());
            }
            let alias = match alias.take() {
                Some(alias) if alias.columns.is_empty() => ast::TableAlias {
                    columns: self.0.alias.columns.clone(),
                    ..alias
                },
                Some(alias) => alias,
                None => self.0.alias.clone(),
            };
            *factor = ast::TableFactor::Derived {
                lateral: false,
                subquery: self.0.query.clone(),
                alias: Some(alias),
                sample: None,
            };
            ControlFlow::Continue(())
        }
    }

    if with.recursive {
        return unsupported("WITH RECURSIVE");
    }
    let mut tables = with.cte_tables;
    for position in 0..tables.len() {
        if tables[position].materialized.is_some() || tables[position].from.is_some() {
            return unsupported("this kind of WITH");
        }
        let (before, after) = tables.split_at_mut(position + 1);
        let cte = &before[position];
        for later in after {
            let _ = later.query.visit(&mut Inline(cte));
        }
        let _ = body.visit(&mut Inline(cte));
    }
    Ok(())
}

/// Returns the only table of a statement that cannot have several.
fn single_table(mut from: Vec<ast::TableWithJoins>) -> Result<Option<TableReference>> {
    let table = from.pop();
    if !from.is_empty() {
        return unsupported("JOIN in this statement");
    }
    table.map(without_joins).transpose()
}

fn without_joins(table: ast::TableWithJoins) -> Result<TableReference> {
    if !table.joins.is_empty() {
        return unsupported("JOIN in this statement");
    }
    table_reference(table.relation)
}

fn table_reference(mut relation: ast::TableFactor) -> Result<TableReference> {
    let ast::TableFactor::Table {
        name, alias, args, ..
    } = &mut relation
    else {
        return unsupported("FROM with something else than a table");
    };
    let name = std::mem::replace(name, no_name());
    let alias = alias.take();
    // A function of the catalog without arguments, such as `pg_get_keywords()`, is read like
    // one of its tables.
    let is_function =
        matches!(args, Some(found) if found.args.is_empty() && found.settings.is_none());
    if is_function {
        *args = None;
    }
    check_rest(&relation, &EMPTY.from, "FROM")?;
    if let Some(alias) = &alias
        && (!alias.columns.is_empty() || alias.at.is_some())
    {
        return unsupported(alias);
    }
    let (name, shown) = catalog_table_name(name)?;
    if is_function && pg::catalog::table_name(&name).is_none() {
        return unsupported(format!("function {name} in FROM"));
    }
    Ok(TableReference {
        name,
        alias: alias.map(|alias| alias.name.value).or(shown),
    })
}

/// Whether this is `current_schemas(...)`, the only function here that returns an array of texts.
fn is_schemas(array: &Expr) -> bool {
    match array {
        Expr::Nested(inner) => is_schemas(inner),
        Expr::Function(function) => {
            let name = function.name.to_string().to_ascii_lowercase();
            name.strip_prefix("pg_catalog.").unwrap_or(&name) == "current_schemas"
        }
        _ => false,
    }
}

/// Returns `(1,a), (2,b)` for the elements of an array, as rows with the columns `x` and `n`.
/// JDBC reads the columns of an index with it.
const EXPAND: &str = "information_schema._pg_expandarray";

/// The function for `.x` or `.n` after something from `EXPAND`.
fn expanded_field(access: &[ast::AccessExpr]) -> Option<PgFunction> {
    let [ast::AccessExpr::Dot(Expr::Identifier(name))] = access else {
        return None;
    };
    match name.value.to_ascii_lowercase().as_str() {
        "x" => Some(PgFunction::ExpandedElement),
        "n" => Some(PgFunction::ExpandedPosition),
        _ => None,
    }
}

/// Moves `unnest(array)` and `generate_subscripts(array, 1)` in the items of a SELECT to
/// FROM, as one `unnest` of all of their arrays next to each other, which is what PostgreSQL
/// does with them. Each one is a whole item.
/// Finds the calls of set-returning functions in an item, also in a calculation such as
/// `generate_subscripts(a, 1) + 1`, but not in subqueries or other functions.
fn set_function_calls<'e>(value: &'e mut Expr, found: &mut Vec<&'e mut Expr>) {
    match value {
        Expr::Function(function) => {
            let name = function.name.to_string().to_ascii_lowercase();
            let name = name.strip_prefix("pg_catalog.").unwrap_or(&name);
            if matches!(name, "unnest" | "generate_subscripts" | EXPAND) {
                found.push(value);
            }
        }
        Expr::CompoundFieldAccess { root, .. } => set_function_calls(root, found),
        Expr::BinaryOp { left, right, .. } => {
            set_function_calls(left, found);
            set_function_calls(right, found);
        }
        Expr::UnaryOp { expr, .. } | Expr::Nested(expr) | Expr::Cast { expr, .. } => {
            set_function_calls(expr, found);
        }
        _ => {}
    }
}

fn set_functions_in_items(items: &mut [ast::SelectItem]) -> Result<Option<ast::TableWithJoins>> {
    use ast::{FunctionArg, FunctionArgExpr, FunctionArguments};

    const NAME: &str = "visaldb_set";
    let mut arrays: Vec<Expr> = Vec::new();
    let mut found = Vec::new();
    for item in items.iter_mut() {
        let (ast::SelectItem::UnnamedExpr(value)
        | ast::SelectItem::ExprWithAlias { expr: value, .. }) = item
        else {
            continue;
        };
        set_function_calls(value, &mut found);
    }
    for value in found {
        let Expr::Function(function) = value else {
            continue;
        };
        let name = function.name.to_string().to_ascii_lowercase();
        let name = name.strip_prefix("pg_catalog.").unwrap_or(&name);
        let is_subscripts = match name {
            "unnest" | EXPAND => false,
            "generate_subscripts" => true,
            _ => continue,
        };
        let is_expanded = name == EXPAND;
        let FunctionArguments::List(list) = &function.args else {
            continue;
        };
        let arguments: Vec<_> = list
            .args
            .iter()
            .map(|argument| match argument {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(value)) => Some(value.clone()),
                _ => None,
            })
            .collect();
        let array = match (is_subscripts, arguments.as_slice()) {
            (false, [Some(array)]) => array.clone(),
            (true, [Some(array), Some(dimension)]) if integer_literal(dimension) == Some(1) => {
                array.clone()
            }
            _ => return unsupported(format!("this use of {name}")),
        };
        let column = format!("e{}", arrays.len());
        let sql = match is_subscripts {
            // Counted from where its own array starts, which is 0 for a vector such as
            // `indkey`, up to its length.
            true => format!(
                "CASE WHEN {NAME}.n <= COALESCE(array_length({NAME}.{column}_array, 1), 0) \
                 THEN {NAME}.n - 1 + array_lower({NAME}.{column}_array, 1) END"
            ),
            false if is_expanded => format!(
                "CASE WHEN {NAME}.n <= COALESCE(array_length({NAME}.{column}_array, 1), 0) \
                 THEN concat('(', {NAME}.{column}, ',', {NAME}.n, ')') END"
            ),
            false => format!("{NAME}.{column}"),
        };
        let mut template = template_query(&format!("SELECT {sql}"))?;
        let ast::SetExpr::Select(select) = &mut *template.body else {
            unreachable!("it is a SELECT");
        };
        let ast::SelectItem::UnnamedExpr(mut replacement) = select.projection.remove(0) else {
            unreachable!("it has no alias");
        };
        if is_subscripts || is_expanded {
            // The array itself, which the CASE reads.
            fill_array_name(&mut replacement, &column, &array);
        }
        *value = replacement;
        arrays.push(array);
    }
    if arrays.is_empty() {
        return Ok(None);
    }
    let slots = (0..arrays.len()).map(|position| format!("visaldb_slot_{position}"));
    let columns = (0..arrays.len()).map(|position| format!("e{position}"));
    let sql = format!(
        "SELECT 1 FROM unnest({}) WITH ORDINALITY AS {NAME}({}, n)",
        slots.collect::<Vec<_>>().join(", "),
        columns.collect::<Vec<_>>().join(", ")
    );
    let mut template = template_query(&sql)?;
    let ast::SetExpr::Select(select) = &mut *template.body else {
        unreachable!("it is a SELECT");
    };
    let mut table = select.from.remove(0);
    if let ast::TableFactor::Table {
        args: Some(arguments),
        ..
    } = &mut table.relation
    {
        for argument in &mut arguments.args {
            if let FunctionArg::Unnamed(FunctionArgExpr::Expr(value)) = argument {
                fill(value, &arrays);
            }
        }
    }
    Ok(Some(table))
}

/// Puts `array` where `generate_subscripts` reads `visaldb_set.e0_array` and the like.
fn fill_array_name(expression: &mut Expr, column: &str, array: &Expr) {
    let wanted = format!("{column}_array");
    match expression {
        Expr::CompoundIdentifier(names)
            if names.last().is_some_and(|name| name.value == wanted) =>
        {
            *expression = Expr::Nested(Box::new(array.clone()));
        }
        Expr::Case { conditions, .. } => {
            for when in conditions {
                fill_array_name(&mut when.condition, column, array);
                fill_array_name(&mut when.result, column, array);
            }
        }
        Expr::BinaryOp { left, right, .. } => {
            fill_array_name(left, column, array);
            fill_array_name(right, column, array);
        }
        Expr::Nested(inner) => fill_array_name(inner, column, array),
        Expr::Function(function) => {
            if let ast::FunctionArguments::List(list) = &mut function.args {
                for argument in &mut list.args {
                    if let ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(value)) = argument {
                        fill_array_name(value, column, array);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Makes a function in FROM that returns rows a query in FROM, such as
/// `generate_series(1, 3) AS s` and `pg_partition_ancestors(oid) WITH ORDINALITY AS a(relid, depth)`.
/// Returns others as they are.
fn set_function(relation: ast::TableFactor) -> Result<ast::TableFactor> {
    use ast::{FunctionArg, FunctionArgExpr};

    let ast::TableFactor::Table {
        name,
        alias,
        args: Some(arguments),
        with_ordinality,
        ..
    } = &relation
    else {
        return Ok(relation);
    };
    let function = match name.0.as_slice() {
        [ObjectNamePart::Identifier(name)] => name,
        [
            ObjectNamePart::Identifier(schema),
            ObjectNamePart::Identifier(name),
        ] if schema.value.eq_ignore_ascii_case("pg_catalog") => name,
        _ => return Ok(relation),
    };
    let function = function.value.to_ascii_lowercase();
    if !["generate_series", "pg_partition_ancestors", "unnest"].contains(&function.as_str())
        || arguments.args.is_empty()
    {
        return Ok(relation);
    }
    if arguments.settings.is_some() || alias.as_ref().is_some_and(|alias| alias.at.is_some()) {
        return unsupported(format!("this use of {function}"));
    }
    let mut values = Vec::new();
    for argument in &arguments.args {
        let FunctionArg::Unnamed(FunctionArgExpr::Expr(value)) = argument else {
            return unsupported(format!("this argument of {function}"));
        };
        values.push(value);
    }
    // As in PostgreSQL, a function with one column and an alias without names of columns
    // names its column like the alias.
    let mut names = alias
        .iter()
        .flat_map(|alias| &alias.columns)
        .map(|each| each.name.value.clone());
    let only_name = alias
        .as_ref()
        .filter(|alias| alias.columns.is_empty())
        .map(|alias| alias.name.value.clone());
    let mut name_or = |default: &str| {
        names
            .next()
            .or_else(|| only_name.clone())
            .unwrap_or_else(|| default.to_owned())
    };
    let mut columns = vec![quoted(&name_or(&function))];
    if function == "unnest" {
        for _ in 1..values.len() {
            columns.push(quoted(&name_or(&function)));
        }
    }
    let column = columns[0].clone();
    let ordinality = quoted(&name_or("ordinality"));
    let query = match (function.as_str(), values.as_slice()) {
        ("pg_partition_ancestors", [_]) => {
            let ordinality = match with_ordinality {
                true => format!(", 1 AS {ordinality}"),
                false => String::new(),
            };
            format!("SELECT visaldb_slot_0 AS {column}{ordinality}")
        }
        // The elements of arrays of the catalog, which are texts such as `{a,b}`, next to each
        // other. A shorter one has NULL after its end.
        ("unnest", arrays) => {
            // It is a text here, and no array.
            if arrays.iter().any(|array| search_value(array).is_some()) {
                return unsupported("unnest of a tsvector");
            }
            let end = pg::functions::SERIES_END as i32;
            let table = pg::catalog::series_name(0, end, 1);
            let table = table.strip_prefix("pg_catalog.").unwrap_or(&table);
            let ordinality = match with_ordinality {
                true => format!(", generate_series AS {ordinality}"),
                false => String::new(),
            };
            let elements = arrays.iter().zip(&columns).enumerate();
            let elements = elements.map(|(position, (array, column))| {
                let mut array = *array;
                while let Expr::Nested(inner) = array {
                    array = inner;
                }
                let element = match is_number_array(array) {
                    true => "visaldb_number_element",
                    false => "visaldb_element",
                };
                let element =
                    format!("pg_catalog.{element}(visaldb_slot_{position}, generate_series)");
                // The elements of `$1::integer[]` are numbers.
                match array {
                    Expr::Cast {
                        data_type:
                            ast::DataType::Array(
                                ast::ArrayElemTypeDef::Qualified(to, None)
                                | ast::ArrayElemTypeDef::SquareBracket(to, None),
                            ),
                        ..
                    } if cast_type(to).is_ok() => format!("CAST({element} AS {to}) AS {column}"),
                    _ => format!("{element} AS {column}"),
                }
            });
            let bounds = (0..arrays.len()).map(|position| {
                format!(
                    "generate_series <= pg_catalog.visaldb_series_bound(\
                     COALESCE(pg_catalog.array_length(visaldb_slot_{position}, 1), 0))"
                )
            });
            format!(
                "SELECT {}{ordinality} FROM pg_catalog.{} WHERE generate_series >= 1 AND ({})",
                elements.collect::<Vec<_>>().join(", "),
                quoted(table),
                bounds.collect::<Vec<_>>().join(" OR ")
            )
        }
        ("generate_series", [first, last, step @ ..]) if step.len() <= 1 => {
            let numbers = [Some(*first), Some(*last), step.first().copied()];
            let numbers = numbers.map(|value| value.map_or(Some(1), integer_literal));
            match numbers {
                [Some(first), Some(last), Some(step)] if step != 0 => {
                    let count = (i64::from(last) - i64::from(first)) / i64::from(step) + 1;
                    if count > pg::catalog::MAX_SERIES {
                        return unsupported(format!(
                            "generate_series with more than {} numbers",
                            pg::catalog::MAX_SERIES
                        ));
                    }
                    let ordinality = match with_ordinality {
                        true => {
                            format!(", (generate_series - {first}) / {step} + 1 AS {ordinality}")
                        }
                        false => String::new(),
                    };
                    let table = pg::catalog::series_name(first, last, step);
                    let table = table.strip_prefix("pg_catalog.").unwrap_or(&table);
                    format!(
                        "SELECT generate_series AS {column}{ordinality} FROM pg_catalog.{}",
                        quoted(table)
                    )
                }
                // The bounds are only known while the query runs. They read the numbers that
                // can be read like this.
                [_, _, Some(1)] => {
                    let end = pg::functions::SERIES_END as i32;
                    let table = pg::catalog::series_name(0, end, 1);
                    let table = table.strip_prefix("pg_catalog.").unwrap_or(&table);
                    let ordinality = match with_ordinality {
                        true => format!(", generate_series - visaldb_slot_0 + 1 AS {ordinality}"),
                        false => String::new(),
                    };
                    format!(
                        "SELECT generate_series AS {column}{ordinality} FROM pg_catalog.{} \
                         WHERE generate_series >= pg_catalog.visaldb_series_bound(visaldb_slot_0) \
                         AND generate_series <= pg_catalog.visaldb_series_bound(visaldb_slot_1)",
                        quoted(table)
                    )
                }
                _ => return unsupported("generate_series with these arguments"),
            }
        }
        _ => return unsupported(format!("{function} with these arguments")),
    };
    let alias = alias
        .as_ref()
        .map_or(function.clone(), |alias| alias.name.value.clone());
    let wrapped = format!("SELECT 1 FROM ({query}) AS {}", quoted(&alias));
    let mut query = template_query(&wrapped)?;
    let ast::SetExpr::Select(select) = &mut *query.body else {
        unreachable!("it is a SELECT");
    };
    let mut relation = select.from.remove(0).relation;
    if let ast::TableFactor::Derived { subquery, .. } = &mut relation {
        let values: Vec<Expr> = values.into_iter().cloned().collect();
        fill_query(subquery, &values);
    }
    Ok(relation)
}

/// Puts the expressions of the statement where a query that this writes has
/// `visaldb_slot_0` and so on. They are not written as text and read again: what is read
/// has some operators changed already, such as `||`.
fn fill_query(query: &mut ast::Query, slots: &[Expr]) {
    let ast::SetExpr::Select(select) = &mut *query.body else {
        return;
    };
    for item in &mut select.projection {
        if let ast::SelectItem::UnnamedExpr(value)
        | ast::SelectItem::ExprWithAlias { expr: value, .. } = item
        {
            fill(value, slots);
        }
    }
    if let Some(filter) = &mut select.selection {
        fill(filter, slots);
    }
}

/// Like `fill_query`, for the kinds of expressions that those queries have.
fn fill(expression: &mut Expr, slots: &[Expr]) {
    use ast::{FunctionArg, FunctionArgExpr, FunctionArguments};

    match expression {
        Expr::Identifier(name) => {
            let slot = name.value.strip_prefix("visaldb_slot_");
            if let Some(slot) = slot.and_then(|slot| slot.parse::<usize>().ok()) {
                *expression = Expr::Nested(Box::new(slots[slot].clone()));
            }
        }
        Expr::BinaryOp { left, right, .. } => {
            fill(left, slots);
            fill(right, slots);
        }
        Expr::UnaryOp { expr, .. } | Expr::Nested(expr) | Expr::Cast { expr, .. } => {
            fill(expr, slots);
        }
        Expr::Function(function) => {
            if let FunctionArguments::List(list) = &mut function.args {
                for argument in &mut list.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(value)) = argument {
                        fill(value, slots);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Returns this integer, if it is one in the statement.
fn integer_literal(value: &Expr) -> Option<i32> {
    match value {
        Expr::Value(ast::ValueWithSpan {
            value: ast::Value::Number(number, _),
            ..
        }) => number.parse().ok(),
        Expr::UnaryOp {
            op: ast::UnaryOperator::Minus,
            expr,
        } => integer_literal(expr).and_then(i32::checked_neg),
        Expr::Nested(inner) => integer_literal(inner),
        _ => None,
    }
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Parses a query that this writes for one in the statement.
fn template_query(sql: &str) -> Result<Box<ast::Query>> {
    use ast::{VisitMut, VisitorMut};
    use std::ops::ControlFlow;

    /// Takes away where each SELECT is, which is in this text and not in the statement.
    struct Placeless;

    impl VisitorMut for Placeless {
        type Break = ();

        fn pre_visit_query(&mut self, query: &mut ast::Query) -> ControlFlow<Self::Break> {
            if let ast::SetExpr::Select(select) = &mut *query.body {
                select.select_token = ast::helpers::attached_token::AttachedToken::empty();
            }
            ControlFlow::Continue(())
        }
    }

    let statements = parse_tokens(tokenize(sql)?)?;
    match statements.into_iter().next() {
        Some(ast::Statement::Query(mut query)) => {
            let _ = query.visit(&mut Placeless);
            Ok(query)
        }
        _ => Err(Error::Syntax(format!("{sql} is not a query"))),
    }
}

/// Like `table_name`, but also for the tables of the catalog, such as `pg_catalog.pg_class`.
/// Those keep their schema in the name, and are called without it in the query.
fn catalog_table_name(name: ObjectName) -> Result<(String, Option<String>)> {
    if let [
        ObjectNamePart::Identifier(schema),
        ObjectNamePart::Identifier(table),
    ] = name.0.as_slice()
        && schema.value.eq_ignore_ascii_case("pg_catalog")
    {
        return Ok((
            format!("pg_catalog.{}", table.value),
            Some(table.value.clone()),
        ));
    }
    if let [
        ObjectNamePart::Identifier(schema),
        ObjectNamePart::Identifier(table),
    ] = name.0.as_slice()
        && schema.value.eq_ignore_ascii_case("information_schema")
    {
        let full = format!("information_schema.{}", table.value.to_ascii_lowercase());
        if pg::catalog::table_name(&full).is_some() {
            return Ok((full, Some(table.value.clone())));
        }
    }
    Ok((table_name(name)?, None))
}

fn copy_format(
    options: Vec<ast::CopyOption>,
    legacy_options: Vec<ast::CopyLegacyOption>,
) -> Result<Format> {
    use ast::{CopyLegacyCsvOption as Csv, CopyLegacyOption as Legacy, CopyOption as Option};

    // The older form has the same options.
    let mut options = options;
    for option in legacy_options {
        match option {
            Legacy::Delimiter(delimiter) => options.push(Option::Delimiter(delimiter)),
            Legacy::Null(null) => options.push(Option::Null(null)),
            Legacy::Header => options.push(Option::Header(true)),
            Legacy::Csv(all) => {
                options.push(Option::Format(Ident::new("csv")));
                for each in all {
                    options.push(match each {
                        Csv::Header => Option::Header(true),
                        Csv::Quote(quote) => Option::Quote(quote),
                        Csv::Escape(escape) => Option::Escape(escape),
                        other => return unsupported(format!("{other} in COPY")),
                    });
                }
            }
            other => return unsupported(format!("{other} in COPY")),
        }
    }
    let mut is_csv = false;
    let (mut delimiter, mut null, mut quote, mut escape) = (None, None, None, None);
    let mut has_header = false;
    let byte = |name: &str, value: char| match u8::try_from(value) {
        Ok(byte) if byte.is_ascii() && !matches!(byte, b'\n' | b'\r') => Ok(Some(byte)),
        _ => Err(Error::Syntax(format!("{name} of COPY cannot be {value:?}"))),
    };
    for option in options {
        match option {
            Option::Format(name) if name.value.eq_ignore_ascii_case("text") => is_csv = false,
            Option::Format(name) if name.value.eq_ignore_ascii_case("csv") => is_csv = true,
            Option::Delimiter(value) => delimiter = byte("DELIMITER", value)?,
            Option::Null(value) => null = Some(value),
            Option::Header(value) => has_header = value,
            Option::Quote(value) => quote = byte("QUOTE", value)?,
            Option::Escape(value) => escape = byte("ESCAPE", value)?,
            Option::Encoding(name)
                if ["utf8", "utf-8"].contains(&name.to_ascii_lowercase().as_str()) => {}
            other => return unsupported(format!("{other} in COPY")),
        }
    }
    if !is_csv && (quote.is_some() || escape.is_some()) {
        return Err(Error::Syntax(
            "QUOTE and ESCAPE of COPY need FORMAT csv".into(),
        ));
    }
    let quote = quote.unwrap_or(b'"');
    let format = Format {
        is_csv,
        delimiter: delimiter.unwrap_or(if is_csv { b',' } else { b'\t' }),
        null: null.unwrap_or_else(|| if is_csv { "" } else { "\\N" }.to_owned()),
        has_header,
        quote,
        escape: escape.unwrap_or(quote),
    };
    // As in PostgreSQL, those that could mean something else.
    let is_bad = match is_csv {
        true => format.delimiter == quote,
        false => {
            let delimiter = format.delimiter;
            delimiter.is_ascii_lowercase()
                || delimiter.is_ascii_digit()
                || matches!(delimiter, b'\\' | b'.')
        }
    };
    if is_bad
        || format
            .null
            .contains(['\n', '\r', char::from(format.delimiter)])
    {
        let reason = "this DELIMITER of COPY can also mean something else";
        return Err(Error::Syntax(reason.into()));
    }
    Ok(format)
}

fn create_index(mut create: ast::CreateIndex) -> Result<CreateIndex> {
    let name = create.name.take();
    let table = std::mem::replace(&mut create.table_name, no_name());
    let unique = std::mem::take(&mut create.unique);
    let if_not_exists = std::mem::take(&mut create.if_not_exists);
    // This is how all our indexes work, and `pg_dump` always writes it.
    create
        .using
        .take_if(|using| *using == ast::IndexType::BTree);
    // A full-text index.
    let using_gin = create.using.take_if(|using| *using == ast::IndexType::GIN);
    check_rest(&create, &EMPTY.create_index, "CREATE INDEX")?;
    Ok(CreateIndex {
        name: name.map(single_name).transpose()?,
        table: table_name(table)?,
        columns: Vec::new(),
        condition: None,
        unique,
        if_not_exists,
        is_full_text: using_gin.is_some(),
    })
}

fn constraint(constraint: ast::TableConstraint) -> Result<Constraint> {
    Ok(match constraint {
        ast::TableConstraint::PrimaryKey(ast::PrimaryKeyConstraint {
            name: _, // We have no use for it, and nothing can refer to it.
            index_name: None,
            index_type: None,
            columns,
            include,
            index_options,
            characteristics: None,
        }) if index_options.is_empty() && include.is_empty() => {
            Constraint::PrimaryKey(index_columns(columns)?)
        }
        ast::TableConstraint::Unique(ast::UniqueConstraint {
            name,
            index_name: None,
            index_type_display: ast::KeyOrIndexDisplay::None,
            index_type: None,
            columns,
            include,
            index_options,
            characteristics: None,
            nulls_distinct: ast::NullsDistinctOption::None,
        }) if index_options.is_empty() && include.is_empty() => Constraint::Unique(Unique {
            name: name.map(|name| name.value),
            columns: index_columns(columns)?,
        }),
        ast::TableConstraint::ForeignKey(key) => Constraint::ForeignKey(foreign_key(key)?),
        _ => return unsupported("this table constraint"),
    })
}

fn foreign_key(key: ast::ForeignKeyConstraint) -> Result<ForeignKeyDefinition> {
    use ast::{ConstraintReferenceMatchKind::Simple, ReferentialAction};

    let ast::ForeignKeyConstraint {
        name,
        index_name: None,
        columns,
        foreign_table,
        referred_columns,
        on_delete,
        on_update,
        match_kind: None | Some(Simple),
        // A deferred one is checked at the end of each statement, like the others. That is
        // stricter than PostgreSQL, which waits until COMMIT, but data never breaks it.
        characteristics:
            None
            | Some(ast::ConstraintCharacteristics {
                deferrable: _,
                initially: _,
                enforced: None | Some(true),
            }),
    } = key
    else {
        return unsupported("this kind of foreign key");
    };
    let names = |names: Vec<ast::Ident>| names.into_iter().map(|name| name.value).collect();
    let action = |action, when| match action {
        // RESTRICT should check before the end of the statement. This can only matter
        // if the same statement also changes the rows that need the changed one.
        None | Some(ReferentialAction::NoAction | ReferentialAction::Restrict) => {
            Ok(OnDelete::NoAction)
        }
        Some(ReferentialAction::Cascade) => Ok(OnDelete::Cascade),
        Some(ReferentialAction::SetNull) => Ok(OnDelete::SetNull),
        Some(ReferentialAction::SetDefault) => unsupported(format!("{when} SET DEFAULT")),
    };
    Ok(ForeignKeyDefinition {
        name: name.map(|name| name.value),
        columns: names(columns),
        parent: table_name(foreign_table)?,
        parent_columns: names(referred_columns),
        on_delete: action(on_delete, "ON DELETE")?,
        on_update: action(on_update, "ON UPDATE")?,
    })
}

/// Returns the columns of a constraint.
fn index_columns(columns: Vec<ast::IndexColumn>) -> Result<Vec<String>> {
    let columns = columns.into_iter().map(ordered_column);
    let names = columns.map(|column| match column? {
        (Expr::Identifier(name), Order::Ascending) => Ok(name.value),
        (_, Order::Ascending) => unsupported("a key with something else than plain columns"),
        (_, Order::Descending) => unsupported("DESC in a constraint"),
    });
    names.collect()
}

/// Returns whether an operator class of an index sorts texts byte by byte, as all indexes do
/// here. PostgreSQL needs them for LIKE when it sorts by language.
fn is_plain_order(class: &ObjectName) -> bool {
    let name = class.0.last().map(ToString::to_string).unwrap_or_default();
    let name = name.to_ascii_lowercase();
    [
        "text_pattern_ops",
        "varchar_pattern_ops",
        "bpchar_pattern_ops",
    ]
    .contains(&name.as_str())
}

fn ordered_column(column: ast::IndexColumn) -> Result<(Expr, Order)> {
    match column {
        ast::IndexColumn {
            column:
                ast::OrderByExpr {
                    expr,
                    options: ast::OrderByOptions { sort, nulls_first },
                    with_fill: None,
                },
            operator_class,
        } if operator_class.as_ref().is_none_or(is_plain_order) => {
            let order = match sort {
                None | Some(ast::OrderBySort::Asc) => Order::Ascending,
                Some(ast::OrderBySort::Desc) => Order::Descending,
                Some(_) => return unsupported("this order of an index"),
            };
            // NULL is the smallest value.
            if nulls_first.is_some_and(|first| first != (order == Order::Ascending)) {
                return unsupported("an index with NULL as the largest value");
            }
            Ok((expr, order))
        }
        _ => unsupported("an index with other options for a column"),
    }
}

/// Like `single_name`, but it can be in the schema `public`, where PostgreSQL has everything
/// that is in no other one. We have no others.
fn table_name(mut name: ObjectName) -> Result<String> {
    if let [ObjectNamePart::Identifier(schema), _] = name.0.as_slice()
        && is_public(schema)
    {
        name.0.remove(0);
    }
    single_name(name)
}

fn is_public(schema: &Ident) -> bool {
    schema.value.eq_ignore_ascii_case("public")
}

fn single_name(name: ObjectName) -> Result<String> {
    match name.0.as_slice() {
        [ObjectNamePart::Identifier(Ident { value, .. })] => Ok(value.clone()),
        _ => unsupported(format!("name {name}")),
    }
}

/// The same as in PostgreSQL.
const MAX_LENGTH: u64 = 10_485_760;

/// Returns the type, and the most characters that a text can have.
/// Returns the type of a column with numbers, if this is how PostgreSQL writes one.
fn serial_type(data_type: &ast::DataType) -> Option<Type> {
    let name = match data_type {
        ast::DataType::Custom(name, arguments) if arguments.is_empty() => name.to_string(),
        _ => return None,
    };
    match name.to_ascii_uppercase().as_str() {
        "SERIAL" => Some(Type::Int32),
        "BIGSERIAL" => Some(Type::Integer),
        "SMALLSERIAL" => Some(Type::Int16),
        _ => None,
    }
}

/// LOCALTIMESTAMP. The local time is UTC.
fn local_now() -> Expression {
    Expression::Cast(Box::new(Expression::Now), Type::Timestamp, Size::Any)
}

/// CURRENT_DATE.
fn today() -> Expression {
    Expression::Cast(Box::new(Expression::Now), Type::Date, Size::Any)
}

/// `'int'::regtype` is the OID of a type, and `'{int,int8}'::regtype[]` those of several, as
/// Drizzle writes them to find the columns of these types. Types do not change, so the OIDs
/// are known here.
fn type_oids(expr: &Expr, data_type: &ast::DataType) -> Option<Result<Value>> {
    let Expr::Value(ast::ValueWithSpan {
        value: ast::Value::SingleQuotedString(text),
        ..
    }) = expr
    else {
        return None;
    };
    let is_regtype = |data_type: &ast::DataType| {
        matches!(data_type, ast::DataType::Custom(name, modifiers) if modifiers.is_empty()
            && matches!(&name.0[..], [.., ObjectNamePart::Identifier(only)] if only.value.eq_ignore_ascii_case("regtype"))
            && name.0.len() <= 2)
    };
    let oid = |name: &str| match pg::types::oid_by_name(name) {
        Some(found) => Ok(found),
        None => Err(Error::InvalidQuery(format!(
            "type \"{name}\" does not exist"
        ))),
    };
    if is_regtype(data_type) {
        return Some(oid(text).map(|found| Value::Integer(found.into())));
    }
    match data_type {
        ast::DataType::Array(
            ast::ArrayElemTypeDef::Qualified(element, None)
            | ast::ArrayElemTypeDef::SquareBracket(element, None),
        ) if is_regtype(element) => {}
        _ => return None,
    }
    let Some(inside) = text
        .trim()
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return Some(Err(Error::InvalidQuery(format!(
            "malformed array literal: \"{text}\""
        ))));
    };
    let names = inside
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let oids: Result<Vec<_>> = names
        .map(|name| oid(name.trim_matches('"')).map(|found| found.to_string()))
        .collect();
    Some(oids.map(|oids| Value::Text(format!("{{{}}}", oids.join(",")))))
}

/// Returns the type in a CAST. PostgreSQL writes `bpchar` for CHAR of any length in dumps.
/// What a cast to a type of the catalog of PostgreSQL is.
enum CatalogType {
    /// `regclass`: from a name to an OID, or the other way.
    Relation,
    /// `regproc`: the name of a function. `regprocedure` also has its arguments.
    Procedure {
        has_arguments: bool,
    },
    Function(PgFunction),
    /// A type that is one of ours here, such as `oid` or `name`.
    Same(Type),
}

fn catalog_type(data_type: &ast::DataType) -> Option<CatalogType> {
    if let ast::DataType::Regclass = data_type {
        return Some(CatalogType::Relation);
    }
    // Arrays are texts, as PostgreSQL writes them, such as `{1,2}`. That is what the catalog
    // has.
    if let ast::DataType::Array(
        ast::ArrayElemTypeDef::Qualified(element, None)
        | ast::ArrayElemTypeDef::SquareBracket(element, None),
    ) = data_type
        && (catalog_type(element).is_some() || cast_type(element).is_ok())
    {
        return Some(CatalogType::Same(Type::Text));
    }
    let name = match data_type {
        ast::DataType::Custom(name, modifiers) if modifiers.is_empty() => name,
        _ => return None,
    };
    let name = match &name.0[..] {
        [ObjectNamePart::Identifier(only)] => only,
        [
            ObjectNamePart::Identifier(schema),
            ObjectNamePart::Identifier(only),
        ] if schema.value.eq_ignore_ascii_case("pg_catalog") => only,
        _ => return None,
    };
    // `"char"` is a type of its own, unlike `char`.
    if name.quote_style == Some('"') && name.value == "char" {
        return Some(CatalogType::Same(Type::Text));
    }
    Some(match name.value.to_ascii_lowercase().as_str() {
        "regclass" => CatalogType::Relation,
        "regproc" => CatalogType::Procedure {
            has_arguments: false,
        },
        "regprocedure" => CatalogType::Procedure {
            has_arguments: true,
        },
        "regtype" => CatalogType::Function(PgFunction::TypeName),
        "regnamespace" => CatalogType::Function(PgFunction::NamespaceName),
        "oid" | "xid" | "regrole" | "int4" => CatalogType::Same(Type::Int32),
        "int2" => CatalogType::Same(Type::Int16),
        "int8" => CatalogType::Same(Type::Integer),
        "bool" => CatalogType::Same(Type::Boolean),
        "name" | "text" | "varchar" | "int2vector" | "oidvector" | "pg_node_tree" => {
            CatalogType::Same(Type::Text)
        }
        _ => return None,
    })
}

fn cast_type(data_type: &ast::DataType) -> Result<(Type, Size)> {
    match data_type {
        ast::DataType::Custom(name, modifiers)
            if modifiers.is_empty() && name.to_string().eq_ignore_ascii_case("bpchar") =>
        {
            Ok((Type::Character, Size::Any))
        }
        other => column_type(other),
    }
}

fn column_type(data_type: &ast::DataType) -> Result<(Type, Size)> {
    use ast::{CharLengthUnits, CharacterLength, DataType, ExactNumberInfo};

    // Reals always have 64 bits.
    let column_type = match data_type {
        DataType::Bool | DataType::Boolean => Type::Boolean,
        DataType::Int(None) | DataType::Integer(None) | DataType::Int4(None) => Type::Int32,
        DataType::BigInt(None) | DataType::Int8(None) => Type::Integer,
        DataType::SmallInt(None) | DataType::Int2(None) => Type::Int16,
        DataType::Real
        | DataType::Float(ExactNumberInfo::None)
        | DataType::Double(ExactNumberInfo::None)
        | DataType::DoublePrecision
        | DataType::Float4
        | DataType::Float8 => Type::Real,
        DataType::Text
        | DataType::Varchar(None)
        | DataType::CharVarying(None)
        | DataType::CharacterVarying(None) => Type::Text,
        // As the SQL standard says.
        DataType::Char(None) | DataType::Character(None) => {
            return Ok((Type::Character, Size::Characters(1)));
        }
        DataType::Char(Some(length))
        | DataType::Character(Some(length))
        | DataType::Varchar(Some(length))
        | DataType::CharVarying(Some(length))
        | DataType::CharacterVarying(Some(length)) => {
            let CharacterLength::IntegerLength {
                length,
                unit: None | Some(CharLengthUnits::Characters),
            } = length
            else {
                return unsupported(format!("type {data_type}"));
            };
            if !(1..=MAX_LENGTH).contains(length) {
                let reason = format!("the length of {data_type} must be from 1 to {MAX_LENGTH}");
                return Err(Error::InvalidTable(reason));
            }
            let column_type = match data_type {
                DataType::Char(_) | DataType::Character(_) => Type::Character,
                _ => Type::Text,
            };
            return Ok((column_type, Size::Characters(*length as u32)));
        }
        DataType::Decimal(digits) | DataType::Numeric(digits) | DataType::Dec(digits) => {
            let (precision, scale) = match *digits {
                // As in PostgreSQL, each number keeps its own digits after the point.
                ExactNumberInfo::None => return Ok((Type::Decimal, Size::Any)),
                ExactNumberInfo::Precision(precision) => (precision, 0),
                ExactNumberInfo::PrecisionAndScale(precision, scale) => (precision, scale),
            };
            if scale < 0 {
                return unsupported(format!("{data_type}, with a negative scale"));
            }
            if !(1..=MAX_DIGITS.into()).contains(&precision)
                || !(0..=precision as i64).contains(&scale)
            {
                let reason = format!(
                    "{data_type} must have from 1 to {MAX_DIGITS} digits, and no more of them \
                     after the point"
                );
                return Err(Error::InvalidTable(reason));
            }
            let (precision, scale) = (precision as u8, scale as u8);
            return Ok((Type::Decimal, Size::Digits { precision, scale }));
        }
        DataType::Blob(None) | DataType::Bytea => Type::Blob,
        // Times have 6 digits after the second, unless the type says fewer.
        DataType::Timestamp(digits @ (None | Some(0..=6)), zone) => {
            let column_type = match zone {
                ast::TimezoneInfo::None | ast::TimezoneInfo::WithoutTimeZone => Type::Timestamp,
                ast::TimezoneInfo::Tz | ast::TimezoneInfo::WithTimeZone => Type::Instant,
            };
            return Ok(match digits {
                Some(digits @ 0..6) => (column_type, Size::Fraction(*digits as u8)),
                _ => (column_type, Size::Any),
            });
        }
        DataType::Date => Type::Date,
        DataType::Uuid => Type::Uuid,
        DataType::JSON => Type::Json,
        DataType::JSONB => Type::Jsonb,
        other => return unsupported(format!("type {other}")),
    };
    Ok((column_type, Size::Any))
}

/// Numbers with a point are decimal numbers here, so that no digit is lost. Only `bind`
/// knows whether they become reals.
fn number(digits: &str) -> Result<Value> {
    if digits.contains('.')
        && !digits.contains(['e', 'E'])
        && let Some(value) = Decimal::parse_exact(digits)
        // A real can be -0.0, but a decimal number cannot.
        && !(value.digits() == 0 && digits.starts_with('-'))
    {
        return Ok(Value::Decimal(value));
    }
    let is_real = digits.contains(['.', 'e', 'E']);
    let value = if is_real {
        let value = digits.parse().ok().filter(|value: &f64| value.is_finite());
        value.map(Value::Real)
    } else {
        // As in PostgreSQL, one that is too large is a decimal number.
        let integer = digits.parse().ok().map(Value::Integer);
        integer.or_else(|| Decimal::parse_exact(digits).map(Value::Decimal))
    };
    value.ok_or_else(|| Error::Syntax(format!("number {digits} is too large")))
}

fn decode_hex(digits: &str) -> Result<Vec<u8>> {
    let pairs = digits.as_bytes().chunks(2).map(|pair| {
        let [high, low] = pair else { return None };
        let digit = |byte: &u8| char::from(*byte).to_digit(16);
        Some((digit(high)? * 16 + digit(low)?) as u8)
    });
    let bytes = pairs.collect::<Option<_>>();
    bytes.ok_or_else(|| Error::Syntax(format!("invalid blob X'{digits}'")))
}

/// Transactions are always serializable, which is more than any level asks for.
fn is_default_mode(mode: &ast::TransactionMode) -> bool {
    use ast::{TransactionAccessMode::ReadWrite, TransactionMode};

    matches!(
        mode,
        TransactionMode::IsolationLevel(_) | TransactionMode::AccessMode(ReadWrite)
    )
}

/// Whether this is `$1` or `$1::int[]`, also in brackets: an array that a client sends.
fn is_array_parameter(mut expression: &Expr) -> bool {
    while let Expr::Nested(inner) = expression {
        expression = inner;
    }
    // The same as where `$1::int[]` becomes an array, so that no other cast gets here.
    if let Expr::Cast {
        kind: ast::CastKind::Cast | ast::CastKind::DoubleColon,
        expr,
        data_type: ast::DataType::Array(_),
        format: None,
    } = expression
    {
        expression = expr;
    }
    matches!(
        expression,
        Expr::Value(ast::ValueWithSpan {
            value: ast::Value::Placeholder(_),
            ..
        })
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(sql: &str) -> String {
        match parse(sql) {
            Ok(parsed) => panic!("{sql} became {:?}", parsed.statement),
            Err(error) => error.to_string(),
        }
    }

    fn filter(condition: &str) -> Expression {
        let Parsed { statement, .. } = parse(&format!("SELECT 1 WHERE {condition}")).unwrap();
        match statement {
            Statement::Select(select) => select.filter.unwrap(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn unknown_parts_are_never_ignored() {
        for sql in [
            "SELECT a FROM t ORDER BY a COLLATE nocase",
            "SELECT a FROM t ORDER BY a USING <",
            "SELECT a FROM t LIMIT 1 BY a",
            "SELECT a FROM t LIMIT ALL BY a",
            "SELECT a FROM t FETCH FIRST 1 ROW ONLY",
            "INSERT INTO t VALUES (1) ORDER BY 1",
            "SELECT a FROM t GROUP BY a WITH ROLLUP",
            "SELECT a FROM t GROUP BY ROLLUP (a)",
            "SELECT a FROM t GROUP BY GROUPING SETS (a)",
            "SELECT count() FROM t",
            "SELECT count(DISTINCT *) FROM t",
            "SELECT count(t.*) FROM t",
            "SELECT count(a, b) FROM t",
            "SELECT sum(*) FROM t",
            "SELECT max(a, b) FROM t",
            "SELECT max(a ORDER BY b LIMIT 1) FROM t",
            "SELECT count(*) FILTER (WHERE a > 1) FROM t",
            "SELECT count(*) OVER () FROM t",
            "SELECT main.count(*) FROM t",
            "SELECT soundex(a) FROM t",
            "SELECT a FROM t RIGHT JOIN u ON t.a = u.a",
            "SELECT a FROM t FULL JOIN u ON t.a = u.a",
            "SELECT a FROM t NATURAL JOIN u",
            "SELECT a FROM t JOIN u USING (a) AS j",
            "SELECT a FROM t JOIN (u JOIN v ON true) USING (a)",
            "SELECT a FROM t LEFT JOIN u",
            "SELECT a FROM main.t",
            "SELECT a FROM t AS x (b)",
            "SELECT a FROM t INDEXED BY i",
            "SELECT a FROM t FOR UPDATE NOWAIT",
            "SELECT a FROM t FOR UPDATE SKIP LOCKED",
            "SELECT a FROM t FOR UPDATE OF t",
            "SELECT main.t.* FROM t",
            "SELECT a FROM t UNION BY NAME SELECT 1",
            "WITH RECURSIVE x AS (SELECT 1) SELECT a FROM x",
            "VALUES (1)",
            "SELECT a WHERE a SIMILAR TO 'x'",
            "SELECT a WHERE a <=> 'x'",
            "SELECT a WHERE a LIKE 'x' ESCAPE b",
            "SELECT TRY_CAST(a AS INT)",
            "SELECT a WHERE a IN t",
            "SELECT a WHERE a = ANY (SELECT 1)",
            "CREATE TABLE t (a INT PRIMARY KEY DEFAULT (SELECT 1))",
            "SELECT CAST(a AS DECIMAL(5, -1))",
            "CREATE TABLE t (a NUMERIC(5, -1))",
            "SELECT COALESCE(DISTINCT a)",
            "SELECT a COLLATE nocase",
            "INSERT OR REPLACE INTO t VALUES (1)",
            "REPLACE INTO t VALUES (1)",
            "INSERT INTO t DEFAULT VALUES",
            "INSERT OR IGNORE INTO t VALUES (1)",
            "INSERT INTO t VALUES (1) ON DUPLICATE KEY UPDATE a = 1",
            "INSERT INTO t VALUES (1) LIMIT 1",
            "INSERT INTO t AS x VALUES (1)",
            "CREATE TEMPORARY TABLE t (a INT)",
            "CREATE TABLE t AS SELECT 1",
            "CREATE TABLE t (a INT) STRICT",
            "CREATE TABLE t (a INT) WITHOUT ROWID",
            "CREATE TABLE t (a INT GENERATED ALWAYS AS (b + 1) STORED)",
            "CREATE TABLE t (a INT GENERATED ALWAYS AS IDENTITY (START WITH 5))",
            "CREATE TABLE t (a INT PRIMARY KEY ON CONFLICT IGNORE)",
            "CREATE TABLE t (a INT CHECK (a > 1) NOT ENFORCED)",
            "CREATE TABLE t (a INT CHECK (a > ?))",
            "ALTER TABLE t ADD CHECK (a > (SELECT 1))",
            "ALTER TABLE t ADD CHECK (a > 1) NOT VALID",
            "SELECT a WHERE a < ANY (ARRAY[1])",
            "SELECT ARRAY[1]",
            "CREATE TABLE t (a INT REFERENCES u (a) ON UPDATE SET DEFAULT)",
            "CREATE TABLE t (a INT UNIQUE DEFERRABLE)",
            "CREATE TABLE t (a INT, FOREIGN KEY (a) REFERENCES u (a) MATCH FULL)",
            "CREATE TABLE t (a INT, FOREIGN KEY (a) REFERENCES u (a) ON DELETE SET DEFAULT)",
            "CREATE TABLE t (a INT, FOREIGN KEY (a) REFERENCES u (a) MATCH FULL)",
            "DROP INDEX i CASCADE",
            "CREATE TABLE t (a INT, PRIMARY KEY (a DESC))",
            "CREATE TABLE t (a TEXT COLLATE nocase)",
            "CREATE TABLE t (a VARCHAR(10 OCTETS))",
            "CREATE TABLE t (a CHAR(10 OCTETS))",
            "CREATE TABLE t (a TIME)",
            "CREATE INDEX i ON t (a) WHERE a > ?",
            "CREATE INDEX i ON t (a) WHERE a IN (SELECT 1)",
            "CREATE INDEX i ON t (a DESC NULLS FIRST)",
            "CREATE INDEX i ON t (a NULLS LAST)",
            "CREATE TABLE t (a INT PRIMARY KEY, b INT, UNIQUE (b DESC))",
            "CREATE INDEX i ON t (a + 1)",
            "DROP VIEW t CASCADE",
            "CREATE VIEW v AS SELECT ?",
            "CREATE TEMP VIEW v AS SELECT 1",
            "SELECT 1 FROM t LEFT JOIN (u JOIN v) ON 1 = 1",
            "DROP TABLE s.t",
            "DROP TEMPORARY TABLE t",
            "EXPLAIN ANALYZE SELECT 1",
            "EXPLAIN INSERT INTO t VALUES (1)",
            "UPDATE t SET (a, b) = (1, 2)",
            "UPDATE t SET t.a = 1",
            "UPDATE t SET a = 1 FROM u",
            "UPDATE t JOIN u ON t.a = u.a SET a = 1",
            "UPDATE OR IGNORE t SET a = 1",
            "UPDATE t SET a = 1 ORDER BY a",
            "UPDATE t SET a = 1 LIMIT 1",
            "DELETE FROM t ORDER BY a",
            "DELETE FROM t LIMIT 1",
            "DELETE FROM t USING u",
            "DELETE FROM t, u",
            "DELETE FROM t JOIN u ON t.a = u.a",
            "DELETE t FROM t",
            "BEGIN IMMEDIATE",
            "BEGIN READ ONLY",
            "START TRANSACTION READ ONLY",
            "COMMIT AND CHAIN",
            "ROLLBACK AND CHAIN",
        ] {
            let error = error(sql);
            let is_rejected = ["not supported", "invalid SQL"]
                .iter()
                .any(|start| error.starts_with(start));
            assert!(is_rejected, "{sql}: {error}");
        }
        assert_eq!(
            error("SELECT soundex(a) FROM t"),
            "not supported: function soundex"
        );
    }

    #[test]
    fn errors_say_what_is_not_supported() {
        for (sql, expected) in [
            ("drop schema t", "DROP SCHEMA"),
            ("SELECT soundex(a)", "function soundex"),
            ("SELECT a <=> 'x'", "operator <=>"),
            (
                "CREATE TABLE t (a INT COLLATE x)",
                "an option of column \"a\"",
            ),
            ("CREATE TABLE t (a TIME)", "type TIME"),
        ] {
            assert_eq!(error(sql), format!("not supported: {expected}"));
        }
    }

    #[test]
    fn invalid_text_is_an_error() {
        for sql in [
            "",
            "SELEC 1",
            "SELECT id FROM t LIMIT 1, 2",
            "SELECT 1; SELECT 2",
            "SELECT 'a",
            "SELECT X'1'",
            "SELECT X'zz'",
            "SELECT 1e999",
            "SELECT 1e999",
            "SELECT ?, ?1",
            "SELECT ?0",
            "SELECT $x",
            "CREATE TABLE t (a INT PRIMARY KEY, b INT PRIMARY KEY)",
            "CREATE TABLE t (a INT PRIMARY KEY, PRIMARY KEY (a))",
        ] {
            error(sql);
        }
    }

    #[test]
    fn operators_bind_as_expected() {
        assert_eq!(
            filter("a = 1 OR b = 2 AND c = 3"),
            filter("a = 1 OR (b = 2 AND c = 3)")
        );
        assert_eq!(filter("NOT a = 1 AND b"), filter("(NOT (a = 1)) AND b"));
        assert_eq!(
            filter("a + 2 * 3 - 4 < 5"),
            filter("((a + (2 * 3)) - 4) < 5")
        );
        assert_eq!(filter("a NOT IN (1, 2)"), filter("NOT (a IN (1, 2))"));
        assert_eq!(filter("a IS NOT NULL"), filter("NOT (a IS NULL)"));
        assert_ne!(filter("1 - 2 - 3 = 0"), filter("1 - (2 - 3) = 0"));
        let smallest = Expression::Constant(Value::Integer(i64::MIN));
        assert_eq!(filter("-9223372036854775808"), smallest);
    }

    #[test]
    fn parameters_are_counted_in_the_order_of_the_text() {
        let sql = "SELECT ?, a FROM t WHERE a BETWEEN ? AND ? OR a IN (?)";
        let numbered = "SELECT ?1, a FROM t WHERE a BETWEEN ?2 AND ?3 OR a IN ($4)";
        let parsed = |sql| match parse(sql).unwrap() {
            Parsed {
                statement: Statement::Select(select),
                parameters,
                ..
            } => (select.filter, parameters),
            other => panic!("{other:?}"),
        };
        assert_eq!(parsed(sql), parsed(numbered));
        assert_eq!(parsed(sql).1, 4);
        assert_eq!(parse("INSERT INTO t VALUES (?2)").unwrap().parameters, 2);

        let limits = |sql| match parse(sql).unwrap() {
            Parsed {
                statement: Statement::Select(select),
                parameters: 2,
                ..
            } => (select.limit.unwrap(), select.offset.unwrap()),
            other => panic!("{other:?}"),
        };
        let parameters = |a, b| (Expression::Parameter(a), Expression::Parameter(b));
        for (sql, expected) in [
            ("SELECT 1 LIMIT ? OFFSET ?", parameters(0, 1)),
            ("SELECT 1 FROM t OFFSET ? LIMIT ?", parameters(1, 0)),
        ] {
            assert_eq!(limits(sql), expected, "{sql}");
        }
    }

    #[test]
    fn long_and_deep_statements_do_not_overflow_the_stack() {
        let rows = vec!["(1, 'a')"; 100_000].join(", ");
        let Parsed { statement, .. } = parse(&format!("INSERT INTO t VALUES {rows}")).unwrap();
        assert!(
            matches!(statement, Statement::Insert(Insert { source: InsertSource::Values(rows), .. }) if rows.len() == 100_000)
        );
        let Expression::Or(all) = filter(&vec!["a = 1"; 900].join(" OR ")) else {
            panic!("expected a list");
        };
        assert_eq!(all.len(), 900);

        for (start, middle, end) in [
            ("1", " + 1", ""),
            ("a", " OR a", ""),
            ("a", " IS NULL", ""),
            ("a", " IN (1, 2) OR a", ""),
            ("a", " IN (1)", ""),
            ("a", " BETWEEN 1 AND 2", ""),
            ("a", " BETWEEN 1 AND 2 + 1", ""),
            ("a", " LIKE a", ""),
            ("a", " = a IS NULL", ""),
            ("a", " COLLATE b", ""),
            ("a", "::int", ""),
            ("a", "[1]", ""),
            ("", "CASE WHEN ", "1"),
            ("", "f(", "1"),
            ("", "(SELECT ", "1"),
            ("", "(", "1"),
            ("", "- ", "1"),
            ("", "NOT ", "a"),
            ("1", " UNION SELECT 1", ""),
        ] {
            for count in [40, 95, 500, 1_900, 20_000] {
                let sql = format!("SELECT {start}{}{end}", middle.repeat(count));
                let _ = parse(&sql); // Only must not crash.
                let expression = &sql["SELECT ".len()..];
                for statement in [
                    format!("UPDATE t SET a = {expression}"),
                    format!("DELETE FROM t WHERE {expression}"),
                    format!("INSERT INTO t VALUES ({expression})"),
                    format!("SELECT a FROM (SELECT {expression})"),
                    format!("CREATE INDEX i ON t ({expression})"),
                    format!("CREATE TABLE t (a INT DEFAULT {expression})"),
                    format!("CREATE TABLE t (a INT CHECK ({expression}))"),
                    format!("CREATE TABLE t (a INT, CHECK ({expression}))"),
                ] {
                    let _ = parse(&statement);
                }
            }
        }
    }
}
