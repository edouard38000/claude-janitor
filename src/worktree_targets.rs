//! The worktree-targets Bucket: Cargo `target/` dirs under `~/code`.
//!
//! Candidates are `target/` dirs next to a `Cargo.toml`, in git worktrees and
//! plain checkouts alike, found by walking `~/code` at most [`MAX_DEPTH`]
//! levels deep (never following symlinks, never entering `.git`, `target` or
//! `node_modules`). A candidate is eligible when it is Idle by the shared
//! In-use check ([`crate::in_use`]) and either
//!
//! - nothing has built there for `target_max_age_days` (last build = the
//!   newest mtime inside `target/`, the dir itself included), or
//! - its checkout's branch has a merged or closed pull request ([`PrLookup`];
//!   unknown counts as open).
//!
//! Eligible dirs go oldest build first. Right before each deletion the
//! eligibility and the In-use check run again, with a fresh scan; the
//! deletion goes through the Guard, which allows only an ignored `target/`
//! next to a `Cargo.toml` under `~/code`. The Bucket deletes `target/` only
//! and never removes a worktree.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Context;

use crate::bucket::{Action, ActionKind, Bucket, Ctx, Freed, Outcome};
use crate::command::{CommandRunner, CommandSpec};
use crate::config::WORKTREE_TARGETS;
use crate::guard::RemoveError;
use crate::in_use::InUseScan;

/// How deep under `~/code` a checkout may sit (`~/code/<repo>` is depth 1;
/// `~/code/<repo>/.claude/worktrees/<name>` is depth 4).
pub const MAX_DEPTH: usize = 4;

/// Directories the walk never enters.
const SKIP: &[&str] = &[".git", "target", "node_modules"];

const DAY: u64 = 24 * 3600;

/// The state of the pull request(s) for a branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrState {
    Open,
    Merged,
    Closed,
    /// No PR found, or the lookup failed. Counts as open.
    Unknown,
}

/// Looks up the pull request state of a checkout's branch.
pub trait PrLookup {
    /// `checkout` is the folder holding `Cargo.toml` and `target/`; `branch`
    /// is the branch it has checked out. Errors are [`PrState::Unknown`].
    fn state(&self, checkout: &Path, branch: &str) -> PrState;
}

/// The real lookup: the checkout's `origin` remote (`git remote get-url`),
/// then `gh pr list -R <owner/repo> --head <branch> --state all`. Only
/// github.com remotes are looked up.
pub struct GhPrLookup<R: CommandRunner> {
    pub runner: R,
}

fn spec(program: &str, args: Vec<String>) -> CommandSpec {
    CommandSpec {
        program: program.into(),
        args,
        timeout: Duration::from_secs(60),
        abort_on_stderr: vec![],
    }
}

impl<R: CommandRunner> GhPrLookup<R> {
    fn stdout(&self, spec: &CommandSpec) -> Option<String> {
        match self.runner.run(spec) {
            Ok(o) if !o.timed_out && o.status == Some(0) => Some(o.stdout),
            _ => None,
        }
    }
}

impl<R: CommandRunner> PrLookup for GhPrLookup<R> {
    fn state(&self, checkout: &Path, branch: &str) -> PrState {
        let Some(url) = self.stdout(&spec(
            "git",
            vec![
                "-C".into(),
                checkout.to_string_lossy().into(),
                "remote".into(),
                "get-url".into(),
                "origin".into(),
            ],
        )) else {
            return PrState::Unknown;
        };
        let Some(repo) = github_repo(url.trim()) else {
            return PrState::Unknown;
        };
        let Some(json) = self.stdout(&spec(
            "gh",
            vec![
                "pr".into(),
                "list".into(),
                "-R".into(),
                repo,
                "--head".into(),
                branch.into(),
                "--state".into(),
                "all".into(),
                "--limit".into(),
                "100".into(),
                "--json".into(),
                "state,isCrossRepository".into(),
            ],
        )) else {
            return PrState::Unknown;
        };
        parse_pr_states(&json)
    }
}

/// `owner/repo` of a github.com remote URL (scp-like, ssh:// or https://).
pub fn github_repo(url: &str) -> Option<String> {
    let rest = if let Some(r) = url.strip_prefix("git@github.com:") {
        r
    } else {
        let (_, after_scheme) = url.split_once("://")?;
        let host_path = after_scheme
            .split_once('@')
            .map_or(after_scheme, |(_, r)| r);
        host_path.strip_prefix("github.com/")?
    };
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let (owner, repo) = rest.split_once('/')?;
    let ok = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    (ok(owner) && ok(repo)).then(|| format!("{owner}/{repo}"))
}

/// `gh pr list --json state,isCrossRepository` output -> one state for the
/// branch: any open PR makes it open, else any merged one merged, else any
/// closed one closed. PRs from forks are ignored: `--head` matches the branch
/// name only, so a fork's `main` must not stand for this repo's `main`.
pub fn parse_pr_states(json: &str) -> PrState {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Pr {
        state: String,
        #[serde(default)]
        is_cross_repository: bool,
    }
    let Ok(prs) = serde_json::from_str::<Vec<Pr>>(json) else {
        return PrState::Unknown;
    };
    let has = |s: &str| {
        prs.iter()
            .any(|p| !p.is_cross_repository && p.state.eq_ignore_ascii_case(s))
    };
    if has("OPEN") {
        PrState::Open
    } else if has("MERGED") {
        PrState::Merged
    } else if has("CLOSED") {
        PrState::Closed
    } else {
        PrState::Unknown
    }
}

/// The branch checked out in the git tree holding `dir`, read from its
/// `HEAD` (a linked worktree's `.git` file points at its git dir). Never
/// looks above `stop`. `None` for a detached HEAD or no repo.
pub fn branch_of(dir: &Path, stop: &Path) -> Option<String> {
    for d in dir.ancestors() {
        let dot_git = d.join(".git");
        if let Ok(meta) = fs::symlink_metadata(&dot_git) {
            let git_dir = if meta.is_dir() {
                dot_git
            } else {
                let text = fs::read_to_string(&dot_git).ok()?;
                let p = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
                if p.is_absolute() {
                    p
                } else {
                    d.join(p)
                }
            };
            let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
            let branch = head.trim().strip_prefix("ref: refs/heads/")?;
            return (!branch.is_empty()).then(|| branch.to_string());
        }
        if d == stop {
            break;
        }
    }
    None
}

/// The newest mtime of `p` and everything under it, never following
/// symlinks.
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

pub struct WorktreeTargets {
    /// `~/code` in production.
    pub code_root: PathBuf,
    pub prs: Box<dyn PrLookup>,
}

/// An eligible `target/` at plan time.
struct Candidate {
    last_build: SystemTime,
    path: PathBuf,
    size: u64,
    reason: String,
}

impl WorktreeTargets {
    /// Every `<checkout>/target` dir with a `Cargo.toml` next to it.
    fn targets(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        walk(&self.code_root, 0, &mut found);
        found.sort();
        found
    }

    /// `Ok(reason)` if `target` is eligible by age or PR state (the In-use
    /// check aside), with its last build time; `Err(why kept)` otherwise.
    fn eligible(&self, target: &Path, ctx: &Ctx) -> Result<(SystemTime, String), String> {
        let last = newest_mtime(target).map_err(|e| format!("could not read mtimes: {e}"))?;
        let age = ctx.now.duration_since(last).unwrap_or_default().as_secs();
        let max = ctx.config.target_max_age_days;
        if age >= max.saturating_mul(DAY) {
            return Ok((last, format!("no build for {} d", age / DAY)));
        }
        let Some(checkout) = target.parent() else {
            return Err("no checkout".into());
        };
        let state = match branch_of(checkout, &self.code_root) {
            Some(b) => self.prs.state(checkout, &b),
            None => PrState::Unknown,
        };
        match state {
            PrState::Merged => Ok((last, "pr merged".into())),
            PrState::Closed => Ok((last, "pr closed".into())),
            PrState::Open | PrState::Unknown => Err(format!(
                "built {} h ago, pr {}",
                age / 3600,
                if state == PrState::Open {
                    "open"
                } else {
                    "unknown"
                }
            )),
        }
    }

    fn candidates(&self, ctx: &Ctx) -> anyhow::Result<Vec<Candidate>> {
        let targets = self.targets();
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let scan = ctx
            .in_use
            .scan()
            .context("listing processes; no target/ deleted this Run")?;
        let mut out = Vec::new();
        for path in targets {
            let Ok((last_build, reason)) = self.eligible(&path, ctx) else {
                continue;
            };
            if scan.keep_reason(&path).is_some() {
                continue;
            }
            // What the Guard refuses (not ignored, tracked, ...) is no
            // candidate.
            let Ok(size) = ctx.guard.size_on_disk(&path) else {
                continue;
            };
            out.push(Candidate {
                last_build,
                path,
                size,
                reason,
            });
        }
        out.sort_by(|a, b| (a.last_build, &a.path).cmp(&(b.last_build, &b.path)));
        Ok(out)
    }

    /// `None` if `target` may go now; otherwise why it is kept.
    fn keep_reason(&self, target: &Path, scan: &InUseScan, ctx: &Ctx) -> Option<String> {
        if let Err(why) = self.eligible(target, ctx) {
            return Some(why);
        }
        scan.keep_reason(target)
    }
}

fn walk(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    let has_toml = fs::symlink_metadata(dir.join("Cargo.toml")).is_ok_and(|m| m.is_file());
    let target = dir.join("target");
    if has_toml && fs::symlink_metadata(&target).is_ok_and(|m| m.is_dir()) {
        found.push(target);
    }
    if depth >= MAX_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        // DirEntry::file_type doesn't follow symlinks.
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if SKIP.iter().any(|s| e.file_name() == *s) {
            continue;
        }
        walk(&e.path(), depth + 1, found);
    }
}

impl Bucket for WorktreeTargets {
    fn name(&self) -> &'static str {
        WORKTREE_TARGETS
    }

    /// Idle, eligible `target/` dirs, oldest build first.
    fn plan(&self, ctx: &Ctx) -> anyhow::Result<Vec<Action>> {
        Ok(self
            .candidates(ctx)?
            .into_iter()
            .map(|c| Action {
                bucket: WORKTREE_TARGETS.into(),
                kind: ActionKind::Path(c.path),
                estimate: Some(c.size),
                reason: Some(c.reason),
            })
            .collect())
    }

    fn apply(&self, action: &Action, ctx: &Ctx) -> Freed {
        let skipped = |why: String| Freed {
            bytes: Some(0),
            outcome: Outcome::Skipped(why),
        };
        let ActionKind::Path(path) = &action.kind else {
            return Freed {
                bytes: None,
                outcome: Outcome::Failed("worktree-targets has no commands".into()),
            };
        };
        // Check again: the plan may be minutes old.
        let scan = match ctx.in_use.scan() {
            Ok(s) => s,
            Err(e) => return skipped(format!("could not list processes: {e}")),
        };
        if let Some(why) = self.keep_reason(path, &scan, ctx) {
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
    use crate::command::CmdOutput;
    use std::cell::RefCell;

    #[test]
    fn github_remotes_parse() {
        for (url, want) in [
            (
                "git@github.com:edouard38000/claude-janitor.git",
                Some("edouard38000/claude-janitor"),
            ),
            ("https://github.com/o/r", Some("o/r")),
            ("https://github.com/o/r.git/", Some("o/r")),
            ("https://x-access-token@github.com/o/r.git", Some("o/r")),
            ("ssh://git@github.com/o/r.git", Some("o/r")),
            ("https://gitlab.com/o/r.git", None),
            ("git@github.com:o", None),
            ("git@github.com:o/r;rm -rf", None),
            ("/local/path", None),
        ] {
            assert_eq!(github_repo(url).as_deref(), want, "{url}");
        }
    }

    #[test]
    fn pr_states_combine() {
        assert_eq!(parse_pr_states("[]"), PrState::Unknown);
        assert_eq!(parse_pr_states("garbage"), PrState::Unknown);
        assert_eq!(parse_pr_states(r#"[{"state":"MERGED"}]"#), PrState::Merged);
        assert_eq!(parse_pr_states(r#"[{"state":"CLOSED"}]"#), PrState::Closed);
        assert_eq!(
            parse_pr_states(r#"[{"state":"CLOSED"},{"state":"MERGED"}]"#),
            PrState::Merged
        );
        assert_eq!(
            parse_pr_states(r#"[{"state":"MERGED"},{"state":"OPEN"}]"#),
            PrState::Open
        );
        // A fork's PR from a branch of the same name says nothing here.
        assert_eq!(
            parse_pr_states(r#"[{"state":"MERGED","isCrossRepository":true}]"#),
            PrState::Unknown
        );
        assert_eq!(
            parse_pr_states(
                r#"[{"state":"CLOSED","isCrossRepository":true},{"state":"MERGED","isCrossRepository":false}]"#
            ),
            PrState::Merged
        );
    }

    /// Answers `git remote get-url` and `gh pr list` from a script.
    struct Scripted {
        remote: Option<&'static str>,
        gh: Option<&'static str>,
        calls: RefCell<Vec<String>>,
    }

    impl CommandRunner for Scripted {
        fn run(&self, spec: &CommandSpec) -> io::Result<CmdOutput> {
            self.calls.borrow_mut().push(spec.display());
            let out = if spec.program == "git" {
                self.remote
            } else {
                self.gh
            };
            Ok(match out {
                Some(s) => CmdOutput {
                    status: Some(0),
                    stdout: s.into(),
                    ..Default::default()
                },
                None => CmdOutput {
                    status: Some(1),
                    ..Default::default()
                },
            })
        }
    }

    #[test]
    fn gh_lookup_asks_the_origin_repo_for_the_branch() {
        let gh = GhPrLookup {
            runner: Scripted {
                remote: Some("git@github.com:o/r.git\n"),
                gh: Some(r#"[{"state":"MERGED"}]"#),
                calls: RefCell::new(vec![]),
            },
        };
        assert_eq!(gh.state(Path::new("/c/x"), "ticket/1-a"), PrState::Merged);
        assert_eq!(
            gh.runner.calls.borrow().clone(),
            vec![
                "git -C /c/x remote get-url origin".to_string(),
                "gh pr list -R o/r --head ticket/1-a --state all --limit 100 --json state,isCrossRepository"
                    .to_string(),
            ]
        );
        let failing = GhPrLookup {
            runner: Scripted {
                remote: Some("git@github.com:o/r.git\n"),
                gh: None,
                calls: RefCell::new(vec![]),
            },
        };
        assert_eq!(failing.state(Path::new("/c/x"), "b"), PrState::Unknown);
        let no_remote = GhPrLookup {
            runner: Scripted {
                remote: None,
                gh: Some(r#"[{"state":"MERGED"}]"#),
                calls: RefCell::new(vec![]),
            },
        };
        assert_eq!(no_remote.state(Path::new("/c/x"), "b"), PrState::Unknown);
    }
}
