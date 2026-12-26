//! Changes take turns, first come first served, while waiting without blocking the thread.
//!
//! A waiter that is dropped leaves the line, and if the turn was already given to it, gives it
//! on. So a client that disconnects while it waits cannot keep everyone else waiting.

use std::{
    collections::VecDeque,
    future::poll_fn,
    sync::{Mutex, MutexGuard, PoisonError},
    task::{Poll, Waker},
};

#[derive(Default)]
pub struct Turns(Mutex<State>);

#[derive(Default)]
struct State {
    /// Someone has the turn, or it was given to `given` who has not taken it yet.
    taken: bool,
    given: Option<u64>,
    next_ticket: u64,
    waiting: VecDeque<(u64, Waker)>,
    /// How often someone had to wait, for tests.
    #[cfg(test)]
    waits: usize,
}

/// The turn, until this is dropped.
pub struct Turn<'a>(&'a Turns);

impl Turns {
    pub async fn take(&self) -> Turn<'_> {
        let mut waiter = Waiter {
            turns: self,
            ticket: None,
        };
        poll_fn(|context| {
            let mut state = self.lock();
            match waiter.ticket {
                None if !state.taken => {
                    state.taken = true;
                    return Poll::Ready(());
                }
                None => {
                    let ticket = state.next_ticket;
                    state.next_ticket += 1;
                    state.waiting.push_back((ticket, context.waker().clone()));
                    waiter.ticket = Some(ticket);
                    #[cfg(test)]
                    {
                        state.waits += 1;
                    }
                }
                Some(ticket) if state.given == Some(ticket) => {
                    state.given = None;
                    waiter.ticket = None;
                    return Poll::Ready(());
                }
                Some(ticket) => {
                    let place = state.waiting.iter_mut().find(|(each, _)| *each == ticket);
                    place.expect("a waiter is in line").1 = context.waker().clone();
                }
            }
            Poll::Pending
        })
        .await;
        Turn(self)
    }

    /// Takes the turn if nobody has it.
    pub fn try_take(&self) -> Option<Turn<'_>> {
        let mut state = self.lock();
        let is_free = !state.taken;
        state.taken = true;
        // `then` and not `then_some`, which would drop a turn that this does not have.
        is_free.then(|| Turn(self))
    }

    #[cfg(test)]
    pub fn waits(&self) -> usize {
        self.lock().waits
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    /// Gives the turn to the next in line, or to no one.
    fn give_on(&mut self) {
        match self.waiting.pop_front() {
            Some((ticket, waker)) => {
                self.given = Some(ticket);
                waker.wake();
            }
            None => self.taken = false,
        }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.lock().give_on();
    }
}

struct Waiter<'a> {
    turns: &'a Turns,
    ticket: Option<u64>,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        let Some(ticket) = self.ticket else {
            return;
        };
        let mut state = self.turns.lock();
        if state.given == Some(ticket) {
            state.given = None;
            state.give_on();
        } else {
            state.waiting.retain(|(each, _)| *each != ticket);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Wake},
    };

    use super::*;

    struct Count(AtomicUsize);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn poll<F: Future>(future: std::pin::Pin<&mut F>, count: &Arc<Count>) -> Poll<F::Output> {
        future.poll(&mut Context::from_waker(&Waker::from(count.clone())))
    }

    #[test]
    fn first_come_first_served() {
        let turns = Turns::default();
        let woken = Arc::new(Count(AtomicUsize::new(0)));
        let first = crate::test_util::run(turns.take());
        let mut second = pin!(turns.take());
        let mut third = pin!(turns.take());
        assert!(poll(second.as_mut(), &woken).is_pending());
        assert!(poll(third.as_mut(), &woken).is_pending());
        drop(first);
        assert_eq!(woken.0.load(Ordering::Relaxed), 1);
        // The third is not next.
        assert!(poll(third.as_mut(), &woken).is_pending());
        let Poll::Ready(second) = poll(second.as_mut(), &woken) else {
            panic!("the second should have the turn");
        };
        drop(second);
        assert!(poll(third.as_mut(), &woken).is_ready());
    }

    #[test]
    fn a_waiter_that_leaves_gives_the_turn_on() {
        let turns = Turns::default();
        let woken = Arc::new(Count(AtomicUsize::new(0)));
        let first = crate::test_util::run(turns.take());
        let mut second = Box::pin(turns.take());
        let mut third = pin!(turns.take());
        assert!(poll(second.as_mut(), &woken).is_pending());
        assert!(poll(third.as_mut(), &woken).is_pending());
        // The turn is given to the second, which leaves before it takes it.
        drop(first);
        drop(second);
        assert!(poll(third.as_mut(), &woken).is_ready());
    }

    #[test]
    fn a_waiter_that_leaves_early_is_skipped() {
        let turns = Turns::default();
        let woken = Arc::new(Count(AtomicUsize::new(0)));
        let first = crate::test_util::run(turns.take());
        let mut second = Box::pin(turns.take());
        assert!(poll(second.as_mut(), &woken).is_pending());
        drop(second);
        drop(first);
        // No one is waiting, so the turn is free.
        assert!(poll(pin!(turns.take()), &woken).is_ready());
    }
}
