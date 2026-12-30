# A whole word in LIKE

2026-12-30

## The problem

`LIKE '%number 5000%'` on 100,000 customers took 14.8 ms, of which 5.6 ms is reading the rows.
`ILIKE '%problem 12%'` on 100,000 tickets took 28.3 ms.

After a `%`, the pattern can begin anywhere in the text. `LIKE` jumped to the next place with the
first character of what follows, and compared from there, one character of the pattern at a
time. `ILIKE` did not jump at all: it tried every place.

## What I did

What follows a `%` up to the next `%` or `_` is a word: characters that only stand for
themselves. `find_start` now looks for the whole word, and the comparison goes on after it.

| | How the word is found |
|---|---|
| `LIKE` | The next place with its first character, then `starts_with` |
| `ILIKE`, word and text in ASCII | Each place, with `eq_ignore_ascii_case` on the bytes |
| `ILIKE`, anything else | As before, character by character |

## The numbers

In the engine, without the server:

| | Before | After |
|---|--:|--:|
| `ILIKE '%problem 12%'`, 100,000 tickets | 28,280 µs | 10,500 to 14,500 µs |
| `LIKE '%Problem 12%'`, 100,000 tickets | 10,918 µs | 9,000 to 9,600 µs |
| Search the titles of a team, `ILIKE`, 500 rows | 295 µs | 196 µs |
| `LIKE '%number 5000%'`, 100,000 customers | 14,800 to 15,900 µs | 9,000 to 14,800 µs, mostly 11,000 to 13,000 |

The last one is not steady. The customers are 60 MB, which is more than the processor keeps
close, so most of its time is waiting for memory, and that changes from run to run: reading the
rows alone took 5,600 to 9,200 µs. Of 6 runs after the change, only one was as slow as before.

## Traps

- `str::find` with a word was **slower** than this for short texts, in runs next to each other:
  12.0 ms and not 9.0. It prepares the word first, each time it is called, and a street has 25
  characters.
- `ILIKE` may only compare bytes if the text is ASCII too. The sign for Kelvin, `K`, is not
  ASCII, and is the same as `k` without case.

## When it does not help

A pattern without a `%` before a word, as `'start%'`, which was never slow. And `ILIKE` on a text
that is not ASCII.

## Guarded by

`random_patterns_match_as_defined` in `src/sql/like.rs`, which also counts how often a word of
more than one character is looked for.
