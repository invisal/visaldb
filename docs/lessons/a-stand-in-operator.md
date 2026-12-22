# An operator that stands in for another

Found in December 2026, while testing Drizzle.

## What went wrong

`'ab' = 'a' || 'b'` returned the text `falseb`, where PostgreSQL returns true. Drizzle compares
`pg_get_expr(...) = 'nextval(''' || ... || ''')'` while it reads the catalog, and got a text
where `AND` needed a boolean.

## Why

In the dialect of the parser, `||` comes before `*`. To give it the place it has in
PostgreSQL, `parse_tokens` changed it into another operator, `~*`, and a comment said that one
had the right precedence. It did not: `~*` is at the level of `=`, so `a = b || c` was read as
`(a = b) || c`. The tests had `||` next to `+` and `*`, where `~*` and PostgreSQL agree, but
never next to `=`.

## The rule

**When one thing stands in for another because of a property, test that property at both of
its edges.** For an operator, that is something that should come before it and something that
should come after it. Read the number in the dialect's `prec_value`, not the name of the
operator.

`||` was then `Token::CustomBinaryOperator("||")`, which is one of PostgreSQL's "other"
operators: after `+` and `-`, before `=`, `LIKE` and `BETWEEN`. Since the parser reads in the
PostgreSQL dialect, `||` is its own `StringConcat` again, which that dialect puts at the same
level, and nothing stands in for it.

## Tests

`the_catalog_has_what_drizzle_reads` in `src/sql/tests/frameworks.rs` has `'ab' = 'a' || 'b'`,
`1 + 2 || 'x'` and `'x' || 2 * 3`.
