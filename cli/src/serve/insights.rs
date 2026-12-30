//! Which statements the server spends its time on, in the last day, for the admin pages and
//! for agents.
//!
//! Runs are counted by the shape of their statement, which is its text without the constants,
//! in a table for each hour:
//!
//! ```text
//! past      24 finished hours, which never change again
//! current   the hour that runs, which every statement adds to at its end
//! ```
//!
//! So a query that ran a lot yesterday and rarely today does not look busy now, and nothing has
//! to be cleaned up: when an hour begins, the oldest table is thrown away. The hour that runs
//! is not complete, which is why 24 hours need 25 tables.
//!
//! It is in memory only, and starts again with the server. A record is about 100 bytes, and
//! there is one for each shape and hour in which it ran: about 1 MB for a day of 300 shapes
//! that all run every hour, and 5 MB if every hour is full.

use std::{
    collections::{HashMap, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    mem,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime},
};

use serde_json::{Value as Json, json};

/// How many finished hours are kept, besides the one that runs.
pub const HOURS: u64 = 24;

/// The most shapes of one hour. A map of Rust has room for a power of two, and fills 7 of 8:
/// this fills 2048 exactly, where 2000 would take the room of 4096.
const MOST_SHAPES: usize = 1792;

/// How many shapes make room when an hour is full: those that took the least time in it. More
/// than one, so that they are not looked for again with each new shape.
const DROPPED_AT_ONCE: usize = 100;

/// The most bytes of a shape that are kept, and shown.
const MOST_TEXT: usize = 500;

const HOUR_MS: u64 = 3_600_000;

/// What a statement is counted as. Made once for a prepared statement, and not for each run.
#[derive(Clone)]
pub struct Shape {
    /// At most [`MOST_TEXT`] bytes.
    text: Arc<str>,
    /// Of all of it, so that two long statements that start the same are still two.
    hash: u64,
}

impl Shape {
    /// Of the text that [`visaldb::sql::Connection::prepare_with_shape`] returned.
    pub fn new(mut text: String) -> Self {
        // Not the one of a map, which is another in each program: the same shape must be the
        // same number in every hour.
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        if text.len() > MOST_TEXT {
            let end = (0..=MOST_TEXT)
                .rev()
                .find(|end| text.is_char_boundary(*end));
            text.truncate(end.unwrap_or(0));
            text.push('…');
        }
        Self {
            text: text.into(),
            hash: hasher.finish(),
        }
    }
}

/// One run of a statement, also one that failed.
#[derive(Clone, Copy, Default)]
pub struct Run {
    /// With the wait for locks and the commit. Without reading the statement, and without
    /// sending the rows.
    pub time: Duration,
    pub rows_read: u64,
    pub rows_written: u64,
    pub rows_returned: u64,
    pub failed: bool,
}

/// What the runs of one shape did in one hour, or in several.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Numbers {
    calls: u64,
    /// Of all runs together.
    nanos: u64,
    /// The longest single run.
    longest: u64,
    rows_read: u64,
    rows_written: u64,
    rows_returned: u64,
    /// Runs that ended with an error, were stopped, or took too long.
    failures: u64,
}

impl Numbers {
    fn of(run: &Run) -> Self {
        let nanos = u64::try_from(run.time.as_nanos()).unwrap_or(u64::MAX);
        Self {
            calls: 1,
            nanos,
            longest: nanos,
            rows_read: run.rows_read,
            rows_written: run.rows_written,
            rows_returned: run.rows_returned,
            failures: u64::from(run.failed),
        }
    }

    fn add(&mut self, other: &Self) {
        self.calls += other.calls;
        self.nanos = self.nanos.saturating_add(other.nanos);
        self.longest = self.longest.max(other.longest);
        self.rows_read += other.rows_read;
        self.rows_written += other.rows_written;
        self.rows_returned += other.rows_returned;
        self.failures += other.failures;
    }

    fn describe(&self) -> Json {
        json!({
            "calls": self.calls,
            "seconds": seconds(self.nanos),
            "longest_seconds": seconds(self.longest),
            "rows_read": self.rows_read,
            "rows_written": self.rows_written,
            "rows_returned": self.rows_returned,
            "failures": self.failures,
        })
    }
}

fn seconds(nanos: u64) -> f64 {
    nanos as f64 / 1e9
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    /// The name of the database. A database lives as long as the server, also after it is
    /// dropped.
    database: &'static str,
    shape: u64,
}

#[derive(Clone)]
struct Record {
    text: Arc<str>,
    numbers: Numbers,
}

#[derive(Clone, Default)]
struct Hour {
    /// Hours since 1970.
    number: u64,
    shapes: HashMap<Key, Record>,
    /// What the shapes did that had to make room, for each database. With these, the numbers
    /// of an hour are still of everything that ran in it.
    other: HashMap<&'static str, Numbers>,
}

impl Hour {
    /// Moves the shapes that took the least time in this hour to the others. So what is left
    /// when an hour is over are about the shapes that cost the most, whenever they came.
    fn make_room(&mut self) {
        let times = self.shapes.iter();
        let mut times: Vec<_> = times
            .map(|(key, record)| (record.numbers.nanos, *key))
            .collect();
        let dropped = DROPPED_AT_ONCE.min(times.len());
        if dropped == 0 {
            return;
        }
        times.select_nth_unstable_by_key(dropped - 1, |(nanos, _)| *nanos);
        for (_, key) in &times[..dropped] {
            if let Some(record) = self.shapes.remove(key) {
                let other = self.other.entry(key.database).or_default();
                other.add(&record.numbers);
            }
        }
    }
}

#[derive(Default)]
struct State {
    current: Hour,
    /// The oldest first. Without the hours in which nothing ran.
    past: VecDeque<Arc<Hour>>,
}

impl State {
    /// Begins a new hour if it is time. Returns the tables that are too old now, for the
    /// caller to free once it has let go of the lock.
    ///
    /// A clock that was set back begins nothing: its runs are added to the hour that was the
    /// last.
    fn turn(&mut self, hour: u64) -> Vec<Arc<Hour>> {
        if hour <= self.current.number {
            return Vec::new();
        }
        let begun = Hour {
            number: hour,
            ..Hour::default()
        };
        let finished = mem::replace(&mut self.current, begun);
        if !finished.shapes.is_empty() {
            self.past.push_back(Arc::new(finished));
        }
        let is_old = |each: &&Arc<Hour>| each.number + HOURS < hour;
        let old = self.past.iter().take_while(is_old).count();
        self.past.drain(..old).collect()
    }
}

/// What to sort by, the highest first.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Order {
    /// The time of all runs together: what costs the server the most.
    #[default]
    Time,
    Calls,
    /// The time of a run, on average.
    Mean,
    Longest,
    RowsRead,
    RowsWritten,
    Failures,
}

impl Order {
    pub const NAMES: [&str; 7] = [
        "time",
        "calls",
        "mean",
        "longest",
        "rows_read",
        "rows_written",
        "failures",
    ];

    pub fn of(name: &str) -> Option<Self> {
        Some(match name {
            "time" => Self::Time,
            "calls" => Self::Calls,
            "mean" => Self::Mean,
            "longest" => Self::Longest,
            "rows_read" => Self::RowsRead,
            "rows_written" => Self::RowsWritten,
            "failures" => Self::Failures,
            _ => return None,
        })
    }

    fn value(self, numbers: &Numbers) -> u64 {
        match self {
            Self::Time => numbers.nanos,
            Self::Calls => numbers.calls,
            Self::Mean => numbers.nanos / numbers.calls.max(1),
            Self::Longest => numbers.longest,
            Self::RowsRead => numbers.rows_read,
            Self::RowsWritten => numbers.rows_written,
            Self::Failures => numbers.failures,
        }
    }
}

/// What someone asks to see.
pub struct Wanted {
    /// How many finished hours, besides the one that runs. At most [`HOURS`].
    pub hours: u64,
    /// Only of this database.
    pub database: Option<String>,
    pub order: Order,
    /// The most statements.
    pub limit: usize,
    /// With what each statement did in each hour, for a chart.
    pub by_hour: bool,
}

#[derive(Default)]
pub struct Insights(Mutex<State>);

impl Insights {
    fn state(&self) -> MutexGuard<'_, State> {
        // Whatever happened, statements go on.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// After a statement has ended.
    pub fn record(&self, database: &'static str, shape: &Shape, run: &Run) {
        self.record_at(hour_now(), database, shape, run);
    }

    fn record_at(&self, hour: u64, database: &'static str, shape: &Shape, run: &Run) {
        let key = Key {
            database,
            shape: shape.hash,
        };
        let numbers = Numbers::of(run);
        let mut state = self.state();
        let old = state.turn(hour);
        let State { current, past } = &mut *state;
        match current.shapes.get_mut(&key) {
            Some(record) => record.numbers.add(&numbers),
            None => {
                if current.shapes.len() >= MOST_SHAPES {
                    current.make_room();
                }
                // The same text as in the hour before, so that a shape that runs all day has
                // its text once.
                let before = past.back().and_then(|hour| hour.shapes.get(&key));
                let text = before.map_or(&shape.text, |record| &record.text).clone();
                current.shapes.insert(key, Record { text, numbers });
            }
        }
        drop(state);
        drop(old);
    }

    /// The statements that `may_see` allows, by the name of their database.
    pub fn describe(&self, wanted: &Wanted, may_see: impl Fn(&str) -> bool) -> Json {
        self.describe_at(hour_now(), wanted, may_see)
    }

    fn describe_at(&self, hour: u64, wanted: &Wanted, may_see: impl Fn(&str) -> bool) -> Json {
        // Only a copy of the hour that runs is made with the lock. The others cannot change.
        let mut state = self.state();
        let old = state.turn(hour);
        let mut tables: Vec<Arc<Hour>> = state.past.iter().cloned().collect();
        tables.push(Arc::new(state.current.clone()));
        drop(state);
        drop(old);

        let first = hour.saturating_sub(wanted.hours.min(HOURS));
        tables.retain(|table| table.number >= first);
        let is_wanted = |database: &str| {
            let is_chosen = wanted
                .database
                .as_deref()
                .is_none_or(|only| only == database);
            is_chosen && may_see(database)
        };
        let mut shapes: HashMap<Key, Record> = HashMap::new();
        let mut other = Numbers::default();
        for table in &tables {
            for (key, record) in &table.shapes {
                if is_wanted(key.database) {
                    let found = shapes.entry(*key);
                    let found = found.or_insert_with(|| Record {
                        text: record.text.clone(),
                        numbers: Numbers::default(),
                    });
                    found.numbers.add(&record.numbers);
                }
            }
            for (database, numbers) in &table.other {
                if is_wanted(database) {
                    other.add(numbers);
                }
            }
        }
        let mut total = other;
        for record in shapes.values() {
            total.add(&record.numbers);
        }
        let count = shapes.len();
        let mut shapes: Vec<_> = shapes.into_iter().collect();
        // The rest of the order only so that it is the same each time.
        shapes.sort_by(|(key, record), (other_key, other)| {
            let value = |record: &Record| wanted.order.value(&record.numbers);
            let highest_first = value(other).cmp(&value(record));
            highest_first
                .then_with(|| record.text.cmp(&other.text))
                .then_with(|| key.database.cmp(other_key.database))
        });
        shapes.truncate(wanted.limit);

        let hours = first..=hour;
        let statements = shapes.iter().map(|(key, record)| {
            let mut statement = record.numbers.describe();
            statement["database"] = key.database.into();
            statement["statement"] = (&*record.text).into();
            if wanted.by_hour {
                // The calls and the seconds of each hour of `hours`.
                let by_hour = hours.clone().map(|hour| {
                    let table = tables.iter().find(|table| table.number == hour);
                    let found = table.and_then(|table| table.shapes.get(key));
                    let numbers = found.map(|found| found.numbers).unwrap_or_default();
                    json!([numbers.calls, seconds(numbers.nanos)])
                });
                statement["by_hour"] = by_hour.collect();
            }
            statement
        });
        json!({
            // When each hour began, in milliseconds since 1970. The last one is not over.
            "hours": hours.clone().map(|hour| hour * HOUR_MS).collect::<Vec<_>>(),
            // How many statements there are, of which only the first are here.
            "count": count,
            // Of all of them, also of those that are not here.
            "total": total.describe(),
            // Of the statements that had to make room in an hour that was full.
            "other": other.describe(),
            "statements": statements.collect::<Vec<_>>(),
        })
    }
}

fn hour_now() -> u64 {
    let since = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs() / 3600)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 500_000;

    fn shape(sql: &str) -> Shape {
        Shape::new(visaldb::sql::shape(sql).unwrap())
    }

    fn run(millis: u64) -> Run {
        Run {
            time: Duration::from_millis(millis),
            rows_read: 10,
            rows_written: 1,
            rows_returned: 2,
            failed: false,
        }
    }

    fn wanted(hours: u64) -> Wanted {
        Wanted {
            hours,
            database: None,
            order: Order::Time,
            limit: usize::MAX,
            by_hour: false,
        }
    }

    /// The statements with their calls.
    fn calls(described: &Json) -> Vec<(String, u64)> {
        let statements = described["statements"].as_array().unwrap().iter();
        let calls = statements.map(|each| {
            let statement = each["statement"].as_str().unwrap().to_owned();
            (statement, each["calls"].as_u64().unwrap())
        });
        calls.collect()
    }

    #[test]
    fn the_runs_of_one_shape_are_counted_together() {
        let insights = Insights::default();
        for (sql, millis) in [
            ("SELECT * FROM users WHERE id = 1", 2),
            ("SELECT * FROM users WHERE id = 22", 9),
            ("SELECT * FROM users WHERE id = $1", 4),
            ("SELECT * FROM orders", 1),
        ] {
            insights.record_at(HOUR, "shop", &shape(sql), &run(millis));
        }
        let failed = Run {
            failed: true,
            rows_returned: 0,
            rows_written: 0,
            ..run(5)
        };
        insights.record_at(
            HOUR,
            "shop",
            &shape("SELECT * FROM users WHERE id = 3"),
            &failed,
        );

        let described = insights.describe_at(HOUR, &wanted(0), |_| true);
        assert_eq!(described["count"], 2);
        assert_eq!(
            described["statements"][0],
            json!({
                "database": "shop",
                "statement": "SELECT * FROM users WHERE id = ?",
                "calls": 4,
                "seconds": 0.02,
                "longest_seconds": 0.009,
                "rows_read": 40,
                "rows_written": 3,
                "rows_returned": 6,
                "failures": 1,
            })
        );
        assert_eq!(described["total"]["calls"], 5);
        assert_eq!(described["other"]["calls"], 0);
    }

    #[test]
    fn each_database_has_its_own_and_only_shows_them_to_who_may_see() {
        let insights = Insights::default();
        let same = shape("SELECT 1");
        insights.record_at(HOUR, "shop", &same, &run(1));
        insights.record_at(HOUR, "blog", &same, &run(1));
        insights.record_at(HOUR, "blog", &same, &run(1));

        let all = insights.describe_at(HOUR, &wanted(0), |_| true);
        assert_eq!(all["count"], 2);
        assert_eq!(all["total"]["calls"], 3);
        let shop = insights.describe_at(HOUR, &wanted(0), |database| database == "shop");
        assert_eq!(shop["count"], 1);
        assert_eq!(shop["statements"][0]["database"], "shop");
        assert_eq!(shop["total"]["calls"], 1);
        let chosen = Wanted {
            database: Some("blog".to_owned()),
            ..wanted(0)
        };
        let blog = insights.describe_at(HOUR, &chosen, |_| true);
        assert_eq!(blog["total"]["calls"], 2);
        let hidden = insights.describe_at(HOUR, &chosen, |database| database == "shop");
        assert_eq!(hidden["count"], 0);
    }

    #[test]
    fn a_statement_that_ran_a_lot_before_does_not_look_busy_now() {
        let insights = Insights::default();
        let (before, now) = (shape("SELECT * FROM old"), shape("SELECT * FROM new"));
        for _ in 0..1000 {
            insights.record_at(HOUR, "shop", &before, &run(1));
        }
        insights.record_at(HOUR + 5, "shop", &before, &run(1));
        for _ in 0..20 {
            insights.record_at(HOUR + 5, "shop", &now, &run(1));
        }
        let (old, new) = (
            "SELECT * FROM old".to_owned(),
            "SELECT * FROM new".to_owned(),
        );
        let last_hour = insights.describe_at(HOUR + 5, &wanted(1), |_| true);
        assert_eq!(calls(&last_hour), [(new.clone(), 20), (old.clone(), 1)]);
        let day = Wanted {
            by_hour: true,
            ..wanted(HOURS)
        };
        let day = insights.describe_at(HOUR + 5, &day, |_| true);
        assert_eq!(calls(&day), [(old, 1001), (new, 20)]);
        // From 24 hours before until now, with the hours in which nothing ran.
        let hours = day["hours"].as_array().unwrap();
        assert_eq!(hours.len(), 25);
        assert_eq!(hours[24], (HOUR + 5) * HOUR_MS);
        let by_hour = day["statements"][0]["by_hour"].as_array().unwrap();
        assert_eq!(by_hour.len(), 25);
        assert_eq!(by_hour[19], json!([1000, 1.0]));
        assert_eq!(by_hour[20], json!([0, 0.0]));
        assert_eq!(by_hour[24], json!([1, 0.001]));
    }

    #[test]
    fn a_whole_day_is_kept_and_no_more() {
        let insights = Insights::default();
        let statement = shape("SELECT 1");
        for hour in 0..30 {
            insights.record_at(HOUR + hour, "shop", &statement, &run(1));
        }
        // The hour that runs and the 24 before it.
        let now = HOUR + 29;
        let day = insights.describe_at(now, &wanted(HOURS), |_| true);
        assert_eq!(day["total"]["calls"], 25);
        assert_eq!(day["hours"][0], (now - 24) * HOUR_MS);
        let longer = insights.describe_at(now, &wanted(1000), |_| true);
        assert_eq!(longer["total"]["calls"], 25);
        assert_eq!(insights.state().past.len(), 24);

        // An hour later, without a statement, the oldest is gone, and nothing is new.
        let later = insights.describe_at(now + 1, &wanted(HOURS), |_| true);
        assert_eq!(later["total"]["calls"], 24);
        // After a day without any, nothing is left.
        let empty = insights.describe_at(now + 26, &wanted(HOURS), |_| true);
        assert_eq!(empty["total"]["calls"], 0);
        assert_eq!(insights.state().past.len(), 0);
    }

    #[test]
    fn a_clock_that_is_set_back_loses_nothing() {
        let insights = Insights::default();
        let statement = shape("SELECT 1");
        insights.record_at(HOUR, "shop", &statement, &run(1));
        insights.record_at(HOUR - 3, "shop", &statement, &run(1));
        let described = insights.describe_at(HOUR - 3, &wanted(HOURS), |_| true);
        assert_eq!(described["total"]["calls"], 2);
    }

    #[test]
    fn a_full_hour_keeps_what_cost_the_most() {
        let insights = Insights::default();
        let statement = |number: usize| shape(&format!("SELECT * FROM table_{number}"));
        // Each takes longer than the one before, so the first are the cheapest.
        for number in 0..MOST_SHAPES {
            insights.record_at(HOUR, "shop", &statement(number), &run(1 + number as u64));
        }
        assert_eq!(insights.state().current.shapes.len(), MOST_SHAPES);
        assert!(insights.state().current.other.is_empty());

        // One more, which is cheap, and then a costly one.
        insights.record_at(HOUR, "shop", &shape("SELECT 'cheap'"), &run(0));
        insights.record_at(HOUR, "shop", &shape("SELECT 'costly'"), &run(100_000));
        let described = insights.describe_at(HOUR, &wanted(0), |_| true);
        // Both are one shape.
        assert_eq!(described["count"], MOST_SHAPES - DROPPED_AT_ONCE + 1);
        assert_eq!(described["statements"][0]["statement"], "SELECT ?");
        assert_eq!(described["statements"][0]["calls"], 2);
        // The first 100 made room. What they did is still counted.
        let has = |number: usize| {
            let key = Key {
                database: "shop",
                shape: statement(number).hash,
            };
            insights.state().current.shapes.contains_key(&key)
        };
        assert!(!has(0) && !has(DROPPED_AT_ONCE - 1));
        assert!(has(DROPPED_AT_ONCE) && has(MOST_SHAPES - 1));
        assert_eq!(described["other"]["calls"], DROPPED_AT_ONCE);
        assert_eq!(described["total"]["calls"], MOST_SHAPES + 2);
        let other_millis: usize = (1..=DROPPED_AT_ONCE).sum();
        assert_eq!(described["other"]["seconds"], other_millis as f64 / 1e3);
        // Only who may see the database sees what made room in it.
        let hidden = insights.describe_at(HOUR, &wanted(0), |_| false);
        assert_eq!(hidden["other"]["calls"], 0);

        // One that made room comes back with its next run, and the next hour is empty again.
        insights.record_at(HOUR, "shop", &statement(0), &run(1));
        assert!(has(0));
        insights.record_at(HOUR + 1, "shop", &statement(0), &run(1));
        assert_eq!(insights.state().current.shapes.len(), 1);
    }

    #[test]
    fn a_shape_has_its_text_once_for_all_its_hours() {
        let insights = Insights::default();
        for hour in 0..3 {
            // As a statement that is not prepared: read again for each run.
            insights.record_at(HOUR + hour, "shop", &shape("SELECT 1"), &run(1));
        }
        let state = insights.state();
        let text = |hour: &Hour| hour.shapes.values().next().unwrap().text.clone();
        assert!(Arc::ptr_eq(&text(&state.past[0]), &text(&state.past[1])));
        assert!(Arc::ptr_eq(&text(&state.past[1]), &text(&state.current)));
    }

    #[test]
    fn a_long_statement_is_cut_but_not_mixed_with_another() {
        let long = |last: &str| format!("SELECT {} FROM {last}", "\"សួស្តី\", ".repeat(200));
        let (first, second) = (shape(&long("a")), shape(&long("b")));
        assert_eq!(first.text, second.text);
        assert!(first.text.len() <= MOST_TEXT + '…'.len_utf8());
        assert!(first.text.ends_with('…'));
        assert_ne!(first.hash, second.hash);
        assert_eq!(shape("SELECT 1").hash, shape("SELECT 2").hash);
    }

    #[test]
    fn the_order_is_what_was_asked_for() {
        let insights = Insights::default();
        let slow = Run {
            rows_read: 1,
            ..run(50)
        };
        insights.record_at(HOUR, "shop", &shape("SELECT 'slow'::text"), &slow);
        for _ in 0..3 {
            insights.record_at(HOUR, "shop", &shape("SELECT 'often'::int"), &run(20));
        }
        let first = |order: &str| {
            let wanted = Wanted {
                order: Order::of(order).unwrap(),
                limit: 1,
                ..wanted(0)
            };
            let described = insights.describe_at(HOUR, &wanted, |_| true);
            assert_eq!(described["count"], 2);
            assert_eq!(described["total"]["calls"], 4);
            calls(&described)[0].1
        };
        let (slow, often) = (1, 3);
        assert_eq!(first("time"), often);
        assert_eq!(first("calls"), often);
        assert_eq!(first("rows_read"), often);
        assert_eq!(first("mean"), slow);
        assert_eq!(first("longest"), slow);
        for name in Order::NAMES {
            assert!(Order::of(name).is_some(), "{name}");
        }
        assert_eq!(Order::of("name"), None);
    }
}
