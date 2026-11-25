//! The Package caches Bucket: `uv cache prune` (never `--force`, never
//! `uv cache clean`), `npm cache verify` (garbage-collects unreferenced
//! content), and pip cache files older than `pip_max_age_days`, deleted one by
//! one through the Guard.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::bucket::{Action, ActionKind, Bucket, Ctx, Freed, Outcome};
use crate::command::CommandSpec;
use crate::config::PACKAGE_CACHES;
use crate::guard::{allocated, RemoveError};

/// What uv prints when another uv process holds the cache, before it waits.
/// Matched loosely: uv 0.13 says "Cache is currently in-use, waiting for other
/// uv processes to finish (use `--force` to override)".
pub const UV_IN_USE: &[&str] = &["in-use", "in use", "waiting for other uv"];

pub struct PackageCaches {
    /// pip's cache dir (`~/Library/Caches/pip` on macOS).
    pub pip_dir: PathBuf,
}

impl PackageCaches {
    pub fn new(pip_dir: impl Into<PathBuf>) -> PackageCaches {
        PackageCaches {
            pip_dir: pip_dir.into(),
        }
    }

    fn command(&self, ctx: &Ctx, program: &str, args: &[&str], abort: &[&str]) -> Action {
        Action {
            bucket: PACKAGE_CACHES.into(),
            kind: ActionKind::Command(CommandSpec {
                program: program.into(),
                args: args.iter().map(|a| a.to_string()).collect(),
                timeout: Duration::from_secs(ctx.config.command_timeout_secs),
                abort_on_stderr: abort.iter().map(|a| a.to_string()).collect(),
            }),
            estimate: None,
        }
    }

    /// pip cache files older than the cut-off, oldest first. Entries that
    /// can't be read (vanished mid-walk, no permission) are skipped, so one
    /// bad entry never cancels the uv and npm actions.
    fn old_pip_files(&self, ctx: &Ctx) -> Vec<(std::time::SystemTime, PathBuf, u64)> {
        let secs = ctx.config.pip_max_age_days.saturating_mul(24 * 3600);
        let cutoff = ctx
            .now
            .checked_sub(Duration::from_secs(secs))
            .unwrap_or(std::time::UNIX_EPOCH);
        let mut found = Vec::new();
        if fs::symlink_metadata(&self.pip_dir).is_ok_and(|m| m.is_dir()) {
            walk(&self.pip_dir, cutoff, &mut found);
        }
        found.sort();
        found
    }
}

fn walk(
    dir: &Path,
    cutoff: std::time::SystemTime,
    found: &mut Vec<(std::time::SystemTime, PathBuf, u64)>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        // DirEntry::metadata doesn't follow symlinks.
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let p = entry.path();
        if meta.is_dir() {
            walk(&p, cutoff, found);
        } else if meta.is_file() {
            if let Ok(mtime) = meta.modified() {
                if mtime < cutoff {
                    found.push((mtime, p, allocated(&meta)));
                }
            }
        }
    }
}

fn tail(s: &str) -> String {
    let t = s.trim();
    let start = t.char_indices().rev().nth(300).map(|(i, _)| i).unwrap_or(0);
    t[start..].to_string()
}

impl Bucket for PackageCaches {
    fn name(&self) -> &'static str {
        PACKAGE_CACHES
    }

    fn plan(&self, ctx: &Ctx) -> anyhow::Result<Vec<Action>> {
        let p = &ctx.config.programs;
        let mut actions = vec![
            self.command(ctx, &p.uv, &["cache", "prune"], UV_IN_USE),
            self.command(ctx, &p.npm, &["cache", "verify"], &[]),
        ];
        actions.extend(
            self.old_pip_files(ctx)
                .into_iter()
                .map(|(_, path, size)| Action {
                    bucket: PACKAGE_CACHES.into(),
                    kind: ActionKind::Path(path),
                    estimate: Some(size),
                }),
        );
        Ok(actions)
    }

    fn apply(&self, action: &Action, ctx: &Ctx) -> Freed {
        match &action.kind {
            ActionKind::Command(spec) => {
                debug_assert!(!spec.args.iter().any(|a| a == "--force" || a == "clean"));
                let outcome = match ctx.commands.run(spec) {
                    Err(e) => Outcome::Failed(format!("could not start {}: {e}", spec.program)),
                    Ok(out) if out.aborted_on.is_some() => {
                        Outcome::Skipped("cache in use by another process".into())
                    }
                    Ok(out) if out.timed_out => Outcome::Failed(format!(
                        "timed out after {}s: {}",
                        spec.timeout.as_secs(),
                        tail(&out.stderr)
                    )),
                    Ok(out) if out.status == Some(0) => Outcome::Freed,
                    Ok(out) => Outcome::Failed(format!(
                        "exit {}: {}",
                        out.status
                            .map_or_else(|| "by signal".to_string(), |c| c.to_string()),
                        tail(&out.stderr)
                    )),
                };
                Freed {
                    bytes: None,
                    outcome,
                }
            }
            ActionKind::Path(path) => match ctx.guard.remove(path) {
                Ok(bytes) => Freed {
                    bytes: Some(bytes),
                    outcome: Outcome::Freed,
                },
                Err(RemoveError::Refused(r)) => Freed {
                    bytes: Some(0),
                    outcome: Outcome::Refused(r.to_string()),
                },
                Err(e @ RemoveError::Io { bytes_freed, .. }) => Freed {
                    bytes: Some(bytes_freed),
                    outcome: Outcome::Failed(e.to_string()),
                },
            },
        }
    }
}
