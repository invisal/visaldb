# Queue tables

A table for messages that workers take, one after the other: jobs to run, emails to send,
webhooks to call. It is a normal table underneath, with one statement of its own, `TAKE`.

This page says what the syntax is, why a normal table is a bad queue here, what `TAKE` does
about it, what is stored, what was measured, and what is not done.

## In short

- **A normal table underneath.** Rows and keys have the normal encoding. So branches, restore to
  any commit, the log, `SELECT`, `DELETE` and `COPY` needed no change, and nothing runs in the
  background.
- **The key is `(visible_at, id)`.** So the messages that can be taken next are the first rows
  of the table, and taking one moves it to the time when its lease ends.
- **`TAKE` is the only new statement.** Done is a `DELETE`, and more time is an `UPDATE`.
- **`TAKE ... WAIT` waits for a message** if there is none, so a worker does not ask again and
  again. See [Waiting](#waiting).
- **Nothing runs in the background for that either.** Who commits wakes who waits.
- **Two `TAKE` at the same time are no conflict.** Every other way to take a row from a table
  is one here, as every transaction is serializable. That is the whole reason for this table.
- **A message is never taken twice at the same time**, whatever else fails. What prevents
  conflicts is a hint in memory. What makes it right is a read of the key that counts.

The order of what it is made for: every message once, then no conflicts, then simple, then
speed.

## Syntax

```sql
CREATE QUEUE TABLE jobs (kind TEXT, body TEXT) LEASE 30 SECONDS RETRY 5;

INSERT INTO jobs (kind, body) VALUES ('email', '...');         -- add
TAKE 10 FROM jobs FOR 5 MINUTES;                               -- take
TAKE 1 FROM jobs WAIT 20 SECONDS;                              -- take, or wait for one
DELETE FROM jobs WHERE receipt = $1;                           -- done
UPDATE jobs SET visible_at = now() + interval '5 minutes'      -- more time, or try later
  WHERE receipt = $1 RETURNING receipt;
```

[The reference](../sql.md#queues) has every rule. What a user has to know:

| Word | What it is |
|---|---|
| **Lease** | How long a message that was taken is hidden from every other `TAKE`. 30 seconds if the table does not say. When it is over and the message is still there, the message can be taken again |
| **Retry** | How many times a message can be taken in all. After that it is dead: it stays in the table, and no `TAKE` returns it |
| **Receipt** | A text that `TAKE` returns with each message, such as `42:1798761600000000`. It finds the message for `DELETE` and `UPDATE`, and only as long as nobody else has taken it since |

### Why a receipt, and not the `id`

| | `WHERE id = 42` | `WHERE receipt = '42:1798761600000000'` |
|---|---|---|
| **Finds the message** | By reading the whole queue, as it is sorted by the time | By its key, as the receipt is the key |
| **A worker that is too late**, whose message another worker has taken after the lease | Deletes the message that the other one is working on | Deletes nothing, as the message has another key now. The count of 0 says so |

The receipt is not stored. It is calculated from the key when a row is read (`receipt` in
`src/relational/queue.rs`), and a condition on it becomes a condition on the key (`add_receipts`
in `src/sql/plan.rs`). `SELECT *` leaves it out, so that `INSERT INTO archive SELECT * FROM
jobs` fits.

### What is refused

| | Why |
|---|---|
| Indexes, primary key, unique | `TAKE` would change them for every message, and they would be the conflicts that this table is there to avoid |
| Foreign keys, from and to a queue | A message goes away, so nothing can point to it. One from a queue would be an index |
| Triggers on a queue | A trigger for `TAKE` is a decision that is not made. A trigger of another table can add messages |
| `ON CONFLICT` | There is nothing unique |
| `UPDATE` of your columns and of `id` | A message is what was sent. A worker that has to change it adds another message |
| `DROP COLUMN`, `SET TYPE`, `SET NOT NULL` | They rewrite every row. Not needed yet, and can be allowed later |
| A column named `id`, `visible_at`, `attempts` or `receipt` | The queue has them |
| A parameter for the count of `TAKE` | The count is part of the shape of the statement. Can be allowed later |

`UPDATE` can set `attempts`, so that dead messages can be tried again with
`SET attempts = 0, visible_at = now()`.

## Why a normal table is a bad queue here

A worker on a normal table runs this, or something like it:

```sql
BEGIN;
SELECT id FROM jobs WHERE visible_at <= now() ORDER BY visible_at, id LIMIT 1;
DELETE FROM jobs WHERE id = $1;
COMMIT;
```

Every transaction is serializable, and the `SELECT` says: the first row of this range is 42.
If another worker deletes 42 first, that is no longer true, and the `COMMIT` fails with a
conflict, and the transaction runs again. `FOR UPDATE SKIP LOCKED`, which is what PostgreSQL has
for this, does not help: there are no locks on rows to skip.

The [numbers below](#measured) show it: more workers make a normal table slower.

## What `TAKE` does

```text
 the table, sorted by (visible_at, id)                              now
 ┌──────────┬──────────┬──────────┬──────────┬──────────┐            │    ┌──────────┬──────────┐
 │ 10:00:01 │ 10:00:02 │ 10:00:02 │ 10:00:05 │ 10:00:07 │  ...       │    │ 10:00:31 │ 9999-12… │
 │ id 7     │ id 8     │ id 9     │ id 10    │ id 11    │            │    │ id 3     │ id 2     │
 └──────────┴──────────┴──────────┴──────────┴──────────┘            │    └──────────┴──────────┘
   can be taken, the one that waits longest first                    │     held by a    dead
                                                                           worker
```

`take` in `src/relational/queue.rs`, for `TAKE n`:

| Step | What | Why |
|---|---|---|
| 1 | Read the first messages up to now, at least 32, **without counting it as a read** | A new message or another `TAKE` in this range is then no conflict |
| 2 | For each, ask the set of held keys in memory (`src/held.rs`). One that another open transaction holds is skipped. Otherwise it is held by this one | Two transactions that run at the same time pick different messages |
| 3 | Ask the log of the branch which keys were changed by commits since this transaction began. Let go of those | A transaction sees the table as it was when it began. A message that was taken and committed since is still in what it sees |
| 4 | Move each message that is left: delete the key, and write the row with `visible_at` at the end of the lease and `attempts + 1`. **The delete counts as a read of that key** | If step 2 and 3 missed something, this is a conflict at the commit. So they are only hints |
| 5 | One that was taken as many times as `RETRY` says is moved to the end of the year 9999 instead, and not returned | It is out of the way of every later `TAKE`, and still there to look at |
| 6 | If fewer than `n` were found and there are more, go on after the last one that was read | |

The keys are let go when the transaction ends, by a commit, a rollback or a lost connection.
Going back to a savepoint does not let go: the transaction still reads what it read, and so
would only take the same ones again.

### Why step 3 is after step 2

| Order | What can happen |
|---|---|
| Ask the log, then hold | Another transaction commits and lets go between the two. Its message is in neither, and is picked. Step 4 makes that a conflict, so it is right, but it is a conflict |
| **Hold, then ask the log** | Who held a message before has either given up, or its commit is in the log. A commit is in the log before its keys are let go (`commit_now` in `src/database.rs`) |

### Why step 4 has to be a read

A commit that comes after others is not run again. Its changes are made again on the newest
version, and deleting a key that is gone does nothing there. Without the read, two
transactions that took the same message would both commit, and the message would be in the
table twice. See [lesson 059](../lessons/059-a-delete-that-is-made-again.md).

### What still conflicts

| | |
|---|---|
| `TAKE` and `TAKE` | No |
| `TAKE` and `INSERT` | No |
| `TAKE`, and a `DELETE` or `UPDATE` by receipt of another message | No |
| `TAKE`, and a `DELETE` or `UPDATE` with another condition that finds a message that is taken | Yes, for the one that commits second |
| A transaction that has a `SELECT` of the queue and writes, and anything that changes what it read | Yes, as for any table |
| A `TAKE` of a message that step 2 and 3 did not know was taken | Yes, by step 4. No test has made this happen without switching the hints off |

## Waiting

`TAKE 1 FROM jobs WAIT 20 SECONDS` on an empty queue answers when a message is there, or with
no rows after 20 seconds. It is what `WaitTimeSeconds` is in SQS, and what PostgreSQL needs
`LISTEN`, `NOTIFY` and a poll for.

It is a loop around the `TAKE` without `WAIT` (`run_with_timer` in `src/sql/connection.rs`):

| Step | What |
|---|---|
| 1 | Listen for messages of this table (`src/waiting.rs`). Before the first try, so that nothing that is added after it is missed |
| 2 | `TAKE`, as its own transaction. If it got messages, or the time is over, return |
| 3 | Find the first message that nobody holds and that is not dead (`next_visible`). It can be taken from its `visible_at` on |
| 4 | Sleep until someone wakes this listener, or until that time, or until the wait is over. Then step 2 |

A message gets takeable in four ways, and each one ends the sleep:

| What happens | Who ends the sleep |
|---|---|
| A commit adds a message, also from a trigger, or an `UPDATE` changes a message | The commit wakes as many listeners as it has such messages (`commit_now` in `src/database.rs`) |
| A transaction that took messages is rolled back, or its connection is lost | What it held wakes as many listeners when it is dropped (`Holding` in `src/held.rs`) |
| A transaction that took messages commits | The same. Who is woken finds nothing, and sleeps until the lease of that message ends |
| The time of a delayed message comes, or a lease ends | The timer of step 4. Nothing is committed at that moment, so nobody could wake anyone |

What was decided, and why:

| | |
|---|---|
| **As many are woken as there are messages** | With 50 workers that wait, one message wakes one of them, not all |
| **A wake is only a hint** | Who is woken takes again, and may find nothing. Who is not woken takes again when its timer ends. So a wake too many or too few delays a message and never loses one. Nothing here has to be exact |
| **Not in a transaction** | A transaction sees the queue as it was when it began, so no message would ever come. It is refused there, and in a function |
| **It returns with the first messages** | `TAKE 10 ... WAIT` that gets 2 returns 2. Waiting for the other 8 would hold the 2 back |
| **The library has no timer** | It has no runtime. Whoever runs it gives the sleep: the server gives that of tokio. `run` without a timer refuses `WAIT`, so that a loop around it cannot keep a processor busy |
| **A client that is gone takes nothing** | The server stops the statement when the connection closes (`run_while_connected` in `cli/src/serve/clients.rs`). See [lesson 061](../lessons/061-a-wait-for-someone-who-left.md) |
| **At most 1 hour** | A longer wait is a connection that may be dead for long without anyone seeing it |

What it does not do:

- **A `statement_timeout` shorter than the wait ends it with an error**, as for any statement.
- **A closed connection is only seen if the client sent nothing after the statement.** Bytes
  that it sent are not read while a statement runs, so an end after them is not seen. Tested
  with one client: a raw socket that sends the statement as a simple query and closes. A
  prepared statement of a driver that closes was not tried.
- **If the answer is lost on the way, the message is taken** and comes back after its lease,
  with one attempt used. This is true for every `TAKE`.
- **Each worker that waits holds a connection**, and in the server a thread.
- **The order of who is woken is not fair**: the listener that is first in the list. All of
  them take from the same queue, so no message waits for that.

## What is stored

A queue is a table with field 11 in [the catalog](04-catalog.md): the lease in microseconds,
and the retry if there is one. An older version refuses such a table and reads the others, as
for every field below 1000.

| Column | Position | Type | Default |
|---|--:|---|---|
| `id` | 0 | `BIGINT NOT NULL` | The next number |
| `visible_at` | 1 | `TIMESTAMPTZ NOT NULL` | `now()` |
| `attempts` | 2 | `INTEGER NOT NULL` | 0 |
| Yours | 3 and up | | |

The primary key is `(visible_at, id)`. A definition with a queue and other first columns or
another key is refused as damaged (`is_valid`).

No special encoding, on purpose. A queue is short most of the time, and what it costs is
commits, not bytes.

### The `id`

A normal table finds its highest row number from its last row. That does not work here: the
table is sorted by time, and the message with the highest number may be gone. So the number is
stored, in the key that tables without a number in their primary key use
(`numbers_key`).

| | |
|---|---|
| **What is stored** | A number that no message is above. Not the last one that was used |
| **When it is written** | When a message gets a number above it. Then it is set 1,023 higher. So one `INSERT` in 1,024 writes it |
| **Conflicts** | None: it is written with `put_highest`, where the higher number wins |
| **While the program runs** | The next number is one more than the last, which the program remembers for each branch |
| **After a restart** | The next number is one more than the stored one. So up to 1,023 numbers are left out |
| **A branch** | Begins after the stored number of where it came from. Its numbers and those of its parent are then the same ones |
| **A statement that failed** | Has used its number |

An `id` is unique in one branch, grows, and has gaps. Two mistakes that were made here are in
[lesson 060](../lessons/060-a-number-that-is-stored-for-later.md).

## Branches and restore

A queue is copied with its branch, and restored with it, like every table. So:

- Workers on a new branch take the messages that `main` also has. A branch for tests sends the
  emails again, if its workers run.
- After a restore, messages that were done since that time are there again.

Nothing pauses a queue today. It is the first thing under [Not done](#not-done).

## Where the code is

| File | What |
|---|---|
| `src/relational/queue.rs` | The rules: own columns, what is refused, the receipt, the `id`, and `take` |
| `src/held.rs` | The keys that open transactions hold |
| `src/waiting.rs` | Who waits for a message, and how many of them a commit wakes |
| `src/sql/connection.rs` | `run_with_timer`: the loop of `TAKE ... WAIT` |
| `cli/src/serve/clients.rs` | `run_while_connected`: stops a wait when the client is gone |
| `src/btree/write.rs` | `scan_untracked`, `hold`, `changed_by_others`, `take_number_above` |
| `src/branches.rs` | `changes_since`: the keys that commits changed since a root |
| `src/sql/parser/statement.rs` | `CREATE QUEUE TABLE`, `TAKE`, `ALTER TABLE ... LEASE` and `RETRY` |
| `src/sql/execute.rs` | `take`: runs it and adds the receipt |
| `src/sql/plan.rs` | `add_receipts`: a condition on the receipt becomes one on the key |
| `bench/queue.py` | The measurement below |

## Tests

| File | What it proves |
|---|---|
| `src/sql/tests/queue.rs` | The syntax, the order, leases, retries, dead messages, what is refused, that a receipt reads one row, that transactions at the same time take different messages, that a message taken twice is a conflict, and that 4 threads take 400 messages once each while 2 others add them. For `WAIT`: what ends it (a new message, one from a trigger, a rollback, a lease, a delay, an `UPDATE`, the time), that 3 messages wake 3 of 4 waiters, and where it is refused |
| `src/waiting.rs` | As many are woken as there are messages, and a wake before the wait is kept |
| `cli/tests/serve.rs` | Through the server with a real client: a message of another client ends the wait, a time limit ends it with an error, and a client that cancels or closes its connection takes nothing |
| `src/sql/sim/inbox.rs` | The simulation with crashes, lost disks and restores: no message is lost, done twice, or in the queue twice, none is taken more often than `RETRY`, and no `id` is given twice |
| `src/relational/table/tests.rs` | A stored definition is read as before, an older version refuses it, and one that makes no sense is refused |

## Measured

`python3 bench/queue.py --seconds 10 --rounds 5`, in January 2027, on 12 CPUs (AMD Ryzen 5
7500F) and one NVMe disk, against PostgreSQL 17.6 with `FOR UPDATE SKIP LOCKED` and its default
isolation level. Each client takes the message that waits longest, deletes it and adds one. The
queue has 10,000 messages all the time. All three wait for the disk at each commit.

**The numbers are loose.** The disk was up to 5 times slower for some seconds at a time: of 5
runs of PostgreSQL with 8 clients, the slowest had 944 messages in a second and the fastest
6,226. So the three are measured in turns, and the tables have the fastest of 5 runs of each,
which says more about the database than the median. Read a difference below 30% as none.

**Take, done and add are 3 commits.** Messages in a second:

| Clients | PostgreSQL | Normal table | Queue table | Next to the normal table | Next to PostgreSQL |
|--:|--:|--:|--:|:--|:--|
| 1 | 1,361 | 1,136 | 1,125 | 0.99x | 0.83x |
| 8 | 6,226 | 2,567 | 4,959 | 1.9x | 0.80x |
| 32 | 15,867 | 3,026 | 18,951 | 6.3x | 1.19x |

**Take and done are one transaction, and add is another: 2 commits.** Messages in a second:

| Clients | PostgreSQL | Normal table | Queue table | Next to the normal table | Next to PostgreSQL |
|--:|--:|--:|--:|:--|:--|
| 1 | 1,896 | 1,613 | 1,580 | 0.98x | 0.83x |
| 8 | 8,173 | 1,450 | 8,271 | 5.7x | 1.01x |
| 32 | 21,030 | 681 | 18,776 | 28x | 0.89x |

What they say:

- **One worker: the same as a normal table.** The time is the 2 or 3 commits, which both have.
- **Many workers: a normal table gets slower, a queue table faster.** With 32 clients in
  transactions, a transaction on the normal table ran 60 times for each message that it took,
  and none ran twice on the queue table.
- **As fast as PostgreSQL, within what can be measured here**: 0.8 to 1.2 times.
- **Outside a transaction a normal table does better** than inside one, as a statement that
  conflicts runs again in the server, at last alone. It is still 2 to 6 times slower.

**With a transaction that stays open.** One more client begins a transaction, reads the queue,
and does nothing more until the end of all runs (`--open`). PostgreSQL cannot remove the rows
that were deleted since, and every worker reads past them. Here the medians, as the first
run of PostgreSQL is its fastest and the others are the point. 2 commits:

| Clients | PostgreSQL | Normal table | Queue table | Next to PostgreSQL |
|--:|--:|--:|--:|:--|
| 1 | 70 | 1,615 | 1,573 | 22x |
| 8 | 279 | 1,156 | 4,956 | 18x |
| 32 | 503 | 580 | 18,666 | 37x |

visaldb is as fast as without that transaction: old versions are other pages, which nobody
reads. How fast PostgreSQL is again after that transaction ends was not measured.

**The simulation** says the same without a disk: the same clients had 17,129 conflicts for
14,247 commits on a normal table (`simulate_queue`), and 54 for 15,445 on a queue table
(`simulate_inbox`).

Not measured: anything about `WAIT`, such as how long after a commit the waiting `TAKE`
answers, and how many waiting connections a server holds. A queue that is empty most of the time, messages of several KB, `TAKE 100`, more
than 32 clients, S3 as the store, and what the 54 conflicts of the simulation are.

## Not done

| | What happens today | What to do |
|---|---|---|
| **A queue on a new branch or after a restore** | Its messages are taken again | A queue that is paused until `ALTER TABLE ... RESUME`, set when a branch is made or restored |
| **Priority** | Only the order of `visible_at`. An earlier `visible_at` in `INSERT` puts a message in front | A column in the key before the time |
| **The same message twice** | Both are added | A key that the client sends, kept for some time. It needs an index, which a queue does not have |
| **A transaction that is open for long and takes** | It reads past every message that was taken since it began, 32 at a time, and asks the log each time | Begin a new transaction. Or read the newest version for `TAKE` |
| **How many are waiting** | `SELECT count(*)` reads the queue | Nothing, while queues are short |
| **Dead messages** | Stay until someone deletes them | Nothing: `DELETE FROM jobs WHERE attempts >= 5` in a cron job |
| **The count of `TAKE` as a parameter** | Refused | Allow it |
| **`WAIT` in the simulation** | Not there: the simulation has no timer | A timer that its clock moves |
| **`LISTEN` and `NOTIFY`** | Not supported | `src/waiting.rs` is most of what they need |
