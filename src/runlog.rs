//! Run log: one JSON line per Run, appended to
//! `~/Library/Logs/claude-janitor/runs.jsonl`, rotated to `runs.jsonl.1` once
//! it reaches 5 MB.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const ROTATE_BYTES: u64 = 5 * 1024 * 1024;

/// Run status values.
pub const STATUS_COMPLETED: &str = "completed";
pub const STATUS_OVERLAPPING: &str = "skipped: overlapping";
pub const STATUS_FAILED: &str = "failed";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub started_at: String,
    pub finished_at: String,
    pub dry_run: bool,
    pub status: String,
    /// Why the Run stopped: "above floor", "floor reached", "cap reached",
    /// "nothing left to clean", "only items bigger than the cap left", or an
    /// error.
    pub stop_reason: String,
    pub floor: u64,
    pub cap: u64,
    pub free_before: Option<u64>,
    pub free_after: Option<u64>,
    /// Bytes freed (planned, in a dry run).
    pub freed_total: u64,
    pub freed_by_bucket: BTreeMap<String, u64>,
    pub actions: Vec<ActionRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionRecord {
    pub bucket: String,
    /// "command", "path", or "plan" (a failed plan step).
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub path: Option<PathBuf>,
    /// Bytes counted for this action: size on disk for a path, what npm's
    /// cache folder lost for npm, free-space delta for any other command (its
    /// `detail` says so), the estimate for a dry-run path; 0 when skipped.
    pub bytes: u64,
    /// The measured change in free space around the action (not in dry runs).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub free_delta: Option<i64>,
    /// "freed", "dry-run", "skipped", "failed" or "refused".
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub detail: Option<String>,
    /// Why the Bucket found it eligible, when it says.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub reason: Option<String>,
}

pub struct RunLog {
    path: PathBuf,
}

impl RunLog {
    pub fn new(path: impl Into<PathBuf>) -> RunLog {
        RunLog { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn rotated(&self) -> PathBuf {
        let mut name = self.path.as_os_str().to_owned();
        name.push(".1");
        PathBuf::from(name)
    }

    /// Append one Run as a single line (one `O_APPEND` write).
    pub fn append(&self, record: &RunRecord) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        if fs::metadata(&self.path).is_ok_and(|m| m.len() >= ROTATE_BYTES) {
            fs::rename(&self.path, self.rotated())?;
        }
        let mut line = serde_json::to_vec(record).map_err(io::Error::other)?;
        line.push(b'\n');
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        f.write_all(&line)
    }

    /// The last `n` raw lines, oldest first, reading across the rotation.
    pub fn last_lines(&self, n: usize) -> io::Result<Vec<String>> {
        let mut lines = Vec::new();
        for p in [self.rotated(), self.path.clone()] {
            match fs::read_to_string(&p) {
                Ok(text) => lines.extend(
                    text.lines()
                        .filter(|l| !l.trim().is_empty())
                        .map(str::to_owned),
                ),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        let skip = lines.len().saturating_sub(n);
        Ok(lines.split_off(skip))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(i: u64) -> RunRecord {
        RunRecord {
            started_at: format!("t{i}"),
            finished_at: format!("t{i}"),
            dry_run: false,
            status: STATUS_COMPLETED.into(),
            stop_reason: "above floor".into(),
            floor: 1,
            cap: 1,
            free_before: Some(i),
            free_after: Some(i),
            freed_total: 0,
            freed_by_bucket: BTreeMap::new(),
            actions: vec![],
        }
    }

    #[test]
    fn appends_lines_and_reads_the_last_n() {
        let tmp = tempfile::tempdir().unwrap();
        let log = RunLog::new(tmp.path().join("logs/runs.jsonl"));
        assert!(log.last_lines(5).unwrap().is_empty());
        for i in 0..4 {
            log.append(&record(i)).unwrap();
        }
        let last = log.last_lines(2).unwrap();
        assert_eq!(last.len(), 2);
        let r: RunRecord = serde_json::from_str(&last[1]).unwrap();
        assert_eq!(r, record(3));
    }

    #[test]
    fn rotates_at_5_mb_and_reads_across_rotation() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("runs.jsonl");
        let log = RunLog::new(&path);
        log.append(&record(1)).unwrap();
        // Pad the file past the rotation size.
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(&vec![b' '; ROTATE_BYTES as usize]).unwrap();
        f.write_all(b"\n").unwrap();
        log.append(&record(2)).unwrap();
        assert!(fs::metadata(&path).unwrap().len() < 1024);
        assert!(tmp.path().join("runs.jsonl.1").exists());
        let last = log.last_lines(2).unwrap();
        let firsts: Vec<RunRecord> = last
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(firsts, vec![record(1), record(2)]);
    }
}
