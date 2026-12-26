//! A workload: clients move money between accounts, write notes, and change the schema.
//!
//! Money only moves, so its sum never changes. A trigger counts what moved. Each transfer and each note belongs to one
//! client, which knows what must have become of it.

use std::{cell::RefCell, collections::BTreeMap};

use super::{
    super::Connection,
    client::{Client, body, commit, execute, integer, to_integer, to_key},
    model::{Attempt, Key, at_commit},
    store::{Db, Store},
    workload::Workload,
};
use crate::{
    Error, Result,
    relational::{Decimal, Value},
    store::{MAIN_BRANCH, s3::sim::is_simulated},
};

pub const ACCOUNTS: i64 = 6;
/// The balance of each account at the beginning, in cents.
const START: i64 = 10_000;

/// Changes that are not checked for themselves, but must not disturb anything else.
const OTHERS: [&str; 28] = [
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
    // The same functions again: a transfer that runs the old one at the same time has a conflict.
    COUNT_ENTRIES,
    KEEP,
    // With this, rows change one after the other.
    "CREATE TRIGGER extra5 BEFORE INSERT OR UPDATE OR DELETE ON notes
         FOR EACH ROW EXECUTE FUNCTION keep()",
    "DROP TRIGGER extra5 ON notes",
    "ALTER TABLE notes DISABLE TRIGGER USER",
    "ALTER TABLE notes ENABLE TRIGGER USER",
];

const COUNT_ENTRIES: &str = "CREATE OR REPLACE FUNCTION count_entries() RETURNS trigger
    LANGUAGE plpgsql AS $$
    BEGIN
        IF TG_OP = 'DELETE' THEN
            UPDATE totals SET moved = moved - OLD.amount, entries = entries - 1
                WHERE account = OLD.account;
        ELSE
            UPDATE totals SET moved = moved + NEW.amount, entries = entries + 1
                WHERE account = NEW.account;
        END IF;
        RETURN NULL;
    END $$";

const KEEP: &str = "CREATE OR REPLACE FUNCTION keep() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN
        IF TG_OP = 'DELETE' THEN RETURN OLD; END IF;
        RETURN NEW;
    END $$";

pub struct Bank;

impl Workload for Bank {
    const SCHEMA: &[&str] = &[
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
        "CREATE TABLE totals (
             account INT PRIMARY KEY, moved DECIMAL(12, 2) NOT NULL, entries INT NOT NULL
         )",
        "INSERT INTO totals SELECT id, 0, 0 FROM accounts",
        COUNT_ENTRIES,
        KEEP,
        "CREATE TRIGGER entries_count AFTER INSERT OR DELETE ON entries
             FOR EACH ROW EXECUTE FUNCTION count_entries()",
    ];

    async fn step(client: &mut Client<'_>) {
        match client.random.below(12) {
            0..4 => client.transfer().await,
            4 => client.undo_transfer().await,
            5 | 6 => client.add_note().await,
            7 | 8 => client.change_note().await,
            9 if client.id < 3 => client.change_others().await,
            10 => client.collect_garbage().await,
            _ => client.check_rules::<Self>().await,
        }
    }

    async fn check_rules(db: &Db) -> Result<()> {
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
        // What the trigger counted, also for the entries that a foreign key deleted.
        let select = "SELECT t.account, t.moved, t.entries, SUM(e.amount), COUNT(e.id)
                      FROM totals t LEFT JOIN entries e ON e.account = t.account
                      GROUP BY t.account, t.moved, t.entries";
        let result = db.execute(MAIN_BRANCH, select, &[]).await?;
        assert_eq!(result.rows.len(), ACCOUNTS as usize);
        for row in &result.rows {
            let moved = match &row[3] {
                Value::Null => 0,
                sum => to_cents(sum),
            };
            assert_eq!(to_cents(&row[1]), moved, "total of account {:?}", row[0]);
            assert_eq!(row[2], row[4], "entries of account {:?}", row[0]);
        }
        Ok(())
    }

    async fn read_items(db: &Db) -> Result<BTreeMap<Key, u32>> {
        let mut items = BTreeMap::new();
        let select = "SELECT client, seq, (
                          SELECT COUNT(*) FROM entries e WHERE e.client = t.client AND e.seq = t.seq
                      ) FROM transfers t";
        for row in db.execute(MAIN_BRANCH, select, &[]).await?.rows {
            let key = to_key("transfer", &row);
            assert_eq!(row[2], Value::Integer(2), "entries of {key:?}");
            items.insert(key, 1);
        }
        let select = "SELECT client, seq, body, version FROM notes";
        for row in db.execute(MAIN_BRANCH, select, &[]).await?.rows {
            let key = to_key("note", &row);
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
}

impl Client<'_> {
    async fn transfer(&mut self) {
        let key = self.new_key("transfer");
        let from = 1 + self.random.below(ACCOUNTS as usize) as i64;
        let to = 1 + self.random.below(ACCOUNTS as usize) as i64;
        let amount = 1 + self.random.below(5_000) as i64;
        let own = [integer(key.1), integer(key.2)];
        let numbers = RefCell::new(Vec::new());
        let is_saved = self
            .change(key, None, Some(1), async || {
                *numbers.borrow_mut() = transfer(self.db, &own, from, to, amount).await?;
                Ok(())
            })
            .await;
        if is_saved {
            for number in numbers.into_inner() {
                self.model.borrow_mut().add_number(number);
            }
        }
    }

    async fn undo_transfer(&mut self) {
        let Some((key, before)) = self.pick("transfer") else {
            return;
        };
        let own = [integer(key.1), integer(key.2)];
        self.change(key, before, None, async || {
            undo_transfer(self.db, &own).await
        })
        .await;
    }

    async fn add_note(&mut self) {
        let key = self.new_key("note");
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
        let Some((key, before)) = self.pick("note") else {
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
                | Error::TriggerExists { .. }
                | Error::TriggerNotFound { .. }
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
}

/// Moves money in one transaction. `own` is the client and its number for it. Returns the
/// numbers of the two entries.
pub async fn transfer(
    db: &Db,
    own: &[Value; 2],
    from: i64,
    to: i64,
    amount: i64,
) -> Attempt<Vec<i64>> {
    let mut connection = db.connect(MAIN_BRANCH);
    execute(&mut connection, "BEGIN", &[]).await?;
    let insert = "INSERT INTO transfers VALUES (?, ?)";
    execute(&mut connection, insert, own).await?;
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
    commit(&mut connection).await?;
    Ok(rows.iter().map(|row| to_integer(&row[0])).collect())
}

/// Moves the money of a transfer back, and deletes it.
pub async fn undo_transfer(db: &Db, own: &[Value; 2]) -> Attempt<()> {
    let mut connection = db.connect(MAIN_BRANCH);
    execute(&mut connection, "BEGIN", &[]).await?;
    let select = "SELECT account, amount FROM entries WHERE client = ? AND seq = ?";
    let rows = execute(&mut connection, select, own).await?;
    assert_eq!(rows.len(), 2, "entries of {own:?}");
    for row in rows {
        add(&mut connection, to_integer(&row[0]), -to_cents(&row[1])).await?;
    }
    // This deletes the entries too.
    let delete = "DELETE FROM transfers WHERE client = ? AND seq = ?";
    execute(&mut connection, delete, own).await?;
    commit(&mut connection).await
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

fn cents(value: i64) -> Value {
    Value::Decimal(Decimal::new(value, 2))
}

fn to_cents(value: &Value) -> i64 {
    match value {
        Value::Decimal(value) => {
            value.with_scale(2).expect("two digits are enough").digits() as i64
        }
        other => panic!("{other:?} is not a decimal"),
    }
}
