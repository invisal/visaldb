//! A workload: a queue table. Clients add messages and take them with `TAKE`, all at the
//! same time.
//!
//! A message that is done is deleted, and a row is added to `done` in the same transaction.
//! So each message is in exactly one of the two tables, as in `queue`, which does the same
//! with a normal table.

use std::{cell::Cell, collections::BTreeMap};

use super::{
    client::{Client, body, commit, execute, integer, to_integer, to_key},
    model::{Attempt, Failure, Key, at_commit, inside},
    store::Db,
    workload::Workload,
};
use crate::{Error, Result, relational::Value, store::MAIN_BRANCH};

pub struct Inbox;

/// Where the columns of a message are in what `TAKE` returns.
const ATTEMPTS: usize = 2;
const CLIENT: usize = 3;
const BODY: usize = 5;
const RECEIPT: usize = 6;

/// How many times a message can be taken before it is dead.
const RETRY: i64 = 4;

impl Workload for Inbox {
    const SCHEMA: &[&str] = &[
        // A short lease, so that messages whose worker gave up come back during the run.
        "CREATE QUEUE TABLE jobs (client INT NOT NULL, seq INT NOT NULL, body TEXT NOT NULL)
         LEASE 1 SECONDS RETRY 4",
        // Without a unique key for the message, so that the database cannot hide that two
        // clients took the same one.
        "CREATE TABLE done (
             client INT, seq INT, job_client INT NOT NULL, job_seq INT NOT NULL,
             PRIMARY KEY (client, seq)
         )",
    ];

    async fn step(client: &mut Client<'_>) {
        match client.random.below(10) {
            0..4 => client.add_message().await,
            4..6 => client.take_and_finish().await,
            6..8 => client.take_then_finish().await,
            8 => client.collect_garbage().await,
            _ => client.check_rules::<Self>().await,
        }
    }

    /// No message is done twice, done and still in the queue, or in the queue twice. And none
    /// was taken more often than the queue allows.
    async fn check_rules(db: &Db, branch: &str) -> Result<()> {
        let select = "SELECT client, seq, COUNT(*) FROM (
                          SELECT client, seq FROM jobs
                          UNION ALL SELECT job_client, job_seq FROM done
                      ) AS both_tables GROUP BY client, seq HAVING COUNT(*) > 1";
        let twice = db.execute(branch, select, &[]).await?.rows;
        assert!(twice.is_empty(), "messages that are there twice: {twice:?}");
        let select = "SELECT id, COUNT(*) FROM jobs GROUP BY id HAVING COUNT(*) > 1";
        let twice = db.execute(branch, select, &[]).await?.rows;
        assert!(
            twice.is_empty(),
            "numbers that two messages have: {twice:?}"
        );
        let select = format!("SELECT id, attempts FROM jobs WHERE attempts > {RETRY}");
        let many = db.execute(branch, &select, &[]).await?.rows;
        assert!(
            many.is_empty(),
            "messages that were taken too often: {many:?}"
        );
        Ok(())
    }

    async fn read_items(db: &Db, branch: &str) -> Result<BTreeMap<Key, u32>> {
        let mut items = BTreeMap::new();
        // Also those that someone holds, and the dead ones.
        let jobs = "SELECT client, seq, body FROM jobs";
        for row in db.execute(branch, jobs, &[]).await?.rows {
            let key = to_key("job", &row);
            assert!(row[2] == body(key, key.2), "{key:?} has the wrong text");
            items.insert(key, 1);
        }
        let done = "SELECT client, seq, job_client, job_seq FROM done";
        for row in db.execute(branch, done, &[]).await?.rows {
            items.insert(to_key("done", &row), 1);
            // A message stays the same item when it is done, so it can never disappear.
            items.insert(to_key("job", &row[2..]), 1);
        }
        Ok(items)
    }
}

impl Client<'_> {
    async fn add_message(&mut self) {
        let key = self.new_key("job");
        let values = [integer(key.1), integer(key.2), body(key, key.2)];
        let insert = "INSERT INTO jobs (client, seq, body) VALUES (?, ?, ?) RETURNING id";
        let id = Cell::new(0);
        let is_saved = self
            .change(key, None, Some(1), async || {
                let result = self.db.execute(MAIN_BRANCH, insert, &values).await;
                id.set(to_integer(&result.map_err(at_commit)?.rows[0][0]));
                Ok(())
            })
            .await;
        if is_saved {
            self.model.borrow_mut().add_number(id.get());
        }
    }

    /// Takes a message and finishes it in one transaction, which holds the message until
    /// its end.
    async fn take_and_finish(&mut self) {
        let key = self.new_key("done");
        self.change(key, None, Some(1), async || {
            let mut connection = self.db.connect(MAIN_BRANCH);
            execute(&mut connection, "BEGIN", &[]).await?;
            let taken = execute(&mut connection, "TAKE 1 FROM jobs", &[]).await?;
            let Some(message) = taken.first() else {
                return Err(Failure::NothingToDo);
            };
            check_message(message);
            let delete = "DELETE FROM jobs WHERE receipt = ? RETURNING id";
            let receipt = std::slice::from_ref(&message[RECEIPT]);
            let deleted = execute(&mut connection, delete, receipt).await?;
            assert_eq!(deleted.len(), 1, "a message that was just taken");
            let insert = "INSERT INTO done VALUES (?, ?, ?, ?)";
            let values = done_values(key, message);
            execute(&mut connection, insert, &values).await?;
            commit(&mut connection).await
        })
        .await;
    }

    /// Takes a message in one commit, and finishes it in another, as a worker does that
    /// works for long. Others continue in between, and the lease can end.
    async fn take_then_finish(&mut self) {
        let key = self.new_key("done");
        self.change(key, None, Some(1), async || {
            let taken = self.db.execute(MAIN_BRANCH, "TAKE 1 FROM jobs", &[]).await;
            let taken = match taken {
                Ok(taken) => taken.rows,
                Err(error @ Error::Conflict { .. }) => return Err(inside(error)),
                // Whether it was taken is not known, and either is fine: the message is
                // there, now or when the lease is over.
                Err(Error::CommitUnknown) => return Err(Failure::NothingToDo),
                Err(error) if self.can_happen(&error) => return Err(Failure::NothingToDo),
                Err(error) => panic!("TAKE: {error}"),
            };
            let Some(message) = taken.first() else {
                return Err(Failure::NothingToDo);
            };
            check_message(message);
            finish(self.db, key, message).await
        })
        .await;
    }
}

/// Deletes a message that was taken before, if its receipt still finds it.
async fn finish(db: &Db, key: Key, message: &[Value]) -> Attempt<()> {
    let mut connection = db.connect(MAIN_BRANCH);
    execute(&mut connection, "BEGIN", &[]).await?;
    let delete = "DELETE FROM jobs WHERE receipt = ? RETURNING id";
    let receipt = std::slice::from_ref(&message[RECEIPT]);
    let deleted = execute(&mut connection, delete, receipt).await?;
    match deleted.len() {
        // Too late: the lease is over, and someone else has the message.
        0 => return Err(Failure::NothingToDo),
        1 => assert!(
            deleted[0][0] == message[0],
            "the message of another receipt"
        ),
        _ => panic!("a receipt found {} messages", deleted.len()),
    }
    let insert = "INSERT INTO done VALUES (?, ?, ?, ?)";
    execute(&mut connection, insert, &done_values(key, message)).await?;
    commit(&mut connection).await
}

fn check_message(message: &[Value]) {
    let job = to_key("job", &message[CLIENT..]);
    assert!(
        message[BODY] == body(job, job.2),
        "{job:?} has the wrong text"
    );
    let attempts = to_integer(&message[ATTEMPTS]);
    assert!(
        (1..=RETRY).contains(&attempts),
        "{job:?} was taken {attempts} times"
    );
}

fn done_values(key: Key, message: &[Value]) -> [Value; 4] {
    [
        integer(key.1),
        integer(key.2),
        message[CLIENT].clone(),
        message[CLIENT + 1].clone(),
    ]
}
