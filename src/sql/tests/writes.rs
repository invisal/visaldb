//! Random changes of tables with foreign keys, unique values and triggers, compared with a
//! simple model of what PostgreSQL does. NULL can be in every column but the keys, as that is
//! where the examples had gaps: a condition that is NULL is not true, and NULL refers to no
//! parent.

use std::collections::BTreeMap;

use super::*;
use crate::{
    relational::check_integrity,
    test_util::{Random, for_long, with_seed},
};

type Number = Option<i64>;

/// The number of rows that a statement changes, or all the reasons for which it can fail.
type Outcome = std::result::Result<u64, Vec<Refused>>;

/// What the tables must have.
#[derive(Clone, Default)]
struct Model {
    /// `p`: its `code` and `n`, by `id`.
    parents: BTreeMap<i64, (Number, Number)>,
    /// `owned`: its `p`, by `id`. Deleted with its parent.
    owned: BTreeMap<i64, Number>,
    /// `linked`: its `q` and `v`, by `id`. Loses `q` with its parent.
    linked: BTreeMap<i64, (Number, Number)>,
    /// What the triggers of `linked` wrote.
    log: Vec<String>,
}

/// Why a statement fails.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Refused {
    Duplicate,
    NoParent,
    Needed,
}

/// How often each thing happened, to see that the test does what it is for.
#[derive(Debug, Default)]
struct Seen {
    changed: usize,
    duplicates: usize,
    no_parents: usize,
    needed: usize,
    cascaded: usize,
    unlinked: usize,
    updated_on_conflict: usize,
    left_on_conflict: usize,
    logged: usize,
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE log (n INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, what TEXT)",
    "CREATE TABLE p (id INT PRIMARY KEY, code INT UNIQUE, n INT)",
    "CREATE TABLE owned (id INT PRIMARY KEY, p INT REFERENCES p (code) ON DELETE CASCADE)",
    "CREATE TABLE linked (id INT PRIMARY KEY, q INT REFERENCES p (code) ON DELETE SET NULL, v INT)",
    "CREATE INDEX owned_p ON owned (p)",
    "CREATE INDEX linked_q ON linked (q)",
    "CREATE FUNCTION floor_v() RETURNS trigger LANGUAGE plpgsql AS \
     $f$BEGIN NEW.v := 0; RETURN NEW; END$f$",
    "CREATE TRIGGER floor_v BEFORE INSERT OR UPDATE ON linked FOR EACH ROW \
     WHEN (NEW.v < 0) EXECUTE FUNCTION floor_v()",
    "CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS \
     $f$BEGIN INSERT INTO log (what) VALUES (TG_OP || ' ' || NEW.id); RETURN NEW; END$f$",
    "CREATE TRIGGER note AFTER INSERT OR UPDATE ON linked FOR EACH ROW \
     WHEN (NEW.v > 5) EXECUTE FUNCTION note()",
    "CREATE FUNCTION moved() RETURNS trigger LANGUAGE plpgsql AS \
     $f$BEGIN INSERT INTO log (what) VALUES ('moved ' || NEW.id); RETURN NEW; END$f$",
    "CREATE TRIGGER moved AFTER UPDATE ON linked FOR EACH ROW \
     WHEN (OLD.q <> NEW.q) EXECUTE FUNCTION moved()",
];

fn text(value: Number) -> String {
    value.map_or("NULL".to_owned(), |value| value.to_string())
}

/// A number from `least` to `most`, or sometimes NULL.
fn number(random: &mut Random, least: i64, most: i64) -> Number {
    let value = least + random.below((most - least + 1) as usize) as i64;
    (random.below(5) > 0).then_some(value)
}

fn id(random: &mut Random) -> i64 {
    random.below(12) as i64
}

fn code(random: &mut Random) -> Number {
    number(random, 0, 7)
}

/// A condition on one column, which is only met if it is true.
#[derive(Clone, Copy)]
enum Condition {
    All,
    Less(i64),
    Equal(i64),
    IsNull,
    NotGreater(i64),
}

impl Condition {
    fn new(random: &mut Random) -> Self {
        let value = random.below(9) as i64;
        // Rarely all rows, so that the tables do not stay empty.
        match random.below(12) {
            0 => Condition::All,
            1 | 2 => Condition::Less(value),
            3..=7 => Condition::Equal(value),
            8 | 9 => Condition::IsNull,
            _ => Condition::NotGreater(value),
        }
    }

    fn sql(self, column: &str) -> String {
        match self {
            Condition::All => "true".to_owned(),
            Condition::Less(value) => format!("{column} < {value}"),
            Condition::Equal(value) => format!("{column} = {value}"),
            Condition::IsNull => format!("{column} IS NULL"),
            Condition::NotGreater(value) => format!("NOT ({column} > {value})"),
        }
    }

    fn is_met(self, value: Number) -> bool {
        match (self, value) {
            (Condition::All, _) | (Condition::IsNull, None) => true,
            (Condition::IsNull, Some(_)) | (_, None) => false,
            (Condition::Less(limit), Some(value)) => value < limit,
            (Condition::Equal(wanted), Some(value)) => value == wanted,
            (Condition::NotGreater(limit), Some(value)) => value <= limit,
        }
    }
}

impl Model {
    fn has_code(&self, code: Number) -> bool {
        code.is_some() && self.parents.values().any(|(each, _)| *each == code)
    }

    fn is_needed(&self, code: Number) -> bool {
        code.is_some()
            && (self.owned.values().any(|p| *p == code)
                || self.linked.values().any(|(q, _)| *q == code))
    }

    /// What `floor_v` makes of a new `v`.
    fn floored(v: Number) -> Number {
        v.map(|v| v.max(0))
    }

    /// What `note` and `moved` write after a row of `linked` was added or changed.
    fn fire(&mut self, event: &str, id: i64, old_q: Option<Number>, q: Number, v: Number) {
        if v.is_some_and(|v| v > 5) {
            self.log.push(format!("{event} {id}"));
        }
        if let (Some(Some(old_q)), Some(q)) = (old_q, q)
            && old_q != q
        {
            self.log.push(format!("moved {id}"));
        }
    }

    fn insert_parent(&mut self, id: i64, code: Number, n: Number) -> Outcome {
        if self.parents.contains_key(&id) || self.has_code(code) {
            return Err(vec![Refused::Duplicate]);
        }
        self.parents.insert(id, (code, n));
        Ok(1)
    }

    fn insert_linked(&mut self, id: i64, q: Number, v: Number) -> Outcome {
        let mut reasons = Vec::new();
        if self.linked.contains_key(&id) {
            reasons.push(Refused::Duplicate);
        }
        if q.is_some() && !self.has_code(q) {
            reasons.push(Refused::NoParent);
        }
        if !reasons.is_empty() {
            return Err(reasons);
        }
        self.linked.insert(id, (q, v));
        self.fire("INSERT", id, None, q, v);
        Ok(1)
    }

    /// Makes a random statement, and does to the model what it does. Returns it with the number
    /// of rows that it changes, or with why it fails. Then it has changed nothing.
    fn step(&mut self, random: &mut Random, seen: &mut Seen) -> (String, Outcome) {
        let before = self.clone();
        let (sql, result) = self.change(random, seen);
        if result.is_err() {
            *self = before;
        }
        (sql, result)
    }

    fn change(&mut self, random: &mut Random, seen: &mut Seen) -> (String, Outcome) {
        let condition = Condition::new(random);
        match random.below(15) {
            0 | 1 => {
                let (id, code, n) = (id(random), code(random), number(random, 0, 8));
                let sql = format!("INSERT INTO p VALUES ({id}, {}, {})", text(code), text(n));
                (sql, self.insert_parent(id, code, n))
            }
            2 => {
                let (id, code, n) = (id(random), code(random), number(random, 0, 8));
                let limit = random.below(9) as i64;
                let sql = format!(
                    "INSERT INTO p VALUES ({id}, {}, {}) \
                     ON CONFLICT (id) DO UPDATE SET n = excluded.n WHERE p.n < {limit}",
                    text(code),
                    text(n)
                );
                let Some((_, old)) = self.parents.get_mut(&id) else {
                    return (sql, self.insert_parent(id, code, n));
                };
                // NULL is not less than anything, so that row stays.
                let is_met = old.is_some_and(|old| old < limit);
                if is_met {
                    *old = n;
                    seen.updated_on_conflict += 1;
                } else {
                    seen.left_on_conflict += 1;
                }
                (sql, Ok(is_met.into()))
            }
            3 => {
                let (id, code, n) = (id(random), code(random), number(random, 0, 8));
                let sql = format!(
                    "INSERT INTO p VALUES ({id}, {}, {}) ON CONFLICT DO NOTHING",
                    text(code),
                    text(n)
                );
                (sql, Ok(self.insert_parent(id, code, n).unwrap_or(0)))
            }
            4 => {
                let n = number(random, 0, 8);
                let column = ["n", "id", "code"][random.below(3)];
                let sql = format!(
                    "UPDATE p SET n = {} WHERE {}",
                    text(n),
                    condition.sql(column)
                );
                let mut count = 0;
                for (id, (code, old)) in &mut self.parents {
                    let value = [*old, Some(*id), *code][["n", "id", "code"]
                        .iter()
                        .position(|each| *each == column)
                        .unwrap()];
                    if condition.is_met(value) {
                        *old = n;
                        count += 1;
                    }
                }
                (sql, Ok(count))
            }
            5 => {
                let (id, code) = (id(random), code(random));
                let sql = format!("UPDATE p SET code = {} WHERE id = {id}", text(code));
                let Some((old, _)) = self.parents.get(&id).copied() else {
                    return (sql, Ok(0));
                };
                if old == code {
                    return (sql, Ok(1));
                }
                let mut reasons = Vec::new();
                if self.has_code(code) {
                    reasons.push(Refused::Duplicate);
                }
                if self.is_needed(old) {
                    reasons.push(Refused::Needed);
                }
                if !reasons.is_empty() {
                    return (sql, Err(reasons));
                }
                self.parents.get_mut(&id).unwrap().0 = code;
                (sql, Ok(1))
            }
            6 => {
                let column = ["n", "id", "code"][random.below(3)];
                let sql = format!("DELETE FROM p WHERE {}", condition.sql(column));
                let mut codes = Vec::new();
                let mut count = 0;
                self.parents.retain(|id, (code, n)| {
                    let value = match column {
                        "n" => *n,
                        "id" => Some(*id),
                        _ => *code,
                    };
                    let is_gone = condition.is_met(value);
                    if is_gone {
                        count += 1;
                        // A parent without a code has no children.
                        codes.extend(*code);
                    }
                    !is_gone
                });
                let owned = self.owned.len();
                self.owned
                    .retain(|_, p| !p.is_some_and(|p| codes.contains(&p)));
                seen.cascaded += owned - self.owned.len();
                let linked: Vec<_> = self.linked.iter().map(|(id, row)| (*id, *row)).collect();
                for (id, (q, v)) in linked {
                    if q.is_some_and(|q| codes.contains(&q)) {
                        self.linked.insert(id, (None, v));
                        self.fire("UPDATE", id, Some(q), None, v);
                        seen.unlinked += 1;
                    }
                }
                (sql, Ok(count))
            }
            7 | 8 => {
                let (id, p) = (id(random), code(random));
                let sql = format!("INSERT INTO owned VALUES ({id}, {})", text(p));
                let mut reasons = Vec::new();
                if self.owned.contains_key(&id) {
                    reasons.push(Refused::Duplicate);
                }
                if p.is_some() && !self.has_code(p) {
                    reasons.push(Refused::NoParent);
                }
                if !reasons.is_empty() {
                    return (sql, Err(reasons));
                }
                self.owned.insert(id, p);
                (sql, Ok(1))
            }
            9 => {
                let p = code(random);
                let column = ["id", "p"][random.below(2)];
                let sql = format!(
                    "UPDATE owned SET p = {} WHERE {}",
                    text(p),
                    condition.sql(column)
                );
                let mut count = 0;
                for (id, old) in &mut self.owned {
                    if condition.is_met(if column == "id" { Some(*id) } else { *old }) {
                        *old = p;
                        count += 1;
                    }
                }
                if count > 0 && p.is_some() && !self.has_code(p) {
                    return (sql, Err(vec![Refused::NoParent]));
                }
                (sql, Ok(count))
            }
            10 => {
                let (id, q, v) = (id(random), code(random), number(random, -3, 9));
                let sql = format!("INSERT INTO linked VALUES ({id}, {}, {})", text(q), text(v));
                (sql, self.insert_linked(id, q, Self::floored(v)))
            }
            11 => {
                let (id, q, v) = (id(random), code(random), number(random, -3, 9));
                let limit = random.below(9) as i64;
                let sql = format!(
                    "INSERT INTO linked VALUES ({id}, {}, {}) ON CONFLICT (id) \
                     DO UPDATE SET q = excluded.q, v = excluded.v WHERE linked.v < {limit}",
                    text(q),
                    text(v)
                );
                // The trigger before the insert has changed the row that is offered.
                let v = Self::floored(v);
                let Some((old_q, old_v)) = self.linked.get(&id).copied() else {
                    return (sql, self.insert_linked(id, q, v));
                };
                if !old_v.is_some_and(|old| old < limit) {
                    seen.left_on_conflict += 1;
                    return (sql, Ok(0));
                }
                if q.is_some() && !self.has_code(q) {
                    return (sql, Err(vec![Refused::NoParent]));
                }
                self.linked.insert(id, (q, v));
                self.fire("UPDATE", id, Some(old_q), q, v);
                seen.updated_on_conflict += 1;
                (sql, Ok(1))
            }
            12 => {
                let more = random.below(7) as i64 - 3;
                let column = ["v", "id", "q"][random.below(3)];
                let sql = format!(
                    "UPDATE linked SET v = v + {more} WHERE {}",
                    condition.sql(column)
                );
                let rows: Vec<_> = self.linked.iter().map(|(id, row)| (*id, *row)).collect();
                let mut count = 0;
                for (id, (q, v)) in rows {
                    let value = match column {
                        "v" => v,
                        "id" => Some(id),
                        _ => q,
                    };
                    if condition.is_met(value) {
                        let v = Self::floored(v.map(|v| v + more));
                        self.linked.insert(id, (q, v));
                        self.fire("UPDATE", id, Some(q), q, v);
                        count += 1;
                    }
                }
                (sql, Ok(count))
            }
            13 => {
                let new = code(random);
                let column = ["v", "id", "q"][random.below(3)];
                let sql = format!(
                    "UPDATE linked SET q = {} WHERE {}",
                    text(new),
                    condition.sql(column)
                );
                let rows: Vec<_> = self.linked.iter().map(|(id, row)| (*id, *row)).collect();
                let mut count = 0;
                for (id, (q, v)) in rows {
                    let value = match column {
                        "v" => v,
                        "id" => Some(id),
                        _ => q,
                    };
                    if condition.is_met(value) {
                        self.linked.insert(id, (new, v));
                        self.fire("UPDATE", id, Some(q), new, v);
                        count += 1;
                    }
                }
                if count > 0 && new.is_some() && !self.has_code(new) {
                    return (sql, Err(vec![Refused::NoParent]));
                }
                (sql, Ok(count))
            }
            _ => {
                let (table, column) =
                    [("owned", "p"), ("linked", "v"), ("linked", "q")][random.below(3)];
                let sql = format!("DELETE FROM {table} WHERE {}", condition.sql(column));
                let before = self.owned.len() + self.linked.len();
                match column {
                    "p" => self.owned.retain(|_, p| !condition.is_met(*p)),
                    "v" => self.linked.retain(|_, (_, v)| !condition.is_met(*v)),
                    _ => self.linked.retain(|_, (q, _)| !condition.is_met(*q)),
                }
                let count = before - self.owned.len() - self.linked.len();
                (sql, Ok(count as u64))
            }
        }
    }

    /// The tables as `rows` shows them.
    fn shown(&self) -> [String; 4] {
        let join = |rows: Vec<String>| rows.join(", ");
        let parents = self.parents.iter();
        let owned = self.owned.iter();
        let linked = self.linked.iter();
        let mut log = self.log.clone();
        log.sort();
        [
            join(
                parents
                    .map(|(id, (code, n))| format!("{id}|{}|{}", text(*code), text(*n)))
                    .collect(),
            ),
            join(owned.map(|(id, p)| format!("{id}|{}", text(*p))).collect()),
            join(
                linked
                    .map(|(id, (q, v))| format!("{id}|{}|{}", text(*q), text(*v)))
                    .collect(),
            ),
            join(log),
        ]
    }
}

fn random_writes_match_the_model(mut random: Random, statements: usize, seen: &mut Seen) {
    let db = Database::new(MemoryStore::new());
    for sql in SCHEMA {
        run(&db, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }
    let mut model = Model::default();
    let mut history = Vec::new();
    for _ in 0..statements {
        let logged = model.log.len();
        let (sql, expected) = model.step(&mut random, seen);
        history.push(sql.clone());
        let history = || history.join(";\n");
        match (run(&db, &sql), &expected) {
            (Ok(result), Ok(changes)) => {
                assert_eq!(
                    result.changes,
                    *changes,
                    "the rows changed by the last of\n{}",
                    history()
                );
                seen.changed += usize::from(*changes > 0);
            }
            (Err(error), Err(reasons)) => {
                let reason = match error {
                    Error::DuplicateKey(_) | Error::DuplicateValue(_) => Refused::Duplicate,
                    Error::MissingParent { .. } => Refused::NoParent,
                    Error::StillReferenced { .. } => Refused::Needed,
                    other => panic!("{other} after\n{}", history()),
                };
                assert!(
                    reasons.contains(&reason),
                    "{reason:?}, not {reasons:?}, after\n{}",
                    history()
                );
                match reason {
                    Refused::Duplicate => seen.duplicates += 1,
                    Refused::NoParent => seen.no_parents += 1,
                    Refused::Needed => seen.needed += 1,
                }
            }
            (Ok(_), Err(reasons)) => panic!("not refused as {reasons:?}:\n{}", history()),
            (Err(error), Ok(_)) => panic!("{error} after\n{}", history()),
        }
        seen.logged += model.log.len() - logged;
        let found = [
            "SELECT id, code, n FROM p ORDER BY id",
            "SELECT id, p FROM owned ORDER BY id",
            "SELECT id, q, v FROM linked ORDER BY id",
            "SELECT what FROM log ORDER BY what",
        ]
        .map(|sql| rows(&db, sql));
        assert_eq!(
            found,
            model.shown(),
            "p, owned, linked and log after\n{}",
            history()
        );
    }
    let snapshot = wait(db.read(MAIN_BRANCH)).unwrap();
    assert_eq!(wait(check_integrity(&snapshot)).unwrap(), [""; 0]);
}

#[test]
fn random_writes_do_what_postgresql_does() {
    let mut seen = Seen::default();
    for seed in 0..60 {
        with_seed(seed, || {
            random_writes_match_the_model(Random::from_seed(seed), 200, &mut seen);
        });
    }
    // Otherwise it could pass without doing what it is for.
    assert!(seen.changed > 2_000 && seen.logged > 300, "{seen:?}");
    assert!(
        seen.duplicates > 500 && seen.no_parents > 500 && seen.needed > 20,
        "{seen:?}"
    );
    assert!(seen.cascaded > 100 && seen.unlinked > 100, "{seen:?}");
    assert!(
        seen.updated_on_conflict > 50 && seen.left_on_conflict > 100,
        "{seen:?}"
    );
}

#[test]
#[ignore = "runs for as long as VISALDB_SIM_MINUTES says"]
fn random_writes_do_what_postgresql_does_with_new_seeds() {
    for_long(|seed| {
        random_writes_match_the_model(Random::from_seed(seed), 150, &mut Seen::default());
    });
}
