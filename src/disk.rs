//! Disk probe: free space available to the user on the volume holding a path
//! (statvfs `f_bavail * f_frsize`; Finder's "available incl. purgeable" is
//! deliberately not used).

use std::io;
use std::path::PathBuf;

pub trait DiskProbe {
    fn free_bytes(&self) -> io::Result<u64>;
}

/// The real probe: statvfs on `path` (the home dir, on the Data volume).
pub struct StatvfsProbe {
    pub path: PathBuf,
}

impl DiskProbe for StatvfsProbe {
    fn free_bytes(&self) -> io::Result<u64> {
        let s = rustix::fs::statvfs(&self.path)?;
        Ok(s.f_bavail.saturating_mul(s.f_frsize))
    }
}
