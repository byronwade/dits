//! Serializes commands that change a repository.
//!
//! The index, refs, and working tree are updated by read-modify-write. Two
//! commands doing that at once would silently drop one of the updates: both
//! load the index, both add their file, and the last writer wins. Every
//! operation that changes repository state therefore holds `.dits/repo.lock`
//! for its duration.
//!
//! The lock is an operating-system file lock, not the existence of a file, so
//! it disappears with the process that holds it. A crashed or killed command
//! never leaves the repository locked.

use std::{
    fs::{File, OpenOptions, TryLockError},
    io,
    path::Path,
    sync::{Arc, Mutex, PoisonError, Weak},
    time::{Duration, Instant},
};

use super::repository::RepoError;

const LOCK_FILE: &str = "repo.lock";
/// How long to wait for another command before giving up. Long enough for quick
/// commands to queue up behind each other, short enough to notice a stuck one.
const PATIENCE: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Holds the repository lock until dropped.
#[derive(Debug)]
pub struct RepoLock {
    /// The lock belongs to this open file and is released when it closes.
    _file: File,
}

/// The lock state of one open repository.
///
/// Operations are composed of smaller ones that also take the lock (a merge
/// performs a checkout and a commit). Within one `Repository` they share the
/// same guard instead of deadlocking on each other.
#[derive(Debug, Default)]
pub(crate) struct LockSlot(Mutex<Weak<RepoLock>>);

impl LockSlot {
    pub(crate) fn acquire(&self, dits_dir: &Path) -> Result<Arc<RepoLock>, RepoError> {
        self.acquire_within(dits_dir, PATIENCE)
    }

    fn acquire_within(
        &self,
        dits_dir: &Path,
        patience: Duration,
    ) -> Result<Arc<RepoLock>, RepoError> {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(held) = slot.upgrade() {
            return Ok(held);
        }

        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dits_dir.join(LOCK_FILE))?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if started.elapsed() < patience => {
                    std::thread::sleep(POLL_INTERVAL);
                },
                Err(TryLockError::WouldBlock) => return Err(RepoError::Locked),
                // Some network filesystems cannot lock files at all. Refusing
                // to work there would be worse than the unlikely race.
                Err(TryLockError::Error(error)) if error.kind() == io::ErrorKind::Unsupported => {
                    break
                },
                Err(TryLockError::Error(error)) => return Err(error.into()),
            }
        }

        let guard = Arc::new(RepoLock { _file: file });
        *slot = Arc::downgrade(&guard);
        Ok(guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BRIEFLY: Duration = Duration::from_millis(60);

    #[test]
    fn a_second_repository_handle_waits_for_the_first() {
        let temp = tempfile::tempdir().unwrap();
        let (first, second) = (LockSlot::default(), LockSlot::default());

        let held = first.acquire(temp.path()).unwrap();
        assert!(matches!(second.acquire_within(temp.path(), BRIEFLY), Err(RepoError::Locked)));

        drop(held);
        second.acquire_within(temp.path(), BRIEFLY).unwrap();
    }

    #[test]
    fn nested_operations_share_one_guard() {
        let temp = tempfile::tempdir().unwrap();
        let (slot, other) = (LockSlot::default(), LockSlot::default());

        let outer = slot.acquire(temp.path()).unwrap();
        let inner = slot.acquire_within(temp.path(), BRIEFLY).unwrap();
        drop(outer);
        // Still held by the inner guard.
        assert!(other.acquire_within(temp.path(), BRIEFLY).is_err());
        drop(inner);
        other.acquire_within(temp.path(), BRIEFLY).unwrap();
    }
}
