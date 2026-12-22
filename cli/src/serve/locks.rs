//! Advisory locks, which `pg_advisory_lock` and the like take, such as tools that change the
//! schema so that two of them never do at once. As in PostgreSQL, a session has them until it
//! unlocks them or ends, they are of one database, and a session can take one more than once.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use tokio::sync::{Mutex as Lock, OwnedMutexGuard};

/// The locks of one database.
#[derive(Default)]
pub struct Locks(Mutex<HashMap<i64, Arc<Lock<()>>>>);

/// The locks that one session has, with how often it took each one.
#[derive(Default)]
pub struct Held(HashMap<i64, (OwnedMutexGuard<()>, usize)>);

impl Locks {
    fn lock_of(&self, key: i64) -> Arc<Lock<()>> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.entry(key).or_default().clone()
    }
}

impl Held {
    /// Takes the lock, waiting for another session to unlock it if `wait`. Returns whether it
    /// has it now.
    pub async fn take(&mut self, locks: &Locks, key: i64, wait: bool) -> bool {
        if let Some((_, count)) = self.0.get_mut(&key) {
            *count += 1;
            return true;
        }
        let lock = locks.lock_of(key);
        let guard = match wait {
            true => lock.lock_owned().await,
            false => match lock.try_lock_owned() {
                Ok(guard) => guard,
                Err(_) => return false,
            },
        };
        self.0.insert(key, (guard, 1));
        true
    }

    /// Unlocks it once. Returns whether the session had it.
    pub fn release(&mut self, key: i64) -> bool {
        let Some((_, count)) = self.0.get_mut(&key) else {
            return false;
        };
        *count -= 1;
        if *count == 0 {
            self.0.remove(&key);
        }
        true
    }

    pub fn release_all(&mut self) {
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_is_had_by_one_session_at_a_time() {
        crate::block_on(one_at_a_time());
    }

    async fn one_at_a_time() {
        let locks = Locks::default();
        let (mut first, mut second) = (Held::default(), Held::default());
        assert!(first.take(&locks, 7, true).await);
        // Again by the same session, which then has to unlock it twice.
        assert!(first.take(&locks, 7, false).await);
        assert!(!second.take(&locks, 7, false).await);
        assert!(second.take(&locks, 8, false).await);
        assert!(first.release(7));
        assert!(!second.take(&locks, 7, false).await);
        assert!(first.release(7));
        assert!(!first.release(7));
        assert!(second.take(&locks, 7, false).await);
        // Those of a session that ends are unlocked.
        drop(second);
        assert!(first.take(&locks, 7, false).await);
        assert!(first.take(&locks, 8, false).await);
        first.release_all();
        assert!(Held::default().take(&locks, 8, false).await);
    }
}
