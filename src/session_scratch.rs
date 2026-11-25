//! The Session scratch Bucket: scratch folders of Claude sessions that ended.
//!
//! Claude Code keeps a scratch folder per session at
//! `/private/tmp/claude-<uid>/<project-slug>/<session-uuid>/` (the slug is the
//! session's cwd with `/` turned into `-`). Only `<project-slug>/<uuid>`
//! directories whose name is a uuid are ever candidates; the scratch root and
//! the project-slug directories themselves are never deleted, and a slug or
//! session entry that is a symlink is skipped.
//!
//! The liveness rule: a session folder is deletable only if all three hold:
//!
//! 1. its uuid appears in no running process's full argv (a live session runs
//!    as `…/MacOS/claude … --resume=<uuid>` or `--session-id <uuid>`, and a
//!    `disclaimer` wrapper carries the same args; any occurrence of the uuid
//!    in any command line counts, whatever the flag);
//! 2. no process has a file open under it (`lsof +D`; any lsof error counts
//!    as "in use");
//! 3. nothing inside, the folder itself included, was modified in the last
//!    [`MIN_IDLE`] (the newest mtime in the tree, symlinks never followed; an
//!    unreadable entry counts as modified now).
//!
//! If the process listing fails, the Bucket plans nothing that Run. All three
//! checks run again, with a fresh process listing, right before each deletion,
//! which goes through the Guard.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Context;

use crate::bucket::{Action, ActionKind, Bucket, Ctx, Freed, Outcome};
use crate::command::{CommandRunner, CommandSpec, SystemRunner};
use crate::config::SESSION_SCRATCH;
use crate::guard::RemoveError;

/// A session folder must have been idle this long to be deleted.
pub const MIN_IDLE: Duration = Duration::from_secs(48 * 3600);

/// The running processes' full command lines.
pub trait ProcessTable {
    /// One string per process: its full argv as `ps` shows it. An error means
    /// liveness can't be known, so nothing is deleted.
    fn command_lines(&self) -> io::Result<Vec<String>>;
}

/// Whether any process has a file open under a directory.
pub trait OpenFiles {
    /// `true` if some process has a file open under `dir`, or if that can't
    /// be determined.
    fn in_use(&self, dir: &Path) -> bool;
}

/// `ps -axww -o pid=,command=` (macOS `/bin/ps`): every process, full argv.
pub struct PsTable;

impl ProcessTable for PsTable {
    fn command_lines(&self) -> io::Result<Vec<String>> {
        let out = SystemRunner.run(&CommandSpec {
            program: "/bin/ps".into(),
            args: vec!["-axww".into(), "-o".into(), "pid=,command=".into()],
            timeout: Duration::from_secs(60),
            abort_on_stderr: vec![],
        })?;
        if out.timed_out || out.status != Some(0) {
            return Err(io::Error::other(format!(
                "ps failed ({:?}): {}",
                out.status,
                out.stderr.trim()
            )));
        }
        let lines: Vec<String> = out.stdout.lines().map(str::to_string).collect();
        if lines.is_empty() {
            // ps always lists at least itself.
            return Err(io::Error::other("ps listed no processes"));
        }
        Ok(lines)
    }
}

/// `lsof -nP +D <dir>` (macOS `/usr/sbin/lsof`). lsof exits 1 with no output
/// when nothing is open; anything else (output, a warning on stderr, another
/// exit code, a timeout, lsof missing) counts as "in use".
pub struct Lsof;

impl OpenFiles for Lsof {
    fn in_use(&self, dir: &Path) -> bool {
        let out = SystemRunner.run(&CommandSpec {
            program: "/usr/sbin/lsof".into(),
            args: vec!["-nP".into(), "+D".into(), dir.to_string_lossy().into()],
            timeout: Duration::from_secs(120),
            abort_on_stderr: vec![],
        });
        !matches!(out, Ok(o) if !o.timed_out
            && o.status == Some(1)
            && o.stdout.trim().is_empty()
            && o.stderr.trim().is_empty())
    }
}

/// `8-4-4-4-12` hex digits.
pub fn is_uuid(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// The newest mtime of `p` and everything under it, never following
/// symlinks. Errors bubble up (the caller treats them as "recent").
fn newest_mtime(p: &Path) -> io::Result<SystemTime> {
    let meta = fs::symlink_metadata(p)?;
    let mut newest = meta.modified()?;
    if meta.is_dir() {
        for entry in fs::read_dir(p)? {
            newest = newest.max(newest_mtime(&entry?.path())?);
        }
    }
    Ok(newest)
}

pub struct SessionScratch<'a> {
    /// `/private/tmp/claude-<uid>` in production.
    pub root: PathBuf,
    pub procs: &'a dyn ProcessTable,
    pub open_files: &'a dyn OpenFiles,
}

/// A session folder that passed the liveness rule at plan time.
struct Candidate {
    newest: SystemTime,
    path: PathBuf,
}

impl SessionScratch<'_> {
    /// Every `<slug>/<uuid>` directory under the root (no symlinks).
    fn session_dirs(&self) -> io::Result<Vec<(String, PathBuf)>> {
        let mut found = Vec::new();
        match fs::symlink_metadata(&self.root) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Ok(found),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(found),
            Err(e) => return Err(e),
        }
        for slug in fs::read_dir(&self.root)? {
            let slug = slug?;
            // DirEntry::file_type doesn't follow symlinks.
            if !slug.file_type()?.is_dir() {
                continue;
            }
            let Ok(sessions) = fs::read_dir(slug.path()) else {
                continue;
            };
            for s in sessions.flatten() {
                let name = s.file_name().to_string_lossy().into_owned();
                if is_uuid(&name) && s.file_type().is_ok_and(|t| t.is_dir()) {
                    found.push((name.to_ascii_lowercase(), s.path()));
                }
            }
        }
        Ok(found)
    }

    /// `None` if the folder may go; otherwise why it is kept.
    fn keep_reason(
        &self,
        uuid: &str,
        dir: &Path,
        command_lines: &[String],
        now: SystemTime,
    ) -> Option<String> {
        if command_lines
            .iter()
            .any(|l| l.to_ascii_lowercase().contains(uuid))
        {
            return Some("session is running".into());
        }
        let cutoff = now.checked_sub(MIN_IDLE).unwrap_or(SystemTime::UNIX_EPOCH);
        match newest_mtime(dir) {
            Ok(t) if t < cutoff => {}
            Ok(_) => return Some("modified in the last 48 hours".into()),
            Err(e) => return Some(format!("could not read mtimes: {e}")),
        }
        if self.open_files.in_use(dir) {
            return Some("a process has a file open under it".into());
        }
        None
    }

    fn candidates(&self, now: SystemTime) -> anyhow::Result<Vec<Candidate>> {
        let dirs = self
            .session_dirs()
            .with_context(|| format!("listing {}", self.root.display()))?;
        if dirs.is_empty() {
            return Ok(Vec::new());
        }
        let lines = self
            .procs
            .command_lines()
            .context("listing processes; no session folder deleted this Run")?;
        let mut out: Vec<Candidate> = dirs
            .into_iter()
            .filter(|(uuid, dir)| self.keep_reason(uuid, dir, &lines, now).is_none())
            .filter_map(|(_, path)| {
                Some(Candidate {
                    newest: newest_mtime(&path).ok()?,
                    path,
                })
            })
            .collect();
        out.sort_by(|a, b| (a.newest, &a.path).cmp(&(b.newest, &b.path)));
        Ok(out)
    }
}

impl Bucket for SessionScratch<'_> {
    fn name(&self) -> &'static str {
        SESSION_SCRATCH
    }

    /// Idle session folders, oldest first.
    fn plan(&self, ctx: &Ctx) -> anyhow::Result<Vec<Action>> {
        Ok(self
            .candidates(ctx.now)?
            .into_iter()
            .map(|c| Action {
                bucket: SESSION_SCRATCH.into(),
                estimate: ctx.guard.size_on_disk(&c.path).ok(),
                kind: ActionKind::Path(c.path),
            })
            .collect())
    }

    fn apply(&self, action: &Action, ctx: &Ctx) -> Freed {
        let ActionKind::Path(path) = &action.kind else {
            return Freed {
                bytes: None,
                outcome: Outcome::Failed("session-scratch has no commands".into()),
            };
        };
        let skipped = |why: String| Freed {
            bytes: Some(0),
            outcome: Outcome::Skipped(why),
        };
        let uuid = path
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if !is_uuid(&uuid) {
            return skipped("not a session folder".into());
        }
        // Re-check liveness: the plan may be minutes old.
        let lines = match self.procs.command_lines() {
            Ok(l) => l,
            Err(e) => return skipped(format!("could not list processes: {e}")),
        };
        if let Some(why) = self.keep_reason(&uuid, path, &lines, ctx.now) {
            return skipped(why);
        }
        match ctx.guard.remove(path) {
            Ok(bytes) => Freed {
                bytes: Some(bytes),
                outcome: Outcome::Freed,
            },
            Err(RemoveError::Refused(r)) => Freed {
                bytes: Some(0),
                outcome: Outcome::Refused(r.to_string()),
            },
            Err(RemoveError::Io {
                bytes_freed,
                source,
            }) => Freed {
                bytes: Some(bytes_freed),
                outcome: Outcome::Failed(source.to_string()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuids() {
        assert!(is_uuid("0f00d5e8-3e2b-4dc9-b1f5-faaa910d747b"));
        assert!(is_uuid("0F00D5E8-3E2B-4DC9-B1F5-FAAA910D747B"));
        assert!(!is_uuid("0f00d5e8-3e2b-4dc9-b1f5-faaa910d747"));
        assert!(!is_uuid("0f00d5e8x3e2b-4dc9-b1f5-faaa910d747b"));
        assert!(!is_uuid("scratchpad"));
        assert!(!is_uuid("-home-edouard-code-x"));
    }
}
