# Full-text search

Finds the rows whose text has some words, whatever their form: `cats` finds `cat`, and
`running` finds `run`. The SQL is that of PostgreSQL, so its clients, guides and habits work.

This page says what the syntax is, how a text becomes terms, what the index stores, how a
query uses it, and what is not done.

## In short

- **One key for each term of each row.** Not one list of rows for each term, as PostgreSQL,
  Lucene and MySQL have. So two transactions that add rows with the same word write different
  keys, and [never conflict](#why-one-key-for-each-term-and-row).
- **The entries are keys in the same tree as everything else.** So branches, restore to any
  commit, the log and garbage collection needed no change, and nothing runs in the background.
- **The index alone says which rows match**, unless the query has a phrase. Then the rows with
  its terms are read and checked. A test compares random queries with and without the index.
- **What the functions return is what PostgreSQL 17 returns**, for words. See
  [the differences](#different-from-postgresql).

The order of what it is made for: no conflicts, then good results, then speed, then size.

## Syntax

```sql
CREATE INDEX docs_body ON docs USING gin (to_tsvector('english', body));

SELECT id FROM docs
WHERE to_tsvector('english', body) @@ websearch_to_tsquery('english', 'fat cats -dog')
ORDER BY ts_rank(to_tsvector('english', body), websearch_to_tsquery('english', 'fat cats -dog')) DESC
LIMIT 10;

SELECT ts_headline('english', body, to_tsquery('english', 'cat')) FROM docs WHERE id = 1;
```

A function in `FROM` is not there yet, so the query is written each time it is used.

All functions are in [the SQL reference](../sql.md#full-text-search).

## From a text to terms

`src/search`. Three steps, the same for a document and for a query:

1. **Words** (`words.rs`). The text is split where Unicode says words end
   ([UAX #29](https://unicode.org/reports/tr29/)), then also at `_`, `'` and `’`. What has no
   letter and no digit is no word. This works for every script that puts spaces between words.
2. **Lower case**.
3. **The configuration** (`mod.rs`). `simple` stops here. `english` drops the 127 stop words of
   PostgreSQL, such as `the` and `is`, and makes a stem of the rest with the Snowball stemmer
   for English (`stem.rs`): `running` becomes `run`. A word with a digit keeps its form.

A dropped word still counts for positions: in `the fat cat`, `fat` is word 2. A term is at most
255 bytes, a longer word is left out. A position is at most 16,383, and a term keeps 256 of them,
both as in PostgreSQL.

The stemmer is written here, with no library. A test compares it with 5,106 words and their
stems from PostgreSQL 17. All 102,102 words of its dictionary gave the same when it was written.

**The rules have a version**, `RULES` in `src/search/mod.rs`, which every index stores. Terms
in an index were made with the rules of the day it was written, and a query must make the same.
So whoever changes how a text becomes terms, even a little, adds a number, and keeps the old
rules for the indexes that have them. An index with rules that the version does not know is
refused.

## A `tsvector` and a `tsquery` are texts

There are no such types. `to_tsvector` returns a text as PostgreSQL shows it, `'cat':3 'fat':2`,
and `to_tsquery` returns `'fat' & 'cat'`. Arrays work the same way here.

So the binder knows a document only by how it is written: the left side of `@@` and the first
argument of `ts_rank` must be `to_tsvector(...)` or a cast to `tsvector`. A column that stores
the result of `to_tsvector` is not supported yet. The other side of `@@` is a query: one of the
functions, or a text that is read as `::tsquery`.

## What the index stores

`src/relational/search.rs`. A full-text index has an ID as every index has, and these entries for
each row:

| Key | Value |
|---|---|
| ID, term, primary key values | How often the row has the term |
| ID, NULL, primary key values | How many words the document has, if it has any |

This is the shape of an index on one column, so reading a range of it is the code that reads any
index. The counts are for ranking from the index alone, which is [not done yet](#not-done-and-what-to-look-at-later). They
are there now, so that indexes do not have to be made again when it is.

The table definition has them in a list of their own, field 10, and not among the indexes. So the
code for foreign keys, joins, `ON CONFLICT` and sorted reads never sees one. See
[the catalog](04-catalog.md).

A row with NULL for its text has no entries. A change of a row removes the entries that are gone
and adds the new ones, and touches no other.

### Why one key for each term and row

Transactions here are optimistic: one that read a key which another changed is refused when it
commits. A list of rows for each term is one value, and adding a row means reading it and writing
it again. Two transactions that add documents with the word `order` would then always conflict,
and common words are in most documents. PostgreSQL avoids this with a list of pending entries and
a job that merges it later, and Lucene with segments that a job merges. There are
[no background jobs](05-timeseries.md) here, by choice.

With a key for each term and row, adding a row writes keys that nobody else writes, and reads
none. The cost is size: the term is in every key, and the pages of the tree do not store what
their keys have in common only once. See [what was measured](#measured).

A transaction that searched does conflict with a new row that has a term it looked up, and with
no other. This is the rule for every range that is read.

## How a query uses it

`src/sql/plan.rs` and `Search::find` in `src/relational/search.rs`. For
`to_tsvector('english', body) @@ query`, where the left side is exactly what an index has and
the query is known when the statement is planned (a constant, or a function of parameters):

1. **The entries of a term are in the order of the primary key.** So the rows of `a & b` are
   those that are in both lists, `a | b` those in either, and `a & !b` those in the first and
   not in the second, each found by going through two sorted lists once. `a:*` is the rows of
   all terms that start with `a`, sorted.
2. **Of several terms that all have to be there, the one with the fewest rows is read.** For a
   term with far more rows, each row that is left is looked up in its entries, which is one
   key. So `rare & common` never reads all entries of the common term.
3. **Without a phrase, these are exactly the rows that match.** No text is made into terms
   again. `count(*)` reads no row at all, and other statements read only the rows that match.
4. **A phrase needs the text**, as the entries do not say where a term is. The rows that have
   all its terms are read, and checked. What is not a phrase is still not checked again.
5. A query that most rows match, such as `!a` or `a | !b`, does not use the index.

The planner asks the tree about how many entries the terms have, and compares that with the
other ways to read the table. A row whose text must be made into terms counts as 20 rows that
are only read.

`EXPLAIN` shows `search docs by full-text index docs_body, about 12 rows`.

## Ranking and headlines

`ts_rank` is that of PostgreSQL (`rank.rs`): how often the terms are there and how close together,
with the same numbers for its normalization. It is calculated from the text of the row.

`ts_headline` (`headline.rs`) finds the shortest part of the document that has the words of the
query, stretches it to `MinWords`, and marks the words. The options are `StartSel`, `StopSel`,
`MaxWords`, `MinWords`, `ShortWord` and `HighlightAll`.

## Different from PostgreSQL

Checked in December 2026 with 92 statements, each run here and on PostgreSQL 17.6. What frameworks need is from what I know of them, and was not run. What is not
supported is refused with an error, and never answered in another way.

### The same

| | |
|---|---|
| Operators | `tsvector @@ tsquery`, `tsquery @@ tsvector` |
| Documents | `to_tsvector(text)`, `to_tsvector(config, text)`, `'...'::tsvector` without weights |
| Queries | `to_tsquery` with `&`, `\|`, `!`, `<->`, `<N>`, `:*` and parentheses, `plainto_tsquery`, `phraseto_tsquery`, `websearch_to_tsquery`, `'...'::tsquery` |
| Results | `ts_rank(document, query [, normalization])`, `ts_headline([config,] text, query [, options])` with one fragment |
| Configurations | `simple`, `english`, also as `'english'::regconfig` and `'pg_catalog.english'` |
| Index | `USING gin (to_tsvector(config, expression))`, where the expression can use several columns |
| Words | Letters of any script, accents, `don't`, `first_name`, `1.2.3` |

### Other results

These work, and give something else than PostgreSQL does.

| Text | PostgreSQL | Here |
|---|---|---|
| `user@example.com` | One term | `user` and `example.com` |
| `https://example.com/a/b.html` | The URL, its host and its path | `https`, `example.com`, `a`, `b.html` |
| `well-known` | `well-known`, `well` and `known` | `well` and `known` |
| `/usr/local/bin` | One term | `usr`, `local`, `bin` |
| `-12.5` | `-12.5` | `12.5` |
| `我喜欢数据库` | One term | One term for each character |
| No configuration | `default_text_search_config` | Always `english` |
| `to_tsvector(body)` in an index | Refused, as the setting can change | Accepted, as it cannot |

### Not supported

| | What | Who needs it |
|---|---|---|
| **Types** | A column of type `tsvector` or `tsquery`, also `GENERATED ALWAYS AS (to_tsvector(...)) STORED`, and an index on such a column | Guides for PostgreSQL often store the `tsvector`. Rails (`pg_search` with `tsvector_column`) and Django (`SearchVectorField`) can |
| **Text without `to_tsvector`** | `text @@ tsquery`, `text @@ text`, `body @@ query` | Short queries by hand |
| **Weights** | `setweight`, `'a':1A`, `'a:A'` in a query, `ts_rank` with an array of weights, `ts_filter` | A title that counts more than the body. Django `SearchVector(weight=)`, `pg_search` with `against: {title: 'A'}` |
| **Putting together** | `tsvector \|\| tsvector`, `tsquery && tsquery`, `tsquery \|\| tsquery`, `!! tsquery`, `tsquery <-> tsquery`, `tsquery_phrase` | Django joins the `SearchVector` of two fields with `\|\|`, and two `SearchQuery` with `&&` |
| **Ranking** | `ts_rank_cd` | `pg_search` with `ranked_by` and cover density, Django `SearchRank(cover_density=True)` |
| **Headlines** | `MaxFragments` above 0, `FragmentDelimiter`, `ts_headline` for JSON | Several pieces of a long text |
| **JSON** | `to_tsvector(json)`, `json_to_tsvector`, `jsonb_to_tsvector` | |
| **Changing a `tsvector`** | `strip`, `ts_delete`, `array_to_tsvector`, `tsvector_to_array`, `unnest`, `length` | |
| **Looking at a `tsquery`** | `numnode`, `querytree`, `ts_rewrite`, `@>`, `<@`, `@@@` | |
| **Configurations** | Every language but English, such as `german` and `french`. `to_tsvector(column::regconfig, text)`. `SET` and `SHOW default_text_search_config`, `get_current_ts_config()`. `CREATE TEXT SEARCH CONFIGURATION` and `DICTIONARY`, and so synonyms and a thesaurus | Text that is not English |
| **Catalog** | `pg_ts_config` is empty, `'english'::regconfig` alone | |
| **Looking inside** | `ts_debug`, `ts_lexize`, `ts_parse`, `ts_token_type`, `ts_stat` | Finding out why a word is not found |
| **Indexes** | `USING gist`, a condition (`WHERE`), several expressions in one index, `WITH (fastupdate = ...)`, `CONCURRENTLY` | |
| **Triggers** | `tsvector_update_trigger` | Old guides, before generated columns |
| **Extensions** | `pg_trgm` (`%`, `similarity`, an index for `LIKE '%abc%'`) and `unaccent` are not there | Words with typing mistakes, and `cafe` for `café` |

The types are shown as `text` to clients. So a function for texts on a `tsvector` is refused:
PostgreSQL has its own `length`, which counts the terms, and the text has another length.

What I would do first, as most code that others wrote needs them: `text @@ tsquery`, weights
with `setweight` and `||`, and `tsquery && tsquery`. A stored `tsvector` column is the
largest of them, and is also what makes checking a row [cheap](#not-done-and-what-to-look-at-later).

## Measured

`python3 bench/search.py --rows 100000`, in December 2026 on 12 CPUs (AMD Ryzen 5 7500F), against
PostgreSQL 17.6 with the same index. 100,000 generated documents of 20 to 100 words, from 3,513
English words of which few are common, 1,000 in a commit. Both have 256 MB for pages. The
documents are not real sentences, so this says nothing about how good the results are.

| | visaldb | PostgreSQL |
|---|--:|--:|
| Documents added in a second, without an index | 85,422 | 116,743 |
| Seconds to make the index | 2.6 | 4.0 |
| Documents added in a second, with the index | 11,994 | 14,182 |
| MB of the table | 60.5 | 59.1 |
| MB of the index | 64.7 | 17.6 |

Milliseconds for each query, the median of 5 runs after the first one. Lower is better.

| Query | Rows | visaldb | PostgreSQL | visaldb to PostgreSQL | Same answer |
|---|--:|--:|--:|--:|---|
| Count: a rare word | 205 | 0.1 | 0.1 | 1.12x | yes |
| Count: a word of about 1 in 100 documents | 1,383 | 0.1 | 0.6 | 4.02x | yes |
| Count: a common word | 27,466 | 0.5 | 7.7 | 15.31x | yes |
| Count: a rare and a common word | 56 | 0.2 | 0.2 | 1.26x | yes |
| Count: two words of 1 in 100, both | 27 | 0.2 | 0.2 | 0.84x | yes |
| Count: two words of 1 in 100, either | 2,661 | 0.2 | 1.0 | 6.32x | yes |
| Count: two common words, both | 6,999 | 1.1 | 3.4 | 3.03x | yes |
| Count: a word of 1 in 100, without a common one | 966 | 0.3 | 0.6 | 1.82x | yes |
| Count: two common words, one after the other | 148 | 81.6 | 491 | 6.01x | yes |
| Count: words that start with three letters | 1,383 | 0.2 | 0.7 | 3.97x | yes |
| Best 10 by rank: a rare word |  | 2.4 | 9.2 | 3.82x | yes |
| Best 10 by rank: a word of 1 in 100 |  | 14.8 | 56.5 | 3.80x | yes |
| Best 10 by rank: two words of 1 in 100, either |  | 29.4 | 106 | 3.60x | yes |
| Best 10 by rank: a common word |  | 285 | 364 | 1.28x | yes |
| Headlines of 10 documents with a rare word |  | 7.4 | 122 | 16.50x | yes |
| One document by its key |  | 0.1 | 0.1 | 0.63x | yes |

`2.00x` is twice as fast as PostgreSQL. **Every answer is the same as that of PostgreSQL**, also
the order by rank.

- **Counting needs no row**, as the entries say which rows match. PostgreSQL looks at the pages
  of the table to see whether a row is visible, which a tree that is copied on write never has
  to.
- **A phrase and a rank need the text of each row that matches**, here and in PostgreSQL. The
  terms of words that a thread saw before are remembered, which is most of the difference.
  The documents here have few different words. With real text, more words are new.
- **Adding documents is at 70 to 85% of PostgreSQL.**
- **The index is 3.7 times as large: 14 bytes for each term of each row, and PostgreSQL has
  4.** The key of an entry is the ID of the index, the term and the primary key, 23 bytes on
  average. A page [stores what its keys start with once](02-pages-and-rows.md#the-prefix-of-a-node),
  which is mostly the ID and the term, so an entry has about 3 bytes of key, 2 for its place in
  the page, 5 for its lengths and 1 for its value. Before pages did that, the index was 158.5
  MB, nine times that of PostgreSQL, and the queries were as fast as they are now. PostgreSQL
  has a term once, and after it the rows as small differences. That is a list which is read
  and written again to add a row, which is what
  [this index avoids](#why-one-key-for-each-term-and-row).

The first version checked every row that the index found by making its text into terms again.
Counting was 100 times slower than PostgreSQL then, and a common word read the whole table.

## Not done, and what to look at later

Nothing here is planned. Each is written down with what it would give and what it would cost,
so that the question starts from here when someone needs it. In the order that I think they
matter.

1. **A rank from the index, for one word and for `|`.** The best ten rows of a common word take
   292 ms [above](#measured), because every row that matches is read and made into terms again.
   PostgreSQL does the same and takes 369 ms: its index says which rows have a term, and not how
   often. The entries here already have the frequency, and the length of each document is in
   the index too. So the rank of a query without `&` and without a phrase could come from the
   index alone, and only the ten best rows would be read. `ts_rank` of words joined by `&` also
   counts how close they are, which needs positions. **Worth doing first if ranking gets slow.**
2. **BM25.** `ts_rank` knows nothing of how rare a word is. BM25 does, and is what search
   engines use. It needs a count of documents for each term, which is one more key for each
   term, written by every insert of a row with that term: two transactions that add the same
   word would then conflict, unless the count is kept another way. It would be a new function,
   as PostgreSQL has none. Left out of the first version by decision.
3. **Skipping rows that cannot be among the best.** Lucene and Tantivy store, for each block of
   a list of rows, the best score in it, and skip blocks that cannot reach the ten best so far.
   That needs a list for each term. With one key for each term and row there are no blocks to
   skip. **Not a fit for this index**, written down so that it is not tried again.
4. **Rows found one at a time.** `Search::find` has the keys of all rows that match in memory
   before the first is read. `LIMIT 10` without an order would need only the first ten.
5. **Positions in the index**, for phrases without reading the rows: 83 ms for two common words
   one after the other today. The index would be several times larger.
6. **A stored `tsvector` column**, so that a row is not made into terms again for a rank or a
   phrase. It needs `tsvector` as a type of its own, with weights. Most guides for PostgreSQL
   use one, so this is also the largest gap for someone who brings their schema.
7. **Weights**, `setweight` and the letters A to D, so that a word in a title counts more than
   one in the body.
8. **Languages without spaces**, such as Chinese, Japanese, Thai and Khmer. Their text is one
   term for each character today, as Unicode says. They need dictionaries, which ICU has and
   which are large, or pairs of characters as terms.
9. **Trigrams**, for `LIKE '%abc%'` and for words with typing mistakes. Another kind of index,
   with three letters as a term.
10. **More stemmers than English.**

**Decided against: lengths of 1 byte in a page.** Of the 14 bytes of an entry, 5 are two
lengths of 2 bytes and a byte of flags. Lengths of 1 byte where all records of a page fit in
that were measured as about 42 MB for the index [above](#measured), in place of 64.7. That is
a second layout of a record in the code that every read goes through, for 20 MB. Size matters
less than simple pages.

**Decided against: one list of rows for each term**, as PostgreSQL and the search engines have.
It is what makes their index 4 bytes for an entry. Adding a row reads and writes the lists of
its words, so two transactions that add the same word conflict, or the new entries wait in a
list that something merges later. See
[why one key for each term and row](#why-one-key-for-each-term-and-row).
