//! Run lock: a non-blocking exclusive flock on a lock file, so two Runs never
//! overlap. The lock is released when the returned guard is dropped, even while
//! a child process still holds a copy of the file (or when the process exits).

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

use rustix::fs::{flock, FlockOperation};

#[derive(Debug)]
pub struct RunLock {
    file: File,
}

impl RunLock {
    /// Take the lock, or `Ok(None)` when another Run holds it.
    pub fn try_acquire(path: &Path) -> io::Result<Option<RunLock>> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Some(RunLock { file })),
            Err(e) if e == rustix::io::Errno::WOULDBLOCK => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

impl Drop for RunLock {
    /// Unlock, not just close: a flock belongs to the open file, and a child
    /// process started meanwhile holds a copy of it until it runs its own
    /// program. Closing only our handle would leave the lock with that copy.
    fn drop(&mut self) {
        // It can't fail on a file we locked, and closing follows anyway.
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_lock_is_free_while_a_copy_of_its_file_is_still_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.lock");
        let lock = RunLock::try_acquire(&path).unwrap().expect("first lock");
        // What a child process holds between its fork and its exec (#29).
        let copy = lock.file.try_clone().unwrap();
        assert!(RunLock::try_acquire(&path).unwrap().is_none());
        drop(lock);
        assert!(
            RunLock::try_acquire(&path).unwrap().is_some(),
            "the copy kept the lock"
        );
        drop(copy);
    }
}
