//! The Session scratch Bucket: scratch folders of Claude sessions that ended.
//!
//! Claude Code keeps a scratch folder per session at
//! `/private/tmp/claude-<uid>/<project-slug>/<session-uuid>/` (the slug is the
//! session's cwd with `/` turned into `-`). Only `<project-slug>/<uuid>`
//! directories whose name is a uuid are ever candidates; the scratch root and
//! the project-slug directories themselves are never deleted, and a slug or
//! session entry that is a symlink is skipped.
//!
//! A session folder is deleted only if it is Idle by the shared In-use check
//! ([`crate::in_use`]: no live session in its uuid, no process working or
//! holding a file open in it, no cargo-queue build in it) and nothing inside,
//! the folder itself included, was modified in the last [`MIN_IDLE`] (the
//! newest mtime in the tree, symlinks never followed; an unreadable entry
//! counts as modified now).
//!
//! If the process listing fails, the Bucket plans nothing that Run. Both
//! checks run again, with a fresh In-use scan, right before each deletion,
//! which goes through the Guard.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Context;

use crate::bucket::{Action, ActionKind, Bucket, Ctx, Freed, Outcome};
use crate::config::SESSION_SCRATCH;
use crate::guard::RemoveError;
use crate::in_use::{is_uuid, InUseScan};
pub use crate::in_use::{OpenFiles, ProcessTable};

/// A session folder must have been idle this long to be deleted.
pub const MIN_IDLE: Duration = Duration::from_secs(48 * 3600);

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

pub struct SessionScratch {
    /// `/private/tmp/claude-<uid>` in production.
    pub root: PathBuf,
}

/// A session folder that was Idle and old enough at plan time.
struct Candidate {
    newest: SystemTime,
    path: PathBuf,
}

impl SessionScratch {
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
    fn keep_reason(&self, dir: &Path, scan: &InUseScan, now: SystemTime) -> Option<String> {
        let cutoff = now.checked_sub(MIN_IDLE).unwrap_or(SystemTime::UNIX_EPOCH);
        match newest_mtime(dir) {
            Ok(t) if t < cutoff => {}
            Ok(_) => return Some("modified in the last 48 hours".into()),
            Err(e) => return Some(format!("could not read mtimes: {e}")),
        }
        scan.keep_reason(dir)
    }

    fn candidates(&self, ctx: &Ctx) -> anyhow::Result<Vec<Candidate>> {
        let dirs = self
            .session_dirs()
            .with_context(|| format!("listing {}", self.root.display()))?;
        if dirs.is_empty() {
            return Ok(Vec::new());
        }
        let scan = ctx
            .in_use
            .scan()
            .context("listing processes; no session folder deleted this Run")?;
        let mut out: Vec<Candidate> = dirs
            .into_iter()
            .filter(|(_, dir)| self.keep_reason(dir, &scan, ctx.now).is_none())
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

impl Bucket for SessionScratch {
    fn name(&self) -> &'static str {
        SESSION_SCRATCH
    }

    /// Idle session folders, oldest first.
    fn plan(&self, ctx: &Ctx) -> anyhow::Result<Vec<Action>> {
        Ok(self
            .candidates(ctx)?
            .into_iter()
            .map(|c| Action {
                bucket: SESSION_SCRATCH.into(),
                estimate: ctx.guard.size_on_disk(&c.path).ok(),
                kind: ActionKind::Path(c.path),
                reason: None,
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
        // Check again: the plan may be minutes old.
        let scan = match ctx.in_use.scan() {
            Ok(s) => s,
            Err(e) => return skipped(format!("could not list processes: {e}")),
        };
        if let Some(why) = self.keep_reason(path, &scan, ctx.now) {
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
