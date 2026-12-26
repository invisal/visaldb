//! Objects in memory that fail like a network does. One seed decides which requests fail.

use std::{
    future::poll_fn,
    io,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::Poll,
};

use crate::{
    store::{Error, MemoryObjects, ObjectStore, Put, Result},
    test_util::Random,
};

/// All clones are the same objects.
#[derive(Clone, Default)]
pub struct SimObjects {
    pub objects: MemoryObjects,
    faults: Arc<Mutex<Faults>>,
    /// Decides which requests take a while, if any do.
    pauses: Arc<Mutex<Option<Random>>>,
}

#[derive(Default)]
struct Faults {
    random: Random,
    /// One in this many requests fails, or none if 0.
    one_in: usize,
    paused: bool,
    /// Something failed since this was last asked.
    happened: bool,
    /// The next PUT waits once, before or after it arrives, so that a test can drop it.
    hold_next_put: Option<Hold>,
    /// The next PUT fails, after it arrived or not.
    fail_next_put: Option<Hold>,
    /// So many of the next PUTs of keys with this prefix fail.
    fail_puts_of: Option<(&'static str, Hold, usize)>,
    /// The requests so far.
    requests: Vec<Request>,
    /// What goes wrong at the request with this number.
    plan: Option<(usize, Failure)>,
    /// The plan was a crash, and it came. No request is answered any more.
    crashed: bool,
}

/// A request that a store made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub name: &'static str,
    /// Its first key, if it has several.
    pub key: String,
    pub key_count: usize,
}

/// What goes wrong at a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    pub when: When,
    /// The server crashes. Otherwise, the request returns an error.
    pub is_crash: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
    /// It does not arrive.
    Before,
    /// Of several keys, only the first half is deleted.
    Halfway,
    /// It arrives, but its answer is lost.
    After,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    BeforeArriving,
    AfterArriving,
}

#[derive(PartialEq, Eq)]
enum Fault {
    None,
    /// It fails without arriving.
    Before,
    /// It arrives, but its answer is lost.
    After,
}

const SIMULATED: &str = "simulated network failure";

fn error() -> Error {
    Error::Io(io::Error::other(SIMULATED))
}

/// Whether the error is one of those that these objects make up.
pub fn is_simulated(error: &Error) -> bool {
    matches!(error, Error::Io(error) if error.to_string() == SIMULATED)
}

impl SimObjects {
    pub fn with_faults(seed: u64, one_in: usize) -> Self {
        let objects = Self::default();
        {
            let mut faults = objects.lock();
            faults.random = Random::from_seed(seed);
            faults.one_in = one_in;
        }
        objects
    }

    fn lock(&self) -> MutexGuard<'_, Faults> {
        self.faults.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn hold_next_put(&self, hold: Hold) {
        self.lock().hold_next_put = Some(hold);
    }

    pub fn fail_next_put(&self, when: Hold) {
        self.lock().fail_next_put = Some(when);
    }

    pub fn fail_puts_of(&self, prefix: &'static str, when: Hold, times: usize) {
        self.lock().fail_puts_of = Some((prefix, when, times));
    }

    /// Plans what goes wrong at the request with this number, from 0 on.
    pub fn plan(&self, request: usize, failure: Failure) {
        self.lock().plan = Some((request, failure));
    }

    /// All requests so far, except those of `without_faults`.
    pub fn requests(&self) -> Vec<Request> {
        self.lock().requests.clone()
    }

    /// Whether the planned crash came. Then the store waits forever, and a test drops it.
    pub fn has_crashed(&self) -> bool {
        self.lock().crashed
    }

    /// Whether the request that should go wrong was made.
    pub fn has_planned_failure_passed(&self) -> bool {
        let faults = self.lock();
        let is_past = |(number, _): (usize, Failure)| faults.requests.len() > number;
        faults.plan.is_some_and(is_past)
    }

    /// The network of the next server works again.
    pub fn restart(&self) {
        let mut faults = self.lock();
        faults.crashed = false;
        faults.plan = None;
    }

    /// Remembers a request, and returns when the planned failure comes, if it is this one.
    async fn arrive(&self, name: &'static str, keys: &[String]) -> Result<Option<Failure>> {
        let planned = {
            let mut faults = self.lock();
            if faults.paused {
                return Ok(None);
            }
            let number = faults.requests.len();
            faults.requests.push(Request {
                name,
                key: keys.first().cloned().unwrap_or_default(),
                key_count: keys.len(),
            });
            let plan = faults.plan.filter(|(planned, _)| *planned == number);
            plan.map(|(_, failure)| failure)
        };
        if self.has_crashed() {
            std::future::pending::<()>().await;
        }
        match planned {
            Some(failure) if failure.when == When::Before => Err(self.go_wrong(failure).await),
            planned => Ok(planned),
        }
    }

    /// Returns the error, or never returns if it is a crash.
    async fn go_wrong(&self, failure: Failure) -> Error {
        if failure.is_crash {
            self.lock().crashed = true;
            std::future::pending::<()>().await;
        }
        error()
    }

    /// From now on, requests wait at random moments before they arrive, and before their answer
    /// does, so that others can continue in the middle of what a store does. `None` ends that.
    /// Not together with `run`, except inside `without_faults`.
    pub fn pause_requests(&self, random: Option<Random>) {
        *self.pauses.lock().unwrap_or_else(PoisonError::into_inner) = random;
    }

    async fn pause(&self) {
        let should_wait = {
            let mut pauses = self.pauses.lock().unwrap_or_else(PoisonError::into_inner);
            let is_paused = self.lock().paused;
            let random = pauses.as_mut().filter(|_| !is_paused);
            random.is_some_and(|random| random.below(3) == 0)
        };
        if should_wait {
            wait().await;
        }
    }

    /// Runs `work` without faults and pauses.
    pub fn without_faults<T>(&self, work: impl FnOnce() -> T) -> T {
        self.lock().paused = true;
        let result = work();
        self.lock().paused = false;
        result
    }

    /// Returns whether something failed since the last time this was asked.
    pub fn take_happened(&self) -> bool {
        std::mem::take(&mut self.lock().happened)
    }

    fn fault(&self, can_arrive: bool) -> Fault {
        let mut faults = self.lock();
        let one_in = faults.one_in;
        if faults.paused || one_in == 0 || faults.random.below(one_in) != 0 {
            return Fault::None;
        }
        faults.happened = true;
        if can_arrive && faults.random.below(2) == 0 {
            Fault::After
        } else {
            Fault::Before
        }
    }
}

/// Returns `Pending` once, as if waiting for the network.
async fn wait() {
    let mut waited = false;
    poll_fn(|context| {
        if std::mem::replace(&mut waited, true) {
            return Poll::Ready(());
        }
        context.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

impl ObjectStore for SimObjects {
    async fn put_new(&self, key: &str, bytes: Vec<u8>) -> Result<Put> {
        self.pause().await;
        let planned = self.arrive("PUT", &[key.to_owned()]).await?;
        let mut result = self.send_put_new(key, bytes).await;
        if let Some(failure) = planned {
            result = Err(self.go_wrong(failure).await);
        }
        self.pause().await;
        result
    }

    async fn get_range(&self, key: &str, start: u64, length: u64) -> Result<Option<Vec<u8>>> {
        self.pause().await;
        let planned = self.arrive("GET", &[key.to_owned()]).await?;
        let mut result = self.send_get_range(key, start, length).await;
        if let Some(failure) = planned {
            result = Err(self.go_wrong(failure).await);
        }
        self.pause().await;
        result
    }

    async fn list(&self, prefix: &str, after: Option<&str>) -> Result<Vec<String>> {
        self.pause().await;
        let planned = self.arrive("LIST", &[prefix.to_owned()]).await?;
        let mut result = self.send_list(prefix, after).await;
        if let Some(failure) = planned {
            result = Err(self.go_wrong(failure).await);
        }
        self.pause().await;
        result
    }

    async fn list_sizes(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        self.pause().await;
        let planned = self.arrive("LIST", &[prefix.to_owned()]).await?;
        let mut result = self.send_list_sizes(prefix).await;
        if let Some(failure) = planned {
            result = Err(self.go_wrong(failure).await);
        }
        self.pause().await;
        result
    }

    async fn delete(&self, keys: &[String]) -> Result<()> {
        self.pause().await;
        let planned = self.arrive("DELETE", keys).await?;
        let keys = match planned {
            Some(failure) if failure.when == When::Halfway => &keys[..keys.len() / 2],
            _ => keys,
        };
        let mut result = self.send_delete(keys).await;
        if let Some(failure) = planned {
            result = Err(self.go_wrong(failure).await);
        }
        self.pause().await;
        result
    }
}

/// The requests themselves, without pauses.
impl SimObjects {
    async fn send_put_new(&self, key: &str, bytes: Vec<u8>) -> Result<Put> {
        let hold = self.lock().hold_next_put.take();
        if hold == Some(Hold::BeforeArriving) {
            wait().await;
        }
        // A variable, because in the `match` the lock would be held during `self.fault`.
        let fail_next = {
            let mut faults = self.lock();
            let of = match &mut faults.fail_puts_of {
                Some((prefix, when, times)) if *times > 0 && key.starts_with(*prefix) => {
                    *times -= 1;
                    Some(*when)
                }
                _ => None,
            };
            faults.fail_next_put.take().or(of)
        };
        let fault = match fail_next {
            Some(Hold::BeforeArriving) => Fault::Before,
            Some(Hold::AfterArriving) => Fault::After,
            None => self.fault(true),
        };
        if fault == Fault::Before {
            return Err(error());
        }
        let put = self.objects.put_new(key, bytes).await;
        if hold == Some(Hold::AfterArriving) {
            wait().await;
        }
        if fault == Fault::After {
            return Err(error());
        }
        put
    }

    async fn send_get_range(&self, key: &str, start: u64, length: u64) -> Result<Option<Vec<u8>>> {
        if self.fault(false) == Fault::Before {
            return Err(error());
        }
        self.objects.get_range(key, start, length).await
    }

    async fn send_list(&self, prefix: &str, after: Option<&str>) -> Result<Vec<String>> {
        if self.fault(false) == Fault::Before {
            return Err(error());
        }
        self.objects.list(prefix, after).await
    }

    async fn send_list_sizes(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        if self.fault(false) == Fault::Before {
            return Err(error());
        }
        self.objects.list_sizes(prefix).await
    }

    async fn send_delete(&self, keys: &[String]) -> Result<()> {
        let fault = self.fault(true);
        if fault == Fault::Before {
            return Err(error());
        }
        self.objects.delete(keys).await?;
        if fault == Fault::After {
            return Err(error());
        }
        Ok(())
    }
}
