//! `KEEP`: a time series that deletes rows by their age. A row that is too old is gone for
//! every query from that moment, whether it is deleted already or not.

use std::time::SystemTime;

use super::{
    blocks::{Kind, Pair, all, seals, time},
    *,
};
use crate::test_util::{Random, for_long, with_seed};

/// Now, in seconds.
fn now() -> i64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.unwrap().as_secs() as i64
}

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

/// A time series that seals every 100 rows, in blocks of 10.
fn series(keep: &str) -> Db {
    let db = Database::new(MemoryStore::new()).with_seal_size(100, 10);
    let create = format!(
        "CREATE TIMESERIES TABLE s (dev BIGINT, time TIMESTAMPTZ, n INT, SERIES (dev, time)) {keep}"
    );
    run(&db, &create).unwrap_or_else(|error| panic!("{create}: {error}"));
    db
}

/// Adds rows whose numbers are `numbers`, one for each hour back from `newest`, which is in
/// hours before now. So the first is the newest.
fn add(db: &Db, numbers: std::ops::Range<i64>, newest: i64) {
    let start = now() - newest * HOUR - HOUR / 2;
    let first = numbers.start;
    let values: Vec<String> = numbers
        .map(|n| format!("({}, {}, {n})", n % 4, time(start - (n - first) * HOUR)))
        .collect();
    let insert = format!("INSERT INTO s VALUES {}", values.join(", "));
    run(db, &insert).unwrap_or_else(|error| panic!("{error}"));
}

/// Adds rows with these numbers, which are all half an hour old.
fn add_new(db: &Db, numbers: std::ops::Range<i64>) {
    let at = time(now() - HOUR / 2);
    let values: Vec<String> = numbers.map(|n| format!("({}, {at}, {n})", n % 4)).collect();
    let insert = format!("INSERT INTO s VALUES {}", values.join(", "));
    run(db, &insert).unwrap_or_else(|error| panic!("{error}"));
}

#[test]
fn the_ways_to_write_keep() {
    for keep in [
        "KEEP 30 DAYS",
        "keep 1 hour",
        "KEEP 1 HOURS;",
        "KEEP 2 weeks",
        "KEEP 18 Months",
        "KEEP 1000 YEARS",
        "KEEP 365000 DAYS",
        "KEEP FOREVER",
        "",
    ] {
        let db = series(keep);
        run(&db, "INSERT INTO s (dev, n) VALUES (1, 1)").unwrap();
        assert_eq!(rows(&db, "SELECT count(*) FROM s"), "1", "{keep}");
    }
    let example = "KEEP takes a whole number and HOURS, DAYS, WEEKS, MONTHS or YEARS";
    for keep in [
        "KEEP 0 DAYS",
        "KEEP -1 DAYS",
        "KEEP 30",
        "KEEP DAYS",
        "KEEP 30 MINUTES",
        "KEEP 1.5 DAYS",
        "KEEP '30 days'",
        "KEEP 1001 YEARS",
        "KEEP 366000 DAYS",
        "KEEP 99999999999 HOURS",
        "KEEP",
    ] {
        let db = Database::new(MemoryStore::new());
        let create = format!("CREATE TIMESERIES TABLE s (time TIMESTAMPTZ, SERIES (time)) {keep}");
        let found = error(&db, &create);
        assert!(found.contains(example), "{keep}: {found}");
        let db = series("");
        let found = error(&db, &format!("ALTER TABLE s {keep}"));
        assert!(found.contains(example), "{keep}: {found}");
    }
    // Something after it, and a table that is no time series.
    let db = Database::new(MemoryStore::new());
    for sql in [
        "CREATE TIMESERIES TABLE s (time TIMESTAMPTZ, SERIES (time)) KEEP 30 DAYS AND MORE",
        "CREATE TIMESERIES TABLE s (time TIMESTAMPTZ, SERIES (time)) KEEP 30 DAYS KEEP 3 DAYS",
        "CREATE TABLE t (time TIMESTAMPTZ) KEEP 30 DAYS",
    ] {
        assert!(run(&db, sql).is_err(), "{sql}");
    }
    run(&db, "CREATE TABLE t (time TIMESTAMPTZ)").unwrap();
    let found = error(&db, "ALTER TABLE t KEEP 30 DAYS");
    assert!(
        found.contains("t is no time series, so it keeps all its rows"),
        "{found}"
    );
    assert!(run(&db, "ALTER TABLE s KEEP 30 DAYS").is_err());
    run(&db, "ALTER TABLE IF EXISTS s KEEP 30 DAYS").unwrap();
    // The word is a name everywhere else.
    all(
        &db,
        &[
            "CREATE TABLE keep (keep INT)",
            "ALTER TABLE keep ADD COLUMN days INT",
        ],
    );
    assert_eq!(rows(&db, "SELECT keep, days FROM keep"), "");
}

#[test]
fn a_row_that_is_too_old_is_refused() {
    let db = series("KEEP 2 DAYS");
    let at = |seconds: i64| format!("INSERT INTO s VALUES (1, {}, 1)", time(now() - seconds));
    run(&db, &at(2 * DAY - HOUR)).unwrap();
    run(&db, &at(-10 * DAY)).unwrap();
    let found = error(&db, &at(2 * DAY + HOUR));
    assert_eq!(found, "this row is older than the 2 days that s keeps");
    // With others that are not, nothing is added.
    let both = format!(
        "INSERT INTO s VALUES (1, now(), 2), (1, {}, 3), (1, now(), 4)",
        time(now() - 3 * DAY)
    );
    assert!(error(&db, &both).contains("older than the 2 days"));
    assert_eq!(rows(&db, "SELECT count(*), sum(n) FROM s"), "2|2");
    all(&db, &["ALTER TABLE s KEEP 1 HOUR"]);
    assert_eq!(
        error(&db, &at(2 * HOUR)),
        "this row is older than the 1 hour that s keeps"
    );
    // Kept forever again, but not what was too old before.
    all(&db, &["ALTER TABLE s KEEP FOREVER"]);
    let found = error(&db, &at(2 * HOUR));
    assert!(found.starts_with("this row is from before 20"), "{found}");
    assert!(
        found.ends_with("+00, and s has no rows from before then any more"),
        "{found}"
    );
    run(&db, &at(HOUR / 2)).unwrap();
}

/// 250 rows of the last 250 hours: 200 in two seals, 50 in the tree.
fn hours() -> Db {
    let db = series("");
    // Oldest first, so that the oldest are in the first seal.
    add(&db, 150..250, 150);
    add(&db, 50..150, 50);
    add(&db, 0..50, 0);
    assert_eq!(seals(&db).len(), 2);
    assert_eq!(rows(&db, "SELECT count(*) FROM s"), "250");
    db
}

#[test]
fn rows_that_are_too_old_are_gone_wherever_they_are() {
    let db = hours();
    // Row n is n and a half hours old. In the tree: only some are too old.
    all(&db, &["ALTER TABLE s KEEP 30 HOURS"]);
    assert_eq!(
        rows(&db, "SELECT count(*), max(n), count(n) FROM s"),
        "30|29|30"
    );
    assert_eq!(rows(&db, "SELECT count(*) FROM s WHERE dev = 1"), "8");
    assert_eq!(
        rows(&db, "SELECT count(*) FROM (SELECT 1 FROM s OFFSET 10) q"),
        "20"
    );
    assert_eq!(rows(&db, "SELECT count(*) FROM s WHERE n >= 29"), "1");
    assert_eq!(seals(&db).len(), 2);
    // Nothing comes back when rows are kept for longer again.
    all(&db, &["ALTER TABLE s KEEP 10 DAYS"]);
    assert_eq!(rows(&db, "SELECT count(*), max(n) FROM s"), "30|29");
    add(&db, 1000..1001, 5);
    assert!(
        error(
            &db,
            "INSERT INTO s VALUES (1, now() - INTERVAL '31 hours', 1)"
        )
        .contains("from before")
    );
    assert_eq!(rows(&db, "SELECT count(*), max(n) FROM s"), "31|1000");
    check_integrity(&db);

    // In blocks: a seal with rows on both sides of the time stays, and its old rows are
    // left out.
    let db = hours();
    all(&db, &["ALTER TABLE s KEEP 100 HOURS"]);
    assert_eq!(
        rows(&db, "SELECT count(*), max(n), count(n), min(n) FROM s"),
        "100|99|100|0"
    );
    assert_eq!(rows(&db, "SELECT count(*) FROM s WHERE dev = 3"), "25");
    assert_eq!(
        rows(&db, "SELECT count(*) FROM (SELECT 1 FROM s OFFSET 60) q"),
        "40"
    );
    assert_eq!(
        rows(
            &db,
            "SELECT count(*) FROM s WHERE time < now() - INTERVAL '90 hours'"
        ),
        "10"
    );
    assert_eq!(seals(&db).len(), 2);
    // The seal with rows 150 to 249 has nothing that is kept, and can be deleted.
    assert_eq!(wait(db.delete_old(MAIN_BRANCH, "s")).unwrap(), 1);
    assert_eq!(seals(&db).len(), 1);
    assert_eq!(wait(db.delete_old(MAIN_BRANCH, "s")).unwrap(), 0);
    assert_eq!(
        rows(&db, "SELECT count(*), max(n), count(n), min(n) FROM s"),
        "100|99|100|0"
    );
    all(&db, &["ALTER TABLE s KEEP FOREVER"]);
    assert_eq!(rows(&db, "SELECT count(*), max(n) FROM s"), "100|99");
    assert_eq!(wait(db.delete_old(MAIN_BRANCH, "s")).unwrap(), 0);
    check_integrity(&db);
}

#[test]
fn old_seals_are_deleted_after_a_seal() {
    let db = hours();
    all(&db, &["ALTER TABLE s KEEP 40 HOURS"]);
    // Nothing looks for old seals until rows are sealed.
    assert_eq!(seals(&db).len(), 2);
    add_new(&db, 500..549);
    assert_eq!(seals(&db).len(), 2);
    add_new(&db, 549..550);
    // The rows of the tree became a seal, and both old ones are gone. The new seal has rows
    // 0 to 49 too, of which 10 are too old.
    let left = seals(&db);
    assert_eq!(left.iter().map(|seal| seal.number).collect::<Vec<_>>(), [3]);
    assert_eq!(
        rows(&db, "SELECT count(*), min(n), max(n) FROM s"),
        "90|0|549"
    );
    check_integrity(&db);

    // When all seals are gone, the next one begins at 1 again.
    let db = hours();
    all(&db, &["ALTER TABLE s KEEP 20 HOURS"]);
    assert_eq!(wait(db.delete_old(MAIN_BRANCH, "s")).unwrap(), 2);
    assert!(seals(&db).is_empty());
    assert_eq!(rows(&db, "SELECT count(*), max(n) FROM s"), "20|19");
    add_new(&db, 600..620);
    add_new(&db, 700..730);
    let left = seals(&db);
    assert_eq!(left.iter().map(|seal| seal.number).collect::<Vec<_>>(), [1]);
    // The old rows of the tree went into the seal with the others, and are still left out.
    assert_eq!(
        rows(&db, "SELECT count(*), max(n), count(DISTINCT n) FROM s"),
        "70|729|70"
    );
    assert_eq!(rows(&db, "SELECT count(*) FROM s WHERE dev = 2"), "17");
    check_integrity(&db);
}

/// More old seals than one transaction deletes.
#[test]
fn many_old_seals_are_deleted_in_several_transactions() {
    let db = Database::new(MemoryStore::new()).with_seal_size(4, 2);
    run(
        &db,
        "CREATE TIMESERIES TABLE s (dev BIGINT, time TIMESTAMPTZ, n INT, SERIES (dev, time))",
    )
    .unwrap();
    for seal in 0..80 {
        add(&db, seal * 4..seal * 4 + 4, 100);
    }
    add(&db, 1000..1002, 0);
    assert_eq!(seals(&db).len(), 80);
    all(&db, &["ALTER TABLE s KEEP 3 DAYS"]);
    assert_eq!(rows(&db, "SELECT count(*) FROM s"), "2");
    assert_eq!(wait(db.delete_old(MAIN_BRANCH, "s")).unwrap(), 80);
    assert!(seals(&db).is_empty());
    assert_eq!(rows(&db, "SELECT count(*), min(n) FROM s"), "2|1000");
    check_integrity(&db);
}

#[test]
fn a_branch_keeps_its_rows_for_as_long_as_it_says() {
    let db = hours();
    all(&db, &["CREATE BRANCH other", "ALTER TABLE s KEEP 60 HOURS"]);
    let on = |branch: &str, sql: &str| {
        let result =
            wait(db.execute(branch, sql, &[])).unwrap_or_else(|error| panic!("{sql}: {error}"));
        result.rows[0]
            .iter()
            .map(show)
            .collect::<Vec<_>>()
            .join("|")
    };
    assert_eq!(wait(db.delete_old(MAIN_BRANCH, "s")).unwrap(), 1);
    assert_eq!(on(MAIN_BRANCH, "SELECT count(*) FROM s"), "60");
    assert_eq!(on("other", "SELECT count(*), max(n) FROM s"), "250|249");
    assert_eq!(wait(db.delete_old("other", "s")).unwrap(), 0);
    // A reader that began before sees what was there.
    let before = wait(db.read(MAIN_BRANCH)).unwrap();
    all(&db, &["ALTER TABLE s KEEP 1 HOUR"]);
    let table = wait(crate::relational::find_table(&before, "s")).unwrap();
    assert_eq!(
        wait(crate::relational::blocks::seals(&before, &table))
            .unwrap()
            .len(),
        1
    );
    check_integrity(&db);
}

/// The same rows in a normal table, where they are deleted when the time series is told to
/// keep them for less. Both must answer the same, whatever was sealed or deleted since.
fn keeping_answers_like_deleting(seed: u64, steps: usize) {
    let kinds = [Kind::Integer, Kind::Text, Kind::Uuid, Kind::Nothing];
    let mut sizes = Random::from_seed(seed ^ 0x6ee9);
    let kind = kinds[sizes.below(4)];
    let seal_rows = [1, 7, 40, 64, 300][sizes.below(5)];
    let block_rows = [1, 3, 10, 64][sizes.below(4)];
    let mut pair = Pair::new(seed, kind, seal_rows, block_rows);
    // No row is within half an hour of a whole hour before this, and every limit is a
    // whole hour before a time that is at most some minutes later.
    let start = now();
    pair.grid = Some(start);
    // In hours: how long rows are kept now, and from which age on there are none.
    let mut keep: Option<usize> = None;
    for _ in 0..steps {
        match pair.random.below(12) {
            0 | 1 => {
                let hours =
                    [1, 5, 24, 100, 480, 1200][pair.random.below(6)] * (1 + pair.random.below(3));
                let (new, text) = match pair.random.below(5) {
                    0 => (None, "FOREVER".to_owned()),
                    1 if hours.is_multiple_of(24) => (Some(hours), format!("{} DAYS", hours / 24)),
                    _ => (Some(hours), format!("{hours} HOURS")),
                };
                all(&pair.db, &[&format!("ALTER TABLE s KEEP {text}")]);
                keep = new;
                pair.limit = pair.limit.min(new.unwrap_or(usize::MAX));
                let gone = time(start - pair.limit as i64 * HOUR);
                all(&pair.db, &[&format!("DELETE FROM n WHERE time < {gone}")]);
            }
            2 => {
                wait(pair.db.delete_old(MAIN_BRANCH, "s")).unwrap();
            }
            3 if pair.limit < 2400 => {
                // Older than what is there: by the age, or by what was the age once.
                let (limit, extra) = (pair.limit, pair.random.below(50));
                pair.grid = Some(start - (limit + extra) as i64 * HOUR);
                pair.limit = 1;
                let row = pair.row();
                (pair.grid, pair.limit) = (Some(start), limit);
                let found = error(&pair.db, &format!("INSERT INTO s VALUES {row}"));
                let by_age = keep.is_some_and(|keep| keep <= limit + extra);
                let expected = if by_age {
                    "older than the"
                } else {
                    "from before"
                };
                assert!(
                    found.contains(expected),
                    "{found}, {keep:?}, {limit}, {extra}"
                );
            }
            _ => {
                let count = match pair.random.below(4) {
                    0 => pair.random.below(150) + 1,
                    _ => pair.random.below(20) + 1,
                };
                pair.insert(count);
            }
        }
        for _ in 0..5 {
            let query = pair.query();
            pair.compare(&query);
            pair.compare_both_ways();
        }
    }
    pair.compare("SELECT * FROM {t}");
    pair.compare("SELECT count(*) FROM {t}");
    check_integrity(&pair.db);
}

#[test]
fn a_time_series_that_keeps_answers_like_a_table_that_deletes() {
    for seed in 0..24 {
        with_seed(seed, || keeping_answers_like_deleting(seed, 40));
    }
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn a_time_series_that_keeps_answers_like_a_table_that_deletes_with_new_seeds() {
    for_long(|seed| keeping_answers_like_deleting(seed, 60));
}
