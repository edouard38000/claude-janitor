//! Shared test fakes: an In-use check where nothing runs, for Runs whose
//! Buckets never consult it, and a Bucket whose items exist only on paper.

use std::io;
use std::path::{Path, PathBuf};

use claude_janitor::bucket::{Action, ActionKind, Bucket, Ctx, Freed, Outcome};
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

/// A Bucket with this name and items of these sizes. Applying one frees it
/// without touching any file.
#[allow(dead_code)] // not every test file that shares this module needs it
pub struct Items(pub &'static str, pub Vec<u64>);

impl Bucket for Items {
    fn name(&self) -> &'static str {
        self.0
    }
    fn plan(&self, _: &Ctx) -> anyhow::Result<Vec<Action>> {
        let items = self.1.iter().enumerate();
        Ok(items
            .map(|(i, size)| Action {
                bucket: self.0.into(),
                kind: ActionKind::Path(format!("/{}/{i}", self.0).into()),
                estimate: Some(*size),
                reason: None,
            })
            .collect())
    }
    fn apply(&self, action: &Action, _: &Ctx) -> Freed {
        Freed {
            bytes: action.estimate,
            outcome: Outcome::Freed,
        }
    }
}
