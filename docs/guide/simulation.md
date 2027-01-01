# Simulation

A simulation runs the real database on a fake S3, with several clients at once, while requests
fail and the database crashes. One number, the **seed**, decides everything, so the same seed
always does the same, and a failure can be repeated.

This page is about the simulation of SQL, in `src/sql/sim.rs`, and how to
[write a new workload](#write-a-workload) for it. The store has its own in
`src/store/s3/sim.rs`, which tests branches, restore, the local log and takeovers.

## Words

| Word | Meaning |
|---|---|
| **Workload** | What the clients do, and what must be true whatever happens. `bank`, `queue`, `meter` and `inbox` are workloads |
| **Item** | Something that one client added, such as a job. Only that client changes it, so it knows what must have become of it |
| **Key** | The name of an item: its kind, the client, and a number |
| **Version** | A number for the content of an item. `None` means that it does not exist |
| **Model** | What each client was told about its items, and so what the database must have |
| **Rule** | What must be true for all rows together, such as that no money appears |

## What happens in a run

```text
5 times:
    open the database, and compare it with the model
    6 clients work, up to 2,500 steps       one continues at a time, the seed says which
    the care of the database works too      it flushes the local log, and reclaims
        1 in 150 requests fails             before it arrives, or only its answer is lost
        now and then a connection breaks    that client starts again
        now and then: compare
        someone restores main to a new branch, compares it with the past, and deletes it
    then one of these, wherever the clients are:
        crash           they are dropped, with the database
        lost disk       the same, and the next server has an empty disk
        takeover        another server opens the database, and they go on for a while
open it a last time without failures, and compare
```

Others can continue before and after each request to S3, also in the middle of a commit, a
compaction or a checkpoint, and a crash can come there. Half of the seeds, the odd ones, have a
local log. Time is made up: each step is a millisecond, and a segment is kept for 1,500 of them
after it died, so that reclaim really deletes while others read.

To compare means: `check_integrity` finds nothing, the rules are true, and each item is what its
client was told. All of this is the same for every workload.

Each commit gives the main branch a new version, and the model remembers when it saw which. So it
knows what each item can have been at any version. After the disk is lost, the database can be at an
older version, but not older than the last flush, and must fit that version exactly. A restored
branch must too.

When the answer to a commit is lost, nobody knows whether it was saved. `Client::change`
remembers that, and then the item may be there or not, but nothing in between. A workload does
not have to care.

## Write a workload

The example is a blog. Posts have comments, and each post counts its own.

### 1. Think of the rules

Start here, not with the SQL. A good rule is one that a user would notice if it were broken:

- What a client was told is saved is there. You get this one for free.
- `comment_count` of each post is the number of its comments.

Do not let the database hide a mistake. The table `done` of the queue has no unique key for the
job, because with one, a job that is taken twice would be an error and not a wrong result.

### 2. Write it

Create `src/sql/sim/blog.rs`:

```rust
//! A workload: a blog, where each post counts its comments.

use std::collections::BTreeMap;

use super::{
    client::{Client, commit, execute, integer, to_key},
    model::{Failure, Key, at_commit},
    store::Db,
    workload::Workload,
};
use crate::{Result, store::MAIN_BRANCH};

pub struct Blog;

impl Workload for Blog {
    const SCHEMA: &[&str] = &[
        "CREATE TABLE posts (
             id INTEGER PRIMARY KEY AUTOINCREMENT, client INT NOT NULL, seq INT NOT NULL,
             comment_count INT NOT NULL
         )",
        "CREATE TABLE comments (
             client INT, seq INT, post INT NOT NULL REFERENCES posts (id),
             PRIMARY KEY (client, seq)
         )",
    ];

    async fn step(client: &mut Client<'_>) {
        match client.random.below(10) {
            0..2 => client.add_post().await,
            2..8 => client.add_comment().await,
            8 => client.collect_garbage().await,
            _ => client.check_rules::<Self>().await,
        }
    }

    async fn check_rules(db: &Db, branch: &str) -> Result<()> {
        let select = "SELECT p.id FROM posts p WHERE p.comment_count <> (
                          SELECT COUNT(*) FROM comments c WHERE c.post = p.id
                      )";
        let wrong = db.execute(branch, select, &[]).await?.rows;
        assert!(wrong.is_empty(), "posts with a wrong count: {wrong:?}");
        Ok(())
    }

    async fn read_items(db: &Db, branch: &str) -> Result<BTreeMap<Key, u32>> {
        let mut items = BTreeMap::new();
        for (kind, select) in [
            ("post", "SELECT client, seq FROM posts"),
            ("comment", "SELECT client, seq FROM comments"),
        ] {
            for row in db.execute(branch, select, &[]).await?.rows {
                let key = to_key(kind, &row);
                assert!(items.insert(key, 1).is_none(), "{key:?} exists twice");
            }
        }
        Ok(items)
    }
}

impl Client<'_> {
    /// One statement, which is its own transaction.
    async fn add_post(&mut self) {
        let key = self.new_key("post");
        let values = [integer(key.1), integer(key.2)];
        let insert = "INSERT INTO posts (client, seq, comment_count) VALUES (?, ?, 0)";
        self.change(key, None, Some(1), async || {
            let result = self.db.execute(MAIN_BRANCH, insert, &values).await;
            result.map(|_| ()).map_err(at_commit)
        })
        .await;
    }

    /// Several statements in one transaction.
    async fn add_comment(&mut self) {
        let key = self.new_key("comment");
        let skip = [integer(self.random.below(5) as u32)];
        self.change(key, None, Some(1), async || {
            let mut connection = self.db.connect(MAIN_BRANCH);
            execute(&mut connection, "BEGIN", &[]).await?;
            let select = "SELECT id FROM posts ORDER BY id DESC LIMIT 1 OFFSET ?";
            let rows = execute(&mut connection, select, &skip).await?;
            let Some(post) = rows.first().map(|row| row[0].clone()) else {
                return Err(Failure::NothingToDo);
            };
            let insert = "INSERT INTO comments VALUES (?, ?, ?)";
            let values = [integer(key.1), integer(key.2), post.clone()];
            execute(&mut connection, insert, &values).await?;
            let update = "UPDATE posts SET comment_count = comment_count + 1 WHERE id = ?";
            execute(&mut connection, update, &[post]).await?;
            commit(&mut connection).await
        })
        .await;
    }
}
```

The parts of `Workload`:

| | |
|---|---|
| `SCHEMA` | The tables, and the rows that are there from the beginning |
| `step` | One random thing that a client does |
| `check_rules` | Panics if a rule is broken. Clients call it too, while others are in the middle of a change |
| `read_items` | Everything that was added with `change`, with its version. If something is missing here, the simulation says it was lost |

And what `Client` has for them:

| | |
|---|---|
| `new_key(kind)` | The key for a new item |
| `pick(kind)` | An item of this client that certainly exists, to change or delete it |
| `change(key, before, after, attempt)` | Runs `attempt` until it has no conflict, and remembers what came out |
| `execute`, `commit` | Statements inside a transaction |
| `body(key, version)` | A text for a version, of 0 to 9,000 bytes, so that rows need more pages |
| `random` | Where every choice must come from |

To add, `before` is `None`. To delete, `after` is `None`. To update, both are versions: see
`change_note` in `bank.rs`.

### 3. Plug it in

In `src/sql/sim.rs`, next to the others:

```rust
mod blog;
use blog::Blog;

#[test]
fn simulate_blog() {
    let all = simulate_seeds::<Blog>(0..40);
    assert!(all.commits > 5_000 && all.conflicts > 500, "{all:?}");
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn simulate_blog_for_long() {
    for_long(|seed| {
        simulate::<Blog>(seed);
    });
}
```

Add it to `a_seed_always_gives_the_same_run` too, and `simulate_blog_for_long` to the list in
`.github/workflows/nightly.yml`.

### 4. Run it

```text
cargo test simulate_blog -- --nocapture
VISALDB_SIM_MINUTES=10 cargo test --release simulate_blog_for_long -- --ignored --nocapture
```

### 5. See that it can fail

A test that never failed proves little:

- **Look at the counts** that it prints, and let the test fail if they are too small. The first
  version of the queue had only 2 failed changes in 23,191 commits, as its rows were so small
  that nothing had to be read again. See
  [A test that did almost nothing](../lessons/006-test-that-does-nothing.md).
- **Break something on purpose**, such as leaving out the `UPDATE` above, and see that the rule
  notices it. Then break the database itself where the workload should notice it.

## Mistakes that are easy to make

- **Something random that is not from `client.random`**, such as the order of a `HashMap` or the
  time. Then a seed does not repeat. See
  [A seed that ran two ways](../lessons/022-a-seed-that-ran-two-ways.md).
- **A change in more than one transaction.** `change` can try again, and a crash can come
  between them. One `change` is one transaction.
- **A change without `change`.** Nobody then knows whether it must be there, so
  `read_items` must not return it.
- **`inside` and `at_commit` mixed up.** `execute` and `commit` choose the right one. A statement
  that is its own transaction, with `db.execute`, needs `at_commit`, as it can be saved although
  it failed.
- **`Ok` without a commit.** If there was nothing to change, return `Failure::NothingToDo`.

## When a seed fails

The output has `failed with VISALDB_SIM_SEED=...`. Repeat it with the test of that workload:

```text
VISALDB_SIM_SEED=<seed> cargo test --release simulate_blog_for_long -- --ignored --nocapture
```

A seed only repeats with the same code: any change to the workload or the database can make it do
something else. So note the commit too. Then find out whether the database or the workload is
wrong. It is the database if something that a client was told is not true, or if it breaks what
[sql.md](../sql.md) promises.

## What it does not test

- **Several threads**, as all clients run in one. Others only continue where the code waits, so
  what happens between two `await`s is never interrupted. The turns for the local log are such
  a case: nobody ever has to wait for them here. `src/sql/sim/threads.rs` lets real threads
  move money in the same bank, without failures. No seed can repeat what it finds.
- **The disk cache.**
- **A restore of main itself, and changes to other branches.** The simulation of the store tests
  them, with one change at a time.
- **A killed process**, which `cli/tests/crash.rs` tests, and **damaged bytes**.
