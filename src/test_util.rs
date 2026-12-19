use std::{
    pin::pin,
    task::{Context, Poll, Waker},
};

/// Runs a future that uses `MemoryStore`. The store never waits, so the future
/// finishes on the first poll.
pub fn run<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("MemoryStore should never wait"),
    }
}
