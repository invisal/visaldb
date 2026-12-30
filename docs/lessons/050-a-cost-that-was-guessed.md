# A cost that was guessed

Found in December 2026, when the statements of the last day were added to the server.

## What went wrong

To count the runs of a statement together, the server makes its shape: the text with `?` for
every constant. The plan said that this takes about 1 µs, as it only reads the text into tokens.
It took 8 µs, which is 30% of parsing the same statement, and it was paid again by every
statement that a client had not prepared.

## Impact

**Minor.** It was measured before anyone had it.

- **Who:** nobody. Clients that do not prepare their statements would have paid 8 µs more for
  each one.
- **When:** every statement that is not prepared.
- **Repair:** not needed.
- **Since:** never released.

## Why

The number came from what such work "usually costs", and the design was agreed on it. The
tokenizer of the SQL crate reads one character at a time, keeps the place of each, and makes a
new text for every word: 7 of the 26 µs of a parse. Reading the statement a second time for its
shape doubled that part.

Now the parser gives the shape from the tokens that it has made anyway
(`Connection::prepare_with_shape`), which adds 0.9 µs to a parse.

## The rule

**A cost in a plan is a guess until it is measured, so measure it before building on it.** A
loop around the one function, in a test that is thrown away, takes five minutes.

## Guarded by

Nothing. `a_prepared_statement_has_the_same_shape` in `src/sql/shape.rs` checks that both ways
give the same shape, and not how long they take.
