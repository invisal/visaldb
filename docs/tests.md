# Tests

Where and how the code is tested.

| Kind | The question it answers |
|---|---|
| [Deterministic simulation](#deterministic-simulation) | Is data safe when the network fails and the server crashes? |
| [Property testing](#property-testing) | Is it right for any input, not only for our examples? |
| [Real threads](#real-threads) | Is it right when many clients really run at the same moment? |
| [Crash testing](#crash-testing) | Does the real server lose anything when it is killed? |
| [Attacks](#attacks) | Can a client harm the server with what it sends? |
| [Tests made by others](#tests-made-by-others) | Do others agree that it is right? |
| [Damage](#damage) | Is broken data noticed? |
| [Examples](#examples) | Does each feature do what we say? |

What no test covers is under [Not proven](#not-proven).

## Deterministic simulation

Runs the real database on a fake S3, where requests fail and the server crashes at random moments.
One number, the seed, decides everything, so a failure can be repeated. See
[the guide](guide/simulation.md).

| File | What it does | What it proves |
|---|---|---|
| [src/sql/sim.rs](../src/sql/sim.rs), bank | Clients move money, write notes and change the schema, while servers crash, lose their disk or are replaced, and others restore | No confirmed change is lost, except with the disk since the last flush, restores are exact, none is half done, the sum of the money stays the same, and indexes fit their tables |
| [src/sql/sim.rs](../src/sql/sim.rs), queue | Clients add jobs and take them | No job is lost or done twice |
| [src/sql/sim.rs](../src/sql/sim.rs), inbox | Clients add messages to a queue table, and take them with `TAKE`, in one transaction with the delete or in two | No message is lost, done twice or in the queue twice, none is taken more often than `RETRY`, and no `id` is given twice |
| [src/sql/sim.rs](../src/sql/sim.rs), meter | Clients add readings to a time series that seals every 30 rows | No reading is lost or there twice, in the tree or in a block, also after a crash and in a restore |
| [src/store/s3/sim.rs](../src/store/s3/sim.rs) | Random commits, branches, restores and GC, while other servers take over | The store always has what it should, and a server that was replaced can never write again |
| [src/store/s3/sim/every_step.rs](../src/store/s3/sim/every_step.rs) | No seed: fixed stories with flushes, GC, reclaim and restores, where each request to S3 and each operation of the local disk fails once, or the server crashes there, and then the power may fail | After any single failure, the same machine has every confirmed change, another one has at least the last flush, and restores are right |
| [src/store/s3/sim/every_step.rs](../src/store/s3/sim/every_step.rs), in a directory | The same stories for a database in a directory, with its log and its objects on one disk. Each operation of that disk fails once, or the server crashes there, and then the power may fail | After any single failure, every confirmed change is there, and restores are right |
| [src/store/dir/on_fake_disk.rs](../src/store/dir/on_fake_disk.rs) | Random puts and deletes of objects in a directory, on a disk that fails, and that forgets what was not synced when the power fails | An object that was confirmed is there with every byte, one that failed is there completely or not at all, and what a program finds when it starts is there for good |
| [src/store/s3/log/on_fake_disk.rs](../src/store/s3/log/on_fake_disk.rs) | The local log on a disk that fails, and that forgets what was not synced when the power fails. Changes are written one at a time, or several before one sync | Every confirmed change is there, and one that failed is there completely or not at all. Of several that were written before one sync, never one without those before it |
| [src/store/s3/tests.rs](../src/store/s3/tests.rs), power failure | Two commits are written and not synced, the power fails, and the store opens again | The second is never there without the first, and what is there stays |

## Property testing

Makes many random inputs, and compares the result with something simple that is
certainly right, such as a map in memory. On each push the inputs are the same, so a failure is
the fault of the change. Those that end in `_with_new_seeds` run every night with new ones.

| File | What it does | What it proves |
|---|---|---|
| [src/database.rs](../src/database.rs) | Runs random transactions at once, then again one after the other | Transactions are serializable: both ways give the same |
| [src/btree/write.rs](../src/btree/write.rs) | Random changes, compared with a map | The tree stores what it was given, and old versions never change |
| [src/btree/gc.rs](../src/btree/gc.rs) | GC in the middle of random changes | GC deletes all garbage, and nothing that is in use |
| [src/series/tests.rs](../src/series/tests.rs) | Encodes random columns of a time series, and decodes them | Every value comes back with the same bits, in every encoding |
| [src/sql/tests/blocks.rs](../src/sql/tests/blocks.rs) | The same random rows in a time series and in a normal table, with seals of 1 to 300 rows, and random queries on both | Sealing changes no result: conditions, `count`, `OFFSET`, groups and joins give the same. Another test counts the rows that are read, where the seals are enough for the answer. Aggregates on columns give the same bits as on rows |
| [src/sql/tests/keep.rs](../src/sql/tests/keep.rs) | The same random rows in a time series with `KEEP` and in a normal table, where rows are deleted when `KEEP` changes | Rows that are too old are gone at once, wherever they are stored, and never come back |
| [src/relational/rows.rs](../src/relational/rows.rs) | Random inserts, updates and deletes | Indexes always fit their table |
| [src/sql/tests/writes.rs](../src/sql/tests/writes.rs) | Random inserts, upserts, updates and deletes on tables with foreign keys, a unique column and triggers, with NULL in every column but the keys, compared with a model | Each statement changes what it should or fails as it should, also where a condition is NULL. The model is our reading of PostgreSQL, not PostgreSQL |
| [src/sql/tests/search.rs](../src/sql/tests/search.rs) | The same random documents in a table with a full-text index and in one without, and random queries on both | The index changes no result, and always fits its table |
| [src/store/s3/tests.rs](../src/store/s3/tests.rs) | Random commits, crashes and GC, then a restore to a random time | A restore gives exactly what was there |
| [src/store/s3/log.rs](../src/store/s3/log.rs) | Leaves out random parts of the last write, as a power failure can | The last commit is there completely or not at all |
| [src/sql/plan.rs](../src/sql/plan.rs) | Runs random queries with every index that could be used, also for each value of its first column | The rows are the same, whatever way the planner chooses |
| [src/sql/plan.rs](../src/sql/plan.rs) | Runs random queries with a `LEFT JOIN` or a subquery, an order and a limit, with all rows of the first table and with only the first ones | Keeping the first rows before the joins changes no row and no order, also where rows are equal in the order |
| [src/sql/execute/subquery.rs](../src/sql/execute/subquery.rs) | Runs random subqueries in every way, also with the index of the row before and with a full plan for each row | The fast ways give what the slow one does |
| [src/sql/like.rs](../src/sql/like.rs) | Random patterns, compared with a slow and simple version | `LIKE` finds what it should |

## Real threads

The simulation runs in one thread, so it cannot find mistakes between two threads. These can, but
a failure cannot be repeated with a seed.

| File | What it does | What it proves |
|---|---|---|
| [src/sql/sim/threads.rs](../src/sql/sim/threads.rs) | Threads move money while others read, flush and delete | No money is lost, nobody sees half a transfer, and nobody waits forever |
| [src/database.rs](../src/database.rs) | Threads change the same value | No update is lost |

## Crash testing

| File | What it does | What it proves |
|---|---|---|
| [cli/tests/crash.rs](../cli/tests/crash.rs) | Kills the real server again and again while clients write | Everything that was confirmed is there after a restart |

## Attacks

| File | What it does | What it proves |
|---|---|---|
| [cli/tests/attacks.rs](../cli/tests/attacks.rs) | Sends the real server random bytes, messages whose lengths lie, values that do not fit their types, broken rows of a `COPY`, SQL of random words, and requests to the admin pages that are not HTTP. 2,400 clients on each push, and new ones every night | The server does not end or panic, closes each connection when its client is gone, takes no memory because a length says so, and still gives honest clients what they stored. On a server with users, a client without a password gets no answer to any statement. **Not** that each answer is right |

A failure prints `VISALDB_ATTACK_SEED`, which repeats it. The test also fails if too few clients
get far: it counts the statements that worked, the rows, and the kinds of errors.

## Tests made by others

The strongest check of our own understanding, as we did not decide what is right.

| File | What it does | What it proves |
|---|---|---|
| [slt/](../slt/src/main.rs) | Runs sqllogictest, the suite of SQLite, with millions of queries | Queries return the right rows |
| [cli/tests/clients.rs](../cli/tests/clients.rs) | Sends what DBeaver, psql and JDBC sent to a real PostgreSQL | They get no error. **Not** that the answers are right |
| [s3/tests/behaves_like_s3.rs](../s3/tests/behaves_like_s3.rs) | Runs the same checks on our fake S3 and on a real server for S3 | The fake one, which the simulation needs, behaves like a real one in these checks |

## Damage

| File | What it does | What it proves |
|---|---|---|
| [src/btree/node.rs](../src/btree/node.rs) | Changes each byte of a page | It is an error, and never a wrong value |
| [src/series/tests.rs](../src/series/tests.rs) | Changes each byte of an encoded column, and also bytes together with the checksum | A changed bit is an error. Wrong bytes with a right checksum never panic |
| [src/store/s3/tests.rs](../src/store/s3/tests.rs) | Deletes a file, or adds one of another database | The database refuses to open |
| [src/store/s3/disk_cache.rs](../src/store/s3/disk_cache.rs) | Breaks files of the cache | They are read from S3 again |
| [src/relational/check.rs](../src/relational/check.rs) | Breaks indexes and foreign keys | `visaldb check` finds it. The simulations rely on it |

## Examples

Each runs a few statements, and compares them with a result that is written in the test.

| Files | What they cover |
|---|---|
| [src/sql/tests.rs](../src/sql/tests.rs), [src/sql/tests/](../src/sql/tests) | SQL: queries, types, keys, times, time series, full-text search, queue tables, `ALTER TABLE`, triggers, PL/pgSQL |
| [src/sql/tests/guides.rs](../src/sql/tests/guides.rs) | Every statement in the examples of [the guide for time series](guide/timeseries/README.md) runs, and those that it says are refused are refused |
| [src/sql/parse.rs](../src/sql/parse.rs) | SQL that is not supported is refused, and never ignored |
| [src/store/s3/tests.rs](../src/store/s3/tests.rs) | Opening, takeovers, GC, the local log and restore, one case at a time |
| [cli/tests/serve.rs](../cli/tests/serve.rs) | The real server, with a real PostgreSQL client |
| [cli/tests/config.rs](../cli/tests/config.rs) | Users, passwords, TLS, and databases in S3 |
| [cli/tests/admin.rs](../cli/tests/admin.rs) | What the admin pages ask the server for, logins, requests of other websites, and the statements of the last day as the pages and agents see them |

Other files in `src/` and `cli/src/` have small tests of their own at the end.

## Can the tests fail?

[mistakes/run.py](../mistakes/run.py) breaks a copy of the code in many ways, one at a time, and
writes [which tests notice](mistakes.md). It takes about half an hour, and needs only Python:

```
mistakes/run.py                 # all of them
mistakes/run.py <name> ...      # only some of mistakes/list.toml
mistakes/run.py --sql           # those of mistakes/sql.toml, see below
```

[mistakes/sql.toml](../mistakes/sql.toml) is a second list, of 50 mistakes in SQL, rows, indexes
and types. All tests run against each, which takes about 35 minutes. It writes no page. The
first run found four that nothing noticed, and [their tests](../src/sql/tests/gaps.rs) came from it.

Whoever fixes a bug in the store should add the mistake there. If the code changes, the tool says
which mistakes no longer fit.

## When they run

| When | What |
|---|---|
| Every push to master, and pull requests | Everything but the long runs and sqllogictest |
| Every night | The simulations and the main property tests with new seeds, the long crash test, attacks with new seeds, and sqllogictest |

Tests that need S3 **skip themselves and still pass** without `VISALDB_TEST_S3_BUCKET`. In CI they
run on Linux.

## Not proven

- **That each test can fail.** For the store in S3 and its local log, [mistakes](mistakes.md) shows
  which tests notice what. For SQL, rows and indexes there is a list of 50 hand-picked mistakes,
  which is a sample. There is none for the server, the parser, PL/pgSQL or the admin pages.
- **That we do what PostgreSQL does.** No test asks a real PostgreSQL. This matters most for
  triggers, PL/pgSQL and JSON, which sqllogictest does not have.
- **A real power failure.** It is only simulated, for the local log and for the objects in a
  directory. That disk forgets what we believe a real one can forget (lessons 037 and 049), and no
  test cuts the power of a real one.
- **Two failures of the disk in one run** of a database in a directory, with the whole store. The
  random test of its objects has them, but the stories that run the whole store have one each.
- **A gap between two threads**, where the code does not wait. Only the tests with real threads can
  find one, and only by luck: one such bug needed a slow moment (lesson 036).
- **The disk cache** together with crashes and many clients.
- **Amazon S3 itself.** CI uses RustFS, which speaks the same protocol.
- **The admin pages in a browser.**
- **Attacks that need more than bytes**: a client that sends very slowly, thousands of
  connections at once, a statement that is valid and very expensive, and anything through TLS.
  The [attacks](#attacks) that are tested come from one client at a time.
