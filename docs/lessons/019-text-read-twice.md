# A part of a statement that is written and read again

Found in December 2026, while psql's `\dp` was made to work. `array(SELECT ...)` and
`generate_series(...)` in FROM became queries that the parser wrote as text, with the parts of
the statement in them, and read again. psql's query failed with "CASE cannot be both BOOLEAN
and TEXT", although every part of it worked alone.

## What went wrong

The parts were put in the text with their `Display`. A part with `a || b` came back as
`a ~* b`, a regular expression that ignores case, whose result is a boolean.

## Why

The parser of the SQLite dialect reads `||` before `+` and `*`, and PostgreSQL after them. So
`parse_tokens` changes the token `||` into `~*`, which has the right precedence, and the
converter knows `~*` as `||`. What the parser returns has `~*` in it already. Its `Display`
writes `~*`, and reading that again makes it a real `~*`, which is now `<=>` before it is
parsed. Nothing fails where the text is written: the error comes later, from a type, or not at
all.

The parser now reads in the PostgreSQL dialect, and `||` stays `||`. The rule stays too: other
rewrites of tokens, such as `?` into a parameter, would come back wrong the same way.

## The rule

**What the parser returned is never written as text to be read again.** A query that the
converter writes has names like `visaldb_slot_0` where the parts of the statement go, and
`fill_query` puts the parts there as syntax trees. Text is fine only for numbers and names
that the converter makes itself.

## Guarded by

`the_sql_that_catalog_queries_use_works`, with `array(SELECT ...)` and the queries of psql in
`cli/tests/clients/psql.json`, among them `\dp`, whose policies are joined with `||`.
