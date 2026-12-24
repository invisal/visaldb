//! Stops a statement that runs, from another thread or once it takes too long.
//!
//! What runs in [`Interrupt::run`] fails with [`Error::Canceled`] soon after: long work calls
//! [`check`] for each page, change or row, and what waits, such as for a lock or for S3, is
//! dropped. The work does not need the `Interrupt` for that: while its future is polled, the
//! thread knows it.
//!
//! A commit must not be stopped, as nobody would know whether it is saved, so it runs in
//! [`shield`]. The same is true for whatever else changes the store.

use std::{
    cell::RefCell,
    future::poll_fn,
    pin::pin,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    task::Waker,
    time::{Duration, Instant},
};

use crate::{Error, Result};

thread_local! {
    /// Of the work that this thread polls now, unless it is shielded.
    static CURRENT: RefCell<Option<Arc<Interrupt>>> = const { RefCell::new(None) };
}

/// Why a statement was stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// Someone asked for it.
    Request,
    /// It took longer than it may.
    Timeout,
}

/// Looking at the clock takes longer than the rest of a check, so only every so many do.
const LOOK_EVERY: u32 = 16;

const REQUEST: u8 = 1;
const TIMEOUT: u8 = 2;

/// For one connection, whose statements run one after the other.
#[derive(Debug)]
pub struct Interrupt {
    /// 0, `REQUEST` or `TIMEOUT`.
    asked: AtomicU8,
    /// In nanoseconds after `start`, or `u64::MAX` for none.
    deadline: AtomicU64,
    start: Instant,
    checks: AtomicU32,
    /// How many shields are around what runs.
    shields: AtomicUsize,
    /// Wakes the work if it waits.
    waker: Mutex<Option<Waker>>,
    /// How many more checks succeed, to stop work at any of them.
    #[cfg(test)]
    pub(crate) checks_left: AtomicU64,
}

impl Default for Interrupt {
    fn default() -> Self {
        Self {
            asked: AtomicU8::new(0),
            deadline: AtomicU64::new(u64::MAX),
            start: Instant::now(),
            checks: AtomicU32::new(0),
            shields: AtomicUsize::new(0),
            waker: Mutex::default(),
            #[cfg(test)]
            checks_left: AtomicU64::new(u64::MAX),
        }
    }
}

impl Interrupt {
    /// Stops what runs now. Without anything, it stops the next work, unless `reset` comes
    /// first.
    pub fn ask(&self, cause: Cause) {
        let asked = match cause {
            Cause::Request => REQUEST,
            Cause::Timeout => TIMEOUT,
        };
        // The first one counts.
        let order = Ordering::SeqCst;
        let _ = self.asked.compare_exchange(0, asked, order, order);
        let waker = self.waker.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(waker) = &*waker {
            waker.wake_by_ref();
        }
    }

    /// Forgets what was asked before, as it was about something that has ended.
    pub fn reset(&self) {
        self.asked.store(0, Ordering::SeqCst);
        self.deadline.store(u64::MAX, Ordering::Relaxed);
    }

    /// Fails if it was asked to stop, or once the time is over.
    pub fn check(&self) -> Result<()> {
        #[cfg(test)]
        if self.checks_left.fetch_sub(1, Ordering::Relaxed) == 0 {
            self.ask(Cause::Request);
        }
        if self.deadline.load(Ordering::Relaxed) != u64::MAX {
            self.look_at_clock();
        }
        match self.asked.load(Ordering::Relaxed) {
            0 => Ok(()),
            TIMEOUT => Err(Error::Canceled(Cause::Timeout)),
            _ => Err(Error::Canceled(Cause::Request)),
        }
    }

    #[cold]
    fn look_at_clock(&self) {
        // Only the thread that runs the work counts, so nothing is lost.
        let checks = self.checks.load(Ordering::Relaxed);
        self.checks.store(checks.wrapping_add(1), Ordering::Relaxed);
        if checks.is_multiple_of(LOOK_EVERY)
            && self.start.elapsed().as_nanos() >= self.deadline.load(Ordering::Relaxed).into()
        {
            self.ask(Cause::Timeout);
        }
    }

    /// Runs `work`, which ends with [`Error::Canceled`] if it is asked to stop, or if it takes
    /// longer than `limit`. If it was waiting, it is dropped, so this must be fine at each of
    /// its `await`s that is not in a [`shield`].
    ///
    /// Work that waits does not see that the time is over: whoever runs it must then call
    /// `ask`, with a timer.
    pub async fn run<T>(
        self: &Arc<Self>,
        limit: Option<Duration>,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let deadline = limit.map_or(u64::MAX, |limit| {
            u64::try_from((self.start.elapsed() + limit).as_nanos()).unwrap_or(u64::MAX)
        });
        self.deadline.store(deadline, Ordering::Relaxed);
        let mut work = pin!(work);
        poll_fn(|context| {
            {
                // Before looking at `asked`, so that nothing asked after that is missed.
                let mut waker = self.waker.lock().unwrap_or_else(PoisonError::into_inner);
                match &mut *waker {
                    Some(waker) => waker.clone_from(context.waker()),
                    none => *none = Some(context.waker().clone()),
                }
            }
            if self.shields.load(Ordering::Relaxed) == 0 {
                self.check()?;
            }
            let _entered = Entered::new(Some(self.clone()));
            work.as_mut().poll(context)
        })
        .await
    }
}

/// Fails if the work that this thread runs was asked to stop. Without an [`Interrupt`] around
/// it, this does nothing.
///
/// It takes a nanosecond or two. Where a row takes not much longer, use [`Sometimes`].
#[inline]
pub fn check() -> Result<()> {
    CURRENT.with_borrow(|current| match current {
        Some(interrupt) => interrupt.check(),
        None => Ok(()),
    })
}

/// Calls [`check`] only sometimes, for loops that take a few nanoseconds for each row.
#[derive(Default)]
pub struct Sometimes(u8);

impl Sometimes {
    #[inline]
    pub fn check(&mut self) -> Result<()> {
        self.0 = self.0.wrapping_add(1);
        match self.0 {
            0 => check(),
            _ => Ok(()),
        }
    }
}

/// Runs `work` to its end, whatever is asked. Then [`check`] in it never fails.
pub async fn shield<T>(work: impl Future<Output = T>) -> T {
    let current = CURRENT.with_borrow(Clone::clone);
    let _shield = current.map(Shield::new);
    let mut work = pin!(work);
    poll_fn(|context| {
        let _entered = Entered::new(None);
        work.as_mut().poll(context)
    })
    .await
}

struct Shield(Arc<Interrupt>);

impl Shield {
    fn new(interrupt: Arc<Interrupt>) -> Self {
        interrupt.shields.fetch_add(1, Ordering::Relaxed);
        Self(interrupt)
    }
}

impl Drop for Shield {
    fn drop(&mut self) {
        self.0.shields.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Sets what `CURRENT` is, until it is dropped.
struct Entered {
    before: Option<Arc<Interrupt>>,
}

impl Entered {
    fn new(current: Option<Arc<Interrupt>>) -> Self {
        Self {
            before: CURRENT.replace(current),
        }
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        CURRENT.set(self.before.take());
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, future::pending, task::Poll, thread};

    use super::*;
    use crate::test_util::block_on;

    const LONG: Duration = Duration::from_secs(3600);

    #[test]
    fn work_that_calculates_is_stopped() {
        let interrupt = Arc::new(Interrupt::default());
        let asking = interrupt.clone();
        let work = async || {
            loop {
                check()?;
            }
        };
        let asked = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            asking.ask(Cause::Request);
        });
        let result: Result<()> = block_on(interrupt.run(None, work()));
        assert!(matches!(result, Err(Error::Canceled(Cause::Request))));
        asked.join().unwrap();
        // The request is still there for what comes next, until it is forgotten.
        assert!(block_on(interrupt.run(None, async { Ok(1) })).is_err());
        interrupt.reset();
        assert_eq!(block_on(interrupt.run(None, async { Ok(1) })).unwrap(), 1);
        let result: Result<()> = block_on(interrupt.run(Some(Duration::from_millis(20)), work()));
        assert!(matches!(result, Err(Error::Canceled(Cause::Timeout))));
        // Outside, nothing is stopped.
        check().unwrap();
    }

    #[test]
    fn work_that_waits_is_stopped() {
        let interrupt = Arc::new(Interrupt::default());
        let asking = interrupt.clone();
        let asked = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            asking.ask(Cause::Request);
        });
        let result: Result<()> = block_on(interrupt.run(Some(LONG), pending()));
        assert!(matches!(result, Err(Error::Canceled(Cause::Request))));
        asked.join().unwrap();
    }

    #[test]
    fn a_shield_lets_the_work_end() {
        let interrupt = Arc::new(Interrupt::default());
        let has_waited = Cell::new(false);
        let work = async {
            let saved = shield(async {
                interrupt.ask(Cause::Request);
                check()?;
                // Waits once, where other work would be dropped.
                poll_fn(|context| {
                    context.waker().wake_by_ref();
                    match has_waited.replace(true) {
                        true => Poll::Ready(()),
                        false => Poll::Pending,
                    }
                })
                .await;
                check()
            });
            saved.await?;
            Ok(check().is_err())
        };
        assert!(block_on(interrupt.run(None, work)).unwrap());
    }
}
