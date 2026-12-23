//! What the clients do: they move money between accounts, and write notes.
//!
//! Money only moves, so its sum never changes. Each transfer and each note belongs to one
//! client, which knows what must have become of it.

use std::{cell::RefCell, collections::BTreeMap};

use super::{
    super::Connection,
    client::{Client, commit, execute},
    model::{Attempt, Key, Kind, at_commit},
    store::{Db, Store, let_others_continue},
};
use crate::{
    Error, Result,
    btree::collect_garbage,
    relational::{Decimal, Value},
    store::{MAIN_BRANCH, s3::sim::is_simulated},
};

const ACCOUNTS: i64 = 6;
/// The balance of each account at the beginning, in cents.
const START: i64 = 10_000;

pub const SCHEMA: [&str; 7] = [
    "CREATE TABLE accounts (
         id INTEGER PRIMARY KEY, name VARCHAR(20) NOT NULL UNIQUE, balance DECIMAL(12, 2) NOT NULL,
         CHECK (balance IS NOT NULL AND id IN (1, 2, 3, 4, 5, 6))
     )",
    "CREATE TABLE transfers (client INT, seq INT, PRIMARY KEY (client, seq))",
    "CREATE TABLE entries (
         id INTEGER PRIMARY KEY AUTOINCREMENT, client INT NOT NULL, seq INT NOT NULL,
         account INT NOT NULL REFERENCES accounts (id), amount DECIMAL(12, 2) NOT NULL,
         FOREIGN KEY (client, seq) REFERENCES transfers (client, seq) ON DELETE CASCADE
     )",
    "CREATE INDEX by_amount ON entries (account, amount DESC)",
    "CREATE TABLE notes (
         client INT NOT NULL, seq INT NOT NULL, version INT NOT NULL, body TEXT NOT NULL
     )",
    "CREATE INDEX by_version ON notes ((version + 1) DESC, client) WHERE version % 3 <> 1",
    "INSERT INTO accounts VALUES (1, 'a', 100), (2, 'b', 100), (3, 'c', 100), (4, 'd', 100),
         (5, 'e', 100), (6, 'f', 100)",
];

/// Changes that are not checked for themselves, but must not disturb anything else.
const OTHERS: [&str; 22] = [
    "CREATE INDEX extra1 ON notes ((version % 5), seq DESC)",
    "DROP INDEX extra1",
    "CREATE UNIQUE INDEX extra2 ON notes (seq, client)",
    "DROP INDEX extra2",
    "CREATE INDEX extra3 ON entries ((amount * 2) DESC, account)",
    "DROP INDEX extra3",
    "CREATE UNIQUE INDEX extra4 ON entries (client, seq, account) WHERE amount > 0",
    "DROP INDEX extra4",
    "CREATE TABLE extra (id INTEGER PRIMARY KEY AUTOINCREMENT, a TEXT UNIQUE)",
    "INSERT INTO extra (a) SELECT name FROM accounts",
    "DELETE FROM extra",
    "DROP TABLE extra",
    // Transfers change these rows all the time.
    "ALTER TABLE accounts ADD COLUMN IF NOT EXISTS city TEXT DEFAULT 'pp'",
    "ALTER TABLE accounts ADD IF NOT EXISTS level INT NOT NULL DEFAULT 1, ADD IF NOT EXISTS x INT",
    "ALTER TABLE extra ADD b DECIMAL(5, 2) NOT NULL DEFAULT 1.5",
    // Like a dump of PostgreSQL, which adds the keys after the rows.
    "CREATE TABLE late (seq INT, client INT, day DATE DEFAULT CURRENT_DATE, at TIMESTAMPTZ DEFAULT now())",
    "INSERT INTO late (client, seq) SELECT client, seq FROM transfers",
    "ALTER TABLE late ADD PRIMARY KEY (client, seq)",
    "ALTER TABLE late ADD CONSTRAINT late1 UNIQUE (seq, client)",
    "ALTER TABLE late ADD CONSTRAINT late2 FOREIGN KEY (client, seq) REFERENCES transfers ON DELETE CASCADE",
    "ALTER TABLE late ADD CONSTRAINT late3 CHECK (seq >= 0 AND client >= 0)",
    "DROP TABLE late",
];

impl Client<'_> {
    pub async fn work(mut self) {
        loop {
            let_others_continue().await;
            match self.random.below(12) {
                0..4 => self.transfer().await,
                4 => self.undo_transfer().await,
                5 | 6 => self.add_note().await,
                7 | 8 => self.change_note().await,
                9 if self.id < 3 => self.change_others().await,
                10 => self.collect_garbage().await,
                _ => self.read().await,
            }
        }
    }

    async fn transfer(&mut self) {
        let key = self.model.borrow_mut().new_key(Kind::Transfer, self.id);
        let from = 1 + self.random.below(ACCOUNTS as usize) as i64;
        let to = 1 + self.random.below(ACCOUNTS as usize) as i64;
        let amount = 1 + self.random.below(5_000) as i64;
        let own = [integer(key.1), integer(key.2)];
        let numbers = RefCell::new(Vec::new());
        let is_saved = self
            .change(key, None, Some(1), async || {
                let mut connection = self.db.connect(MAIN_BRANCH);
                execute(&mut connection, "BEGIN", &[]).await?;
                let insert = "INSERT INTO transfers VALUES (?, ?)";
                execute(&mut connection, insert, &own).await?;
                for (account, amount) in [(from, -amount), (to, amount)] {
                    add(&mut connection, account, amount).await?;
                }
                let insert = "INSERT INTO entries (client, seq, account, amount)
                              VALUES (?1, ?2, ?3, ?4), (?1, ?2, ?5, ?6) RETURNING id";
                let [client, seq] = own.clone();
                let values = [
                    client,
                    seq,
                    Value::Integer(from),
                    cents(-amount),
                    Value::Integer(to),
                    cents(amount),
                ];
                let rows = execute(&mut connection, insert, &values).await?;
                *numbers.borrow_mut() = rows.iter().map(|row| to_integer(&row[0])).collect();
                commit(&mut connection).await
            })
            .await;
        if is_saved {
            for number in numbers.into_inner() {
                let is_new = self.model.borrow_mut().numbers.insert(number);
                assert!(is_new, "number {number} was given out twice");
            }
        }
    }

    async fn undo_transfer(&mut self) {
        let picked = self
            .model
            .borrow()
            .pick(Kind::Transfer, self.id, &mut self.random);
        let Some((key, before)) = picked else {
            return;
        };
        let own = [integer(key.1), integer(key.2)];
        self.change(key, before, None, async || {
            let mut connection = self.db.connect(MAIN_BRANCH);
            execute(&mut connection, "BEGIN", &[]).await?;
            let select = "SELECT account, amount FROM entries WHERE client = ? AND seq = ?";
            let rows = execute(&mut connection, select, &own).await?;
            assert_eq!(rows.len(), 2, "entries of {key:?}");
            for row in rows {
                add(&mut connection, to_integer(&row[0]), -to_cents(&row[1])).await?;
            }
            // This deletes the entries too.
            let delete = "DELETE FROM transfers WHERE client = ? AND seq = ?";
            execute(&mut connection, delete, &own).await?;
            commit(&mut connection).await
        })
        .await;
    }

    async fn add_note(&mut self) {
        let key = self.model.borrow_mut().new_key(Kind::Note, self.id);
        let version = self.random.below(1_000) as u32;
        let values = [
            integer(key.1),
            integer(key.2),
            integer(version),
            body(key, version),
        ];
        let insert = "INSERT INTO notes VALUES (?, ?, ?, ?)";
        self.change(key, None, Some(version), async || {
            let result = self.db.execute(MAIN_BRANCH, insert, &values).await;
            result.map(|_| ()).map_err(at_commit)
        })
        .await;
    }

    async fn change_note(&mut self) {
        let picked = self
            .model
            .borrow()
            .pick(Kind::Note, self.id, &mut self.random);
        let Some((key, before)) = picked else {
            return;
        };
        let own = [integer(key.1), integer(key.2)];
        let version = self.random.below(1_000) as u32;
        let (sql, values, after) = match self.random.below(3) {
            0 => (
                "DELETE FROM notes WHERE client = ? AND seq = ?",
                own.to_vec(),
                None,
            ),
            _ => {
                let update = "UPDATE notes SET version = ?3, body = ?4
                              WHERE client = ?1 AND seq = ?2";
                let values = [&own[..], &[integer(version), body(key, version)]].concat();
                (update, values, Some(version))
            }
        };
        self.change(key, before, after, async || {
            let result = self.db.execute(MAIN_BRANCH, sql, &values).await;
            let result = result.map_err(at_commit)?;
            assert_eq!(result.changes, 1, "{key:?}: {sql}");
            Ok(())
        })
        .await;
    }

    async fn change_others(&mut self) {
        let sql = OTHERS[self.random.below(OTHERS.len())];
        match self.db.execute(MAIN_BRANCH, sql, &[]).await {
            Ok(_)
            | Err(
                Error::IndexExists(_)
                | Error::IndexNotFound(_)
                | Error::TableExists(_)
                | Error::TableNotFound(_)
                | Error::ColumnExists(_)
                | Error::Conflict { .. }
                | Error::CommitUnknown,
            ) => {}
            Err(Error::DuplicateValue(_)) if sql.starts_with("INSERT") => {}
            // It can have the rows twice, the key already, or rows whose parents are gone.
            Err(
                Error::DuplicateValue(_)
                | Error::DuplicateKey(_)
                | Error::MissingParent { .. }
                | Error::InvalidTable(_),
            ) if sql.contains(" late ") => {}
            Err(error) if is_simulated(&error) => {}
            Err(error) => panic!("{sql}: {error}"),
        }
    }

    /// The database does this by itself too, but only when there is more to collect.
    async fn collect_garbage(&mut self) {
        match collect_garbage(self.db.store()).await {
            Ok(_) | Err(Error::GcRunning) => {}
            Err(error) if is_simulated(&error) => {}
            Err(error) => panic!("{error}"),
        }
    }

    /// Others are in the middle of their changes, but nobody may see that.
    async fn read(&mut self) {
        match check_balances(self.db).await {
            Err(error) if !is_simulated(&error) => panic!("{error}"),
            _ => {}
        }
    }
}

async fn add(connection: &mut Connection<'_, Store>, account: i64, amount: i64) -> Attempt<()> {
    let update = "UPDATE accounts SET balance = balance + ? WHERE id = ?";
    execute(
        connection,
        update,
        &[cents(amount), Value::Integer(account)],
    )
    .await?;
    Ok(())
}

pub async fn check_balances(db: &Db) -> Result<()> {
    let select = "SELECT a.id, a.balance, SUM(e.amount)
                  FROM accounts a LEFT JOIN entries e ON e.account = a.id GROUP BY a.id, a.balance";
    let result = db.execute(MAIN_BRANCH, select, &[]).await?;
    assert_eq!(result.rows.len(), ACCOUNTS as usize);
    let mut total = 0;
    for row in &result.rows {
        let moved = match &row[2] {
            Value::Null => 0,
            sum => to_cents(sum),
        };
        assert_eq!(to_cents(&row[1]), START + moved, "account {:?}", row[0]);
        total += to_cents(&row[1]);
    }
    assert_eq!(total, START * ACCOUNTS);
    Ok(())
}

fn integer(value: u32) -> Value {
    Value::Integer(value.into())
}

fn cents(value: i64) -> Value {
    Value::Decimal(Decimal::new(value, 2))
}

fn to_integer(value: &Value) -> i64 {
    match value {
        Value::Integer(value) => *value,
        other => panic!("{other:?} is not a number"),
    }
}

fn to_cents(value: &Value) -> i64 {
    match value {
        Value::Decimal(value) => {
            value.with_scale(2).expect("two digits are enough").digits() as i64
        }
        other => panic!("{other:?} is not a decimal"),
    }
}

/// Some need no extra page, some one, and some several.
fn body(key: Key, version: u32) -> Value {
    let size = [0, 200, 1_500, 9_000][version as usize % 4];
    Value::Text(format!(
        "{version}/{}/{}/{}",
        key.1,
        key.2,
        "x".repeat(size)
    ))
}

/// Returns everything that the clients have added.
pub async fn read_items(db: &Db) -> Result<BTreeMap<Key, u32>> {
    let mut items = BTreeMap::new();
    let key = |kind, row: &[Value]| {
        let number = |value| u32::try_from(to_integer(value)).unwrap();
        (kind, number(&row[0]), number(&row[1]))
    };
    let select = "SELECT client, seq, (
                      SELECT COUNT(*) FROM entries e WHERE e.client = t.client AND e.seq = t.seq
                  ) FROM transfers t";
    for row in db.execute(MAIN_BRANCH, select, &[]).await?.rows {
        let key = key(Kind::Transfer, &row);
        assert_eq!(row[2], Value::Integer(2), "entries of {key:?}");
        items.insert(key, 1);
    }
    let select = "SELECT client, seq, body, version FROM notes";
    for row in db.execute(MAIN_BRANCH, select, &[]).await?.rows {
        let key = key(Kind::Note, &row);
        let Value::Text(text) = &row[2] else {
            panic!("{key:?} has no text");
        };
        let version = text.split('/').next().unwrap().parse().unwrap();
        assert_eq!(row[3], integer(version), "{key:?}");
        assert!(row[2] == body(key, version), "{key:?} has the wrong text");
        assert!(items.insert(key, version).is_none(), "{key:?} exists twice");
    }
    Ok(items)
}
