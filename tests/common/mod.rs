//! Shared test fakes: an In-use check where nothing runs, for Runs whose
//! Buckets never consult it.

use std::io;
use std::path::{Path, PathBuf};

use claude_janitor::in_use::{
    CargoQueue, InUseCheck, OpenFiles, Proc, ProcessTable, Processes, QueueWorker,
};

/// Nothing runs: every path is Idle.
pub struct Quiet;

impl ProcessTable for Quiet {
    fn command_lines(&self) -> io::Result<Vec<String>> {
        Ok(vec!["1 /sbin/launchd".into()])
    }
}
impl OpenFiles for Quiet {
    fn in_use(&self, _: &Path) -> bool {
        false
    }
}
impl Processes for Quiet {
    fn list(&self) -> io::Result<Vec<Proc>> {
        Ok(vec![])
    }
}
impl CargoQueue for Quiet {
    fn workers(&self, _: &[Proc]) -> io::Result<Vec<QueueWorker>> {
        Ok(vec![])
    }
}

/// An In-use check with every probe quiet; `sessions_root` need not exist.
pub fn quiet_in_use(sessions_root: PathBuf) -> InUseCheck<'static> {
    InUseCheck {
        procs: &Quiet,
        open_files: &Quiet,
        processes: &Quiet,
        cargo_queue: &Quiet,
        sessions_root,
    }
}
