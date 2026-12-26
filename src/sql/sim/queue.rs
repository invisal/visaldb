//! A workload: a queue of jobs in a table, as many programs have one. Clients add jobs, and
//! take the most important one, all at the same time.
//!
//! Taking a job deletes it, and adds a row to `done` in the same transaction. So each job is
//! in exactly one of the two tables.

use std::{cell::Cell, collections::BTreeMap};

use super::{
    client::{Client, body, commit, execute, integer, to_integer, to_key},
    model::{Failure, Key, at_commit},
    store::Db,
    workload::Workload,
};
use crate::{Result, store::MAIN_BRANCH};

pub struct Queue;

impl Workload for Queue {
    const SCHEMA: &[&str] = &[
        "CREATE TABLE jobs (
             id INTEGER PRIMARY KEY AUTOINCREMENT, client INT NOT NULL, seq INT NOT NULL,
             priority INT NOT NULL, body TEXT NOT NULL
         )",
        "CREATE INDEX by_priority ON jobs (priority DESC, id)",
        // Without a unique key for the job, so that the database cannot hide that two clients
        // took the same one.
        "CREATE TABLE done (
             client INT, seq INT, job_client INT NOT NULL, job_seq INT NOT NULL,
             PRIMARY KEY (client, seq)
         )",
    ];

    async fn step(client: &mut Client<'_>) {
        match client.random.below(10) {
            0..4 => client.add_job().await,
            4..8 => client.take_job().await,
            8 => client.collect_garbage().await,
            _ => client.check_rules::<Self>().await,
        }
    }

    /// No job is done twice, or done and still in the queue.
    async fn check_rules(db: &Db, branch: &str) -> Result<()> {
        let select = "SELECT client, seq, COUNT(*) FROM (
                          SELECT client, seq FROM jobs
                          UNION ALL SELECT job_client, job_seq FROM done
                      ) AS both_tables GROUP BY client, seq HAVING COUNT(*) > 1";
        let twice = db.execute(branch, select, &[]).await?.rows;
        assert!(twice.is_empty(), "jobs that are there twice: {twice:?}");
        Ok(())
    }

    async fn read_items(db: &Db, branch: &str) -> Result<BTreeMap<Key, u32>> {
        let mut items = BTreeMap::new();
        let jobs = "SELECT client, seq, body FROM jobs";
        for row in db.execute(branch, jobs, &[]).await?.rows {
            let key = to_key("job", &row);
            assert!(row[2] == body(key, key.2), "{key:?} has the wrong text");
            items.insert(key, 1);
        }
        let done = "SELECT client, seq, job_client, job_seq FROM done";
        for row in db.execute(branch, done, &[]).await?.rows {
            items.insert(to_key("done", &row), 1);
            // A job stays the same item when it is done, so it can never disappear.
            items.insert(to_key("job", &row[2..]), 1);
        }
        Ok(items)
    }
}

impl Client<'_> {
    async fn add_job(&mut self) {
        let key = self.new_key("job");
        let priority = self.random.below(5) as u32;
        let values = [
            integer(key.1),
            integer(key.2),
            integer(priority),
            body(key, key.2),
        ];
        let insert = "INSERT INTO jobs (client, seq, priority, body)
                      VALUES (?, ?, ?, ?) RETURNING id";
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

    async fn take_job(&mut self) {
        let key = self.new_key("done");
        // Not always the first, or nearly all of them would conflict.
        let skip = integer(self.random.below(4) as u32);
        self.change(key, None, Some(1), async || {
            let mut connection = self.db.connect(MAIN_BRANCH);
            execute(&mut connection, "BEGIN", &[]).await?;
            let select = "SELECT id, client, seq, body FROM jobs
                          ORDER BY priority DESC, id LIMIT 1 OFFSET ? FOR UPDATE";
            let rows = execute(&mut connection, select, std::slice::from_ref(&skip)).await?;
            let Some([id, job_client, job_seq, text]) = rows.first().map(|row| &row[..]) else {
                return Err(Failure::NothingToDo);
            };
            let job = to_key("job", &rows[0][1..]);
            assert!(*text == body(job, job.2), "{job:?} has the wrong text");
            let delete = "DELETE FROM jobs WHERE id = ? RETURNING id";
            let deleted = execute(&mut connection, delete, std::slice::from_ref(id)).await?;
            assert_eq!(deleted.len(), 1, "a job that was just there");
            let insert = "INSERT INTO done VALUES (?, ?, ?, ?)";
            let values = [
                integer(key.1),
                integer(key.2),
                job_client.clone(),
                job_seq.clone(),
            ];
            execute(&mut connection, insert, &values).await?;
            commit(&mut connection).await
        })
        .await;
    }
}
