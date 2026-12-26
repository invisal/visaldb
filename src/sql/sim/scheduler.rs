//! Runs the clients in one thread. The seed decides who continues next.

use std::{
    cell::RefCell,
    collections::HashSet,
    marker::PhantomData,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Wake, Waker},
};

use super::{
    client::Client,
    model::Model,
    store::{Db, let_others_continue},
    workload::Workload,
};
use crate::{Error, store::s3::sim::is_simulated, test_util::Random};

const CLIENTS: u32 = 6;

/// Knows whether someone was woken up.
struct Flag(AtomicBool);

impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Relaxed);
    }
}

type Task<'a> = (Arc<Flag>, Pin<Box<dyn Future<Output = ()> + 'a>>);

fn start<'a, W: Workload>(
    db: &'a Db,
    id: u32,
    model: &'a RefCell<Model>,
    random: &mut Random,
) -> Task<'a> {
    let mut client = Client {
        db,
        id,
        model,
        random: Random::from_seed(random.next()),
    };
    let flag = Arc::new(Flag(AtomicBool::new(true)));
    let work = async move {
        loop {
            let_others_continue().await;
            W::step(&mut client).await;
        }
    };
    (flag, Box::pin(work))
}

/// What the server does for each database next to its clients: it uploads the local log, and
/// deletes what nobody needs any more.
fn start_care<'a>(db: &'a Db, model: &'a RefCell<Model>, random: &mut Random) -> Task<'a> {
    let mut random = Random::from_seed(random.next());
    let store = &db.store().store().store;
    let flag = Arc::new(Flag(AtomicBool::new(true)));
    let work = async move {
        loop {
            for _ in 0..random.below(20) {
                let_others_continue().await;
            }
            let result = store.flush().await;
            let is_flushed = check(result).unwrap_or(false);
            model.borrow_mut().counts.flushed += usize::from(is_flushed);
            if random.below(4) == 0 {
                let deleted = check(store.reclaim().await).unwrap_or(0);
                model.borrow_mut().counts.reclaimed += deleted;
            }
            let_others_continue().await;
        }
    };
    (flag, Box::pin(work))
}

/// Returns `None` if a request failed.
fn check<T>(result: Result<T, Error>) -> Option<T> {
    match result {
        Err(error) if !is_simulated(&error) => panic!("{error}"),
        result => result.ok(),
    }
}

/// The clients of one session, and last the care of the database. Dropping them is a crash:
/// each stops wherever it is.
pub struct Clients<'a, W> {
    db: &'a Db,
    model: &'a RefCell<Model>,
    tasks: Vec<Task<'a>>,
    workload: PhantomData<W>,
}

impl<'a, W: Workload> Clients<'a, W> {
    pub fn start(db: &'a Db, model: &'a RefCell<Model>, random: &mut Random) -> Self {
        let tasks = (0..CLIENTS).map(|id| start::<W>(db, id, model, random));
        let mut tasks: Vec<_> = tasks.collect();
        tasks.push(start_care(db, model, random));
        Self {
            db,
            model,
            tasks,
            workload: PhantomData,
        }
    }

    /// Lets a random client continue, of those that can, and returns which one it was.
    pub fn continue_one(&mut self, random: &mut Random) -> usize {
        let is_ready = |index: &usize| self.tasks[*index].0.0.load(Ordering::Relaxed);
        let ready: Vec<_> = (0..self.tasks.len()).filter(is_ready).collect();
        assert!(!ready.is_empty(), "everyone waits forever");
        let index = ready[random.below(ready.len())];
        self.db.store().store().sim.tick();
        let (flag, work) = &mut self.tasks[index];
        flag.0.store(false, Ordering::Relaxed);
        let waker = Waker::from(flag.clone());
        let result = work.as_mut().poll(&mut Context::from_waker(&waker));
        assert!(result.is_pending(), "clients never finish");
        index
    }

    /// The connection of a random client breaks, and it starts again.
    pub fn break_connection(&mut self, random: &mut Random) {
        let index = random.below(CLIENTS as usize);
        self.tasks[index] = start::<W>(self.db, index as u32, self.model, random);
    }

    /// Everyone must get their turn at some time.
    pub fn check_nobody_waits_forever(&mut self, random: &mut Random) {
        let mut waiting: HashSet<_> = (0..self.tasks.len()).collect();
        for _ in 0..20_000 {
            waiting.remove(&self.continue_one(random));
            if waiting.is_empty() {
                break;
            }
        }
        assert!(waiting.is_empty(), "{waiting:?} wait forever");
    }
}
