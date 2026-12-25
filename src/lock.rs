//! Run lock: a non-blocking exclusive flock on a lock file, so two Runs never
//! overlap. The lock is released when the returned guard is dropped (or the
//! process exits).

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

use rustix::fs::{flock, FlockOperation};

#[derive(Debug)]
pub struct RunLock {
    _file: File,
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
            Ok(()) => Ok(Some(RunLock { _file: file })),
            Err(e) if e == rustix::io::Errno::WOULDBLOCK => Ok(None),
            Err(e) => Err(e.into()),
        }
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
        let copy = lock._file.try_clone().unwrap();
        assert!(RunLock::try_acquire(&path).unwrap().is_none());
        drop(lock);
        assert!(
            RunLock::try_acquire(&path).unwrap().is_some(),
            "the copy kept the lock"
        );
        drop(copy);
    }
}
