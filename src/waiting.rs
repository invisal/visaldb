//! Who waits for a message of a queue table, with `TAKE ... WAIT`.
//!
//! A `TAKE` that found nothing waits here until a message may be there: one was added, or one
//! that someone held is free again. Whoever makes that happen calls `wake`.
//!
//! This is only a hint, as `Held` is. Who is woken takes again and may find nothing, and
//! who is not woken takes again when its time is over. So a wake that is one too many or
//! one too few delays a message, and never loses one.

use std::{
    future::poll_fn,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Poll, Waker},
};

#[derive(Default)]
pub struct Waiting {
    /// How many listen, so that a commit does not lock anything if nobody does.
    count: AtomicUsize,
    listeners: Mutex<Vec<Entry>>,
}

struct Entry {
    branch: String,
    table: u32,
    state: Arc<State>,
}

#[derive(Default)]
struct State {
    is_woken: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl Waiting {
    /// Listens for messages of a queue table, from now until the listener is dropped. Listen
    /// before taking: what is added after that is then never missed.
    pub fn listen(&self, branch: &str, table: u32) -> Listener<'_> {
        let state = Arc::<State>::default();
        self.lock().push(Entry {
            branch: branch.to_owned(),
            table,
            state: state.clone(),
        });
        self.count.fetch_add(1, Ordering::SeqCst);
        Listener {
            waiting: self,
            state,
        }
    }

    /// Says that `count` messages of a table may be there to take. Wakes that many of those
    /// that listen and are not woken yet, so that one message does not wake everyone.
    pub fn wake(&self, branch: &str, table: u32, count: usize) {
        if count == 0 || self.count.load(Ordering::SeqCst) == 0 {
            return;
        }
        let listeners = self.lock();
        let listeners = listeners
            .iter()
            .filter(|entry| entry.table == table && entry.branch == branch);
        let mut left = count;
        for entry in listeners {
            if left == 0 {
                break;
            }
            if !entry.state.is_woken.swap(true, Ordering::SeqCst) {
                left -= 1;
                if let Some(waker) = &*lock(&entry.state.waker) {
                    waker.wake_by_ref();
                }
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Entry>> {
        lock(&self.listeners)
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One `TAKE ... WAIT`, from before it takes the first time to its end.
pub struct Listener<'a> {
    waiting: &'a Waiting,
    state: Arc<State>,
}

impl Listener<'_> {
    /// Waits until `wake` was called for this one since the last time that this returned,
    /// also if that was before this call.
    pub async fn woken(&self) {
        poll_fn(|context| {
            // Before looking, so that a wake after the look finds the waker.
            *lock(&self.state.waker) = Some(context.waker().clone());
            match self.state.is_woken.swap(false, Ordering::SeqCst) {
                true => Poll::Ready(()),
                false => Poll::Pending,
            }
        })
        .await;
    }
}

impl Drop for Listener<'_> {
    fn drop(&mut self) {
        let mut listeners = self.waiting.lock();
        let found = listeners
            .iter()
            .position(|entry| Arc::ptr_eq(&entry.state, &self.state));
        if let Some(position) = found {
            listeners.swap_remove(position);
            self.waiting.count.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{future::Future, pin::pin, task::Context};

    use super::*;

    fn is_woken(listener: &Listener<'_>) -> bool {
        let mut context = Context::from_waker(Waker::noop());
        pin!(listener.woken()).poll(&mut context).is_ready()
    }

    #[test]
    fn as_many_are_woken_as_there_are_messages() {
        let waiting = Waiting::default();
        waiting.wake("main", 1, 5);
        let listeners: Vec<_> = (0..4).map(|_| waiting.listen("main", 1)).collect();
        let (other_table, other_branch) = (waiting.listen("main", 2), waiting.listen("dev", 1));
        // What was before nobody hears.
        assert!(listeners.iter().all(|each| !is_woken(each)));
        waiting.wake("main", 1, 1);
        waiting.wake("main", 1, 2);
        let woken = listeners.iter().filter(|each| is_woken(each)).count();
        assert_eq!(woken, 3);
        assert!(!is_woken(&other_table) && !is_woken(&other_branch));
        // Once for each wake.
        assert!(listeners.iter().all(|each| !is_woken(each)));
        waiting.wake("main", 1, 100);
        assert!(listeners.iter().all(is_woken));
        drop((listeners, other_table, other_branch));
        assert!(waiting.is_empty());
        assert_eq!(waiting.count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_wake_before_the_wait_is_kept() {
        let waiting = Waiting::default();
        let listener = waiting.listen("main", 1);
        waiting.wake("main", 1, 1);
        waiting.wake("main", 1, 1);
        assert!(is_woken(&listener));
        assert!(!is_woken(&listener));
    }
}
