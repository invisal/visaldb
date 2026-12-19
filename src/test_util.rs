use std::{
    pin::pin,
    task::{Context, Poll, Waker},
};

/// Runs a future that uses a local store. Those never return `Pending`, so the
/// future finishes on the first poll.
pub fn run<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("local stores should never wait"),
    }
}

/// A small random number generator (xorshift), so failures can be repeated.
pub struct Random(pub u64);

impl Random {
    pub fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }

    /// Few distinct bytes, so that keys often share prefixes.
    pub fn bytes(&mut self, max_len: usize) -> Vec<u8> {
        let len = self.below(max_len + 1);
        (0..len).map(|_| b"\x00ab\xff"[self.below(4)]).collect()
    }
}
