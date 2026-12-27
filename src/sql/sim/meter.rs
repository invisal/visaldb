//! A workload: readings in a time series, which only come. The simulated database seals after
//! a few rows, so most rows are moved into blocks while clients add others, and while the
//! server crashes.
//!
//! A reading is never changed, so it is there exactly once from the moment it was confirmed,
//! wherever it is.

use std::collections::BTreeMap;

use super::{
    client::{Client, integer, to_integer, to_key},
    model::{Key, at_commit},
    store::Db,
    workload::Workload,
};
use crate::{
    Result,
    relational::{Timestamp, Value},
    store::MAIN_BRANCH,
};

pub struct Meter;

/// What a reading says. It depends on the key only, so a reading with the values of another
/// is noticed.
fn note(key: Key) -> Value {
    Value::Text(format!("{}/{}", key.1, key.2))
}

impl Workload for Meter {
    const SCHEMA: &[&str] = &["CREATE TIMESERIES TABLE readings (
             client BIGINT, time TIMESTAMPTZ, seq BIGINT NOT NULL, level REAL, note TEXT,
             SERIES (client, time)
         )"];

    async fn step(client: &mut Client<'_>) {
        match client.random.below(10) {
            0..7 => client.add_reading().await,
            7 => client.collect_garbage().await,
            _ => client.check_rules::<Self>().await,
        }
    }

    /// No reading is there twice, in the tree and in a block or in two blocks. And the seals
    /// say how many rows they have: the first number comes from them, the second from the
    /// rows.
    async fn check_rules(db: &Db, branch: &str) -> Result<()> {
        let select = "SELECT client, seq, count(*) FROM readings
                      GROUP BY client, seq HAVING count(*) > 1";
        let twice = db.execute(branch, select, &[]).await?.rows;
        assert!(twice.is_empty(), "readings that are there twice: {twice:?}");
        // In one transaction, so that both are of the same moment.
        let mut connection = db.connect(branch);
        connection.execute("BEGIN", &[]).await?;
        let counted = connection
            .execute("SELECT count(*) FROM readings", &[])
            .await?;
        let read = connection
            .execute("SELECT count(seq) FROM readings", &[])
            .await?;
        // Some queries are answered from the columns of a block, or from a few of its rows.
        // The second of each pair asks the same of every row, one after the other, which
        // `seq + 0` makes it do.
        let pairs = [
            (
                "sums on columns",
                "SELECT client, count(*), sum(seq), max(seq), avg(level) FROM readings
                 GROUP BY client ORDER BY client",
                "SELECT client, count(*), sum(seq), max(seq), avg(level) FROM readings
                 WHERE seq + 0 >= 0 GROUP BY client ORDER BY client",
            ),
            (
                "groups by time",
                "SELECT time_bucket('1 minute', time) AS b, count(*), max(seq) FROM readings
                 GROUP BY b ORDER BY b",
                "SELECT time_bucket('1 minute', time) AS b, count(*), max(seq) FROM readings
                 WHERE seq + 0 >= 0 GROUP BY b ORDER BY b",
            ),
            (
                "a condition on a column",
                "SELECT count(*), sum(seq) FROM readings WHERE seq > 5 AND level <= 10.0",
                "SELECT count(*), sum(seq) FROM readings WHERE seq + 0 > 5 AND level <= 10.0",
            ),
            (
                "the last row of each series",
                "SELECT DISTINCT ON (client) client, time, seq FROM readings
                 ORDER BY client, time DESC, seq DESC",
                "SELECT DISTINCT ON (client) client, time, seq FROM readings
                 WHERE seq + 0 >= 0 ORDER BY client, time DESC, seq DESC",
            ),
        ];
        for (what, fast, slow) in pairs {
            let fast = connection.execute(fast, &[]).await?;
            let slow = connection.execute(slow, &[]).await?;
            assert!(
                fast.rows == slow.rows,
                "{what}: {:?} and {:?}",
                fast.rows,
                slow.rows
            );
        }
        connection.execute("COMMIT", &[]).await?;
        assert_eq!(
            counted.rows, read.rows,
            "the seals count other rows than they have"
        );
        Ok(())
    }

    async fn read_items(db: &Db, branch: &str) -> Result<BTreeMap<Key, u32>> {
        let mut items = BTreeMap::new();
        let select = "SELECT client, seq, note, level FROM readings";
        for row in db.execute(branch, select, &[]).await?.rows {
            let key = to_key("reading", &row);
            assert!(row[2] == note(key), "{key:?} has the wrong note");
            assert!(
                row[3] == Value::Real(f64::from(key.2) / 4.0),
                "{key:?} has the wrong level"
            );
            let before = items.insert(key, 1);
            assert!(before.is_none(), "{key:?} is there twice");
        }
        // One series is found through the entries of the seals, and must have the same rows.
        for client in 0..4 {
            let select = "SELECT count(*) FROM readings WHERE client = ? AND seq >= 0";
            let found = db.execute(branch, select, &[integer(client)]).await?.rows;
            let all = items.keys().filter(|key| key.1 == client).count();
            assert_eq!(
                to_integer(&found[0][0]),
                all as i64,
                "the rows of client {client}"
            );
        }
        Ok(items)
    }
}

impl Client<'_> {
    async fn add_reading(&mut self) {
        let key = self.new_key("reading");
        // Not in the order of the time, and several at the same time.
        let seconds = i64::from(key.2 / 3 * 10) - self.random.below(100) as i64;
        let time = Timestamp::new((1_700_000_000 + seconds) * 1_000_000).unwrap();
        let values = [
            integer(key.1),
            Value::Instant(time),
            integer(key.2),
            Value::Real(f64::from(key.2) / 4.0),
            note(key),
        ];
        let insert = "INSERT INTO readings VALUES (?, ?, ?, ?, ?)";
        self.change(key, None, Some(1), async || {
            let result = self.db.execute(MAIN_BRANCH, insert, &values).await;
            result.map(|_| ()).map_err(at_commit)
        })
        .await;
    }
}
