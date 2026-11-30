//! The model-caches Bucket: Hugging Face hub revisions and torch hub
//! checkpoints not read for `model_max_age_days`.
//!
//! **Hugging Face hub** (`~/.cache/huggingface/hub`): each `models--*`,
//! `datasets--*` or `spaces--*` repo folder holds `snapshots/<rev>/`, whose
//! files are symlinks into the repo's `blobs/`, plus `refs/` naming revisions.
//! A revision's last read is the newest last-read date of its snapshot folder
//! and every file it resolves to. The rule is ported from huggingface_hub's
//! cache deletion: a revision goes with only the blobs no other revision of
//! the repo references (references are counted fresh right before each
//! deletion), along with the refs pointing at it and its `trees/<rev>.json`
//! and `.no_exist/<rev>`. When it is the repo's last revision the whole repo
//! folder goes. A blob that is itself a symlink out of the repo is removed as
//! a link only; what it points at is never touched.
//!
//! **torch hub** (`~/.cache/torch/hub/checkpoints`): each regular file is a
//! checkpoint, deleted on its own.
//!
//! **Last read** of a file is its access time when the volume keeps it (the
//! newest of atime and mtime), otherwise its modification time; the reason
//! logged with each action says which (`not read for 41 d (atime)`). If the
//! volume can't be asked, access times are used, the later and so safer
//! date. Folders count by mtime only: listing a folder, as this scan does,
//! moves its atime. The janitor never reads a model file, so its own scan
//! doesn't make a model look read.
//!
//! Every candidate must be Idle by the shared In-use check, its snapshot
//! folder and every file it resolves to (a model file open in a process keeps
//! its revision), when planned and again, with a fresh scan, right before it
//! is deleted. Deletions go through the Guard.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Context;

use crate::bucket::{Action, ActionKind, Bucket, Ctx, Freed, Outcome};
use crate::config::MODEL_CACHES;
use crate::guard::RemoveError;
use crate::in_use::InUseScan;

const DAY: u64 = 24 * 3600;
/// Hugging Face hub repo folder prefixes.
const REPO_PREFIXES: &[&str] = &["models--", "datasets--", "spaces--"];

/// Whether a volume keeps access times.
pub trait AtimeProbe {
    /// `false` if the volume holding `path` is mounted `noatime`.
    fn keeps_atime(&self, path: &Path) -> io::Result<bool>;
}

/// Reads the mount flags of the volume (`statfs` on macOS, `statvfs`
/// elsewhere).
pub struct MountFlags;

impl AtimeProbe for MountFlags {
    #[cfg(target_os = "macos")]
    fn keeps_atime(&self, path: &Path) -> io::Result<bool> {
        /// `MNT_NOATIME` from `<sys/mount.h>`.
        const MNT_NOATIME: u32 = 0x1000_0000;
        let s = rustix::fs::statfs(path)?;
        Ok(s.f_flags & MNT_NOATIME == 0)
    }

    #[cfg(not(target_os = "macos"))]
    fn keeps_atime(&self, path: &Path) -> io::Result<bool> {
        let s = rustix::fs::statvfs(path)?;
        Ok(!s.f_flag.contains(rustix::fs::StatVfsMountFlags::NOATIME))
    }
}

/// Which date counts as the last read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastRead {
    /// The newest of atime and mtime.
    Atime,
    Mtime,
}

impl LastRead {
    fn label(self) -> &'static str {
        match self {
            LastRead::Atime => "atime",
            LastRead::Mtime => "mtime",
        }
    }

    fn of(self, meta: &fs::Metadata) -> io::Result<SystemTime> {
        let m = meta.modified()?;
        Ok(match self {
            LastRead::Atime => meta.accessed()?.max(m),
            LastRead::Mtime => m,
        })
    }
}

pub struct ModelCaches {
    /// `~/.cache/huggingface/hub` in production.
    pub hf_hub: PathBuf,
    /// `~/.cache/torch/hub/checkpoints` in production.
    pub torch_checkpoints: PathBuf,
    pub atime: Box<dyn AtimeProbe>,
}

/// One revision of a Hugging Face hub repo, as found on disk.
#[derive(Debug)]
struct Revision {
    rev: String,
    /// `<repo>/snapshots/<rev>`.
    dir: PathBuf,
    /// Blobs of the repo (`<repo>/blobs/...`) its files resolve to.
    blobs: BTreeSet<PathBuf>,
    /// Files outside the snapshot its symlinks resolve to (blobs included).
    targets: BTreeSet<PathBuf>,
    last_read: SystemTime,
}

/// A planned deletion and the date it was last read.
struct Candidate {
    last_read: SystemTime,
    path: PathBuf,
    estimate: Option<u64>,
    reason: String,
}

fn is_dir_no_follow(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// `p` with `.` and `..` resolved lexically (no filesystem access).
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

/// Every revision under `<repo>/snapshots`, never following symlinks into
/// folders. A file that can't be read makes the scan fail (the repo is kept).
fn scan_repo(repo: &Path, how: LastRead) -> io::Result<Vec<Revision>> {
    let snapshots = repo.join("snapshots");
    let blobs = repo.join("blobs");
    let mut out = Vec::new();
    if !is_dir_no_follow(&snapshots) {
        return Ok(out);
    }
    for entry in fs::read_dir(&snapshots)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = entry.path();
        let mut rev = Revision {
            rev: entry.file_name().to_string_lossy().into_owned(),
            last_read: fs::symlink_metadata(&dir)?.modified()?,
            dir: dir.clone(),
            blobs: BTreeSet::new(),
            targets: BTreeSet::new(),
        };
        walk_snapshot(&dir, &blobs, how, &mut rev)?;
        out.push(rev);
    }
    out.sort_by(|a, b| a.rev.cmp(&b.rev));
    Ok(out)
}

fn walk_snapshot(dir: &Path, blobs: &Path, how: LastRead, rev: &mut Revision) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            rev.last_read = rev.last_read.max(fs::symlink_metadata(&path)?.modified()?);
            walk_snapshot(&path, blobs, how, rev)?;
        } else if ft.is_symlink() {
            let link = fs::read_link(&path)?;
            let target = normalize(&dir.join(link));
            // A dangling link has no date of its own to count.
            if let Ok(meta) = fs::metadata(&path) {
                rev.last_read = rev.last_read.max(how.of(&meta)?);
            }
            if target.parent() == Some(blobs) {
                rev.blobs.insert(target.clone());
            }
            rev.targets.insert(target);
        } else {
            rev.last_read = rev.last_read.max(how.of(&fs::symlink_metadata(&path)?)?);
        }
    }
    Ok(())
}

/// `None` if the revision, every file it resolves to and its snapshot folder
/// are Idle; otherwise why it is kept.
///
/// To keep it to a few `lsof` calls however many files a revision has, the
/// check covers folders: the snapshot, the repo's whole `blobs/` (so a file
/// open in any blob of the repo keeps the revision), and the folder of each
/// file a link resolves to outside `blobs/` (a shared blob store).
fn revision_in_use(rev: &Revision, repo: &Path, scan: &InUseScan) -> Option<String> {
    let blobs = repo.join("blobs");
    let blobs_real = fs::canonicalize(&blobs).unwrap_or_else(|_| blobs.clone());
    let mut dirs = vec![rev.dir.clone()];
    if is_dir_no_follow(&blobs) {
        dirs.push(blobs);
    }
    let mut outside: BTreeSet<PathBuf> = BTreeSet::new();
    for t in &rev.targets {
        if let Ok(real) = fs::canonicalize(t) {
            if !real.starts_with(&blobs_real) {
                if let Some(parent) = real.parent() {
                    outside.insert(parent.to_path_buf());
                }
            }
        }
    }
    dirs.extend(outside);
    dirs.iter().find_map(|d| scan.keep_reason(d))
}

/// The refs files (`<repo>/refs/**`) that name `rev`.
fn refs_to(repo: &Path, rev: &str) -> Vec<PathBuf> {
    fn walk(dir: &Path, rev: &str, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                walk(&e.path(), rev, out);
            } else if ft.is_file() && fs::read_to_string(e.path()).is_ok_and(|t| t.trim() == rev) {
                out.push(e.path());
            }
        }
    }
    let mut out = Vec::new();
    walk(&repo.join("refs"), rev, &mut out);
    out
}

fn days(now: SystemTime, then: SystemTime) -> u64 {
    now.duration_since(then).unwrap_or_default().as_secs() / DAY
}

impl ModelCaches {
    fn how(&self, path: &Path) -> LastRead {
        match self.atime.keeps_atime(path) {
            Ok(false) => LastRead::Mtime,
            // Access times are never older than mtimes here: the safe side.
            Ok(true) | Err(_) => LastRead::Atime,
        }
    }

    fn cutoff(&self, ctx: &Ctx) -> SystemTime {
        let secs = ctx.config.model_max_age_days.saturating_mul(DAY);
        ctx.now
            .checked_sub(Duration::from_secs(secs))
            .unwrap_or(SystemTime::UNIX_EPOCH)
    }

    fn reason(&self, ctx: &Ctx, last_read: SystemTime, how: LastRead) -> String {
        format!(
            "not read for {} d ({})",
            days(ctx.now, last_read),
            how.label()
        )
    }

    /// Hub repo folders (`models--*` and the like), never symlinks.
    fn repos(&self) -> io::Result<Vec<PathBuf>> {
        let entries = match fs::read_dir(&self.hf_hub) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        for e in entries {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            if REPO_PREFIXES.iter().any(|p| name.starts_with(p)) && e.file_type()?.is_dir() {
                out.push(e.path());
            }
        }
        out.sort();
        Ok(out)
    }

    /// The `(repo, rev)` a planned revision path `<hub>/<repo>/snapshots/<rev>`
    /// names, or `None` if it isn't one.
    fn revision_of<'p>(&self, path: &'p Path) -> Option<(&'p Path, String)> {
        let rev = path.file_name()?.to_string_lossy().into_owned();
        let snapshots = path.parent()?;
        let repo = snapshots.parent()?;
        let repo_name = repo.file_name()?.to_string_lossy();
        (snapshots.file_name()? == "snapshots"
            && repo.parent()? == self.hf_hub
            && REPO_PREFIXES.iter().any(|p| repo_name.starts_with(p)))
        .then_some((repo, rev))
    }

    fn hf_candidates(
        &self,
        ctx: &Ctx,
        scan: &InUseScan,
        out: &mut Vec<Candidate>,
    ) -> anyhow::Result<()> {
        let how = self.how(&self.hf_hub);
        let cutoff = self.cutoff(ctx);
        let repos = self
            .repos()
            .with_context(|| format!("listing {}", self.hf_hub.display()))?;
        for repo in repos {
            // A repo that can't be read whole is kept whole.
            let Ok(revs) = scan_repo(&repo, how) else {
                continue;
            };
            let (mut going, kept): (Vec<&Revision>, Vec<&Revision>) = revs
                .iter()
                .partition(|r| r.last_read < cutoff && revision_in_use(r, &repo, scan).is_none());
            going.sort_by(|a, b| (a.last_read, &a.rev).cmp(&(b.last_read, &b.rev)));
            // Blobs a later deletion still needs: kept revisions, and the
            // ones planned after this one.
            for (i, r) in going.iter().enumerate() {
                let others: BTreeSet<&PathBuf> = kept
                    .iter()
                    .chain(&going[i + 1..])
                    .flat_map(|o| &o.blobs)
                    .collect();
                if kept.is_empty() && i + 1 == going.len() {
                    // The repo's last revision takes the whole repo folder.
                    out.push(Candidate {
                        last_read: r.last_read,
                        path: r.dir.clone(),
                        estimate: ctx.guard.size_on_disk(&repo).ok(),
                        reason: self.reason(ctx, r.last_read, how),
                    });
                    continue;
                }
                let mut estimate = ctx.guard.size_on_disk(&r.dir).ok();
                for b in r.blobs.iter().filter(|b| !others.contains(b)) {
                    estimate = match (estimate, ctx.guard.size_on_disk(b)) {
                        (Some(e), Ok(s)) => Some(e + s),
                        // A blob already gone counts nothing.
                        (Some(e), Err(_)) if fs::symlink_metadata(b).is_err() => Some(e),
                        _ => None,
                    };
                }
                out.push(Candidate {
                    last_read: r.last_read,
                    path: r.dir.clone(),
                    estimate,
                    reason: self.reason(ctx, r.last_read, how),
                });
            }
        }
        Ok(())
    }

    fn torch_candidates(&self, ctx: &Ctx, scan: &InUseScan, out: &mut Vec<Candidate>) {
        let how = self.how(&self.torch_checkpoints);
        let cutoff = self.cutoff(ctx);
        let Ok(entries) = fs::read_dir(&self.torch_checkpoints) else {
            return;
        };
        for e in entries.flatten() {
            let path = e.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Ok(last_read) = how.of(&meta) else {
                continue;
            };
            if last_read >= cutoff || scan.keep_reason(&path).is_some() {
                continue;
            }
            out.push(Candidate {
                last_read,
                estimate: ctx.guard.size_on_disk(&path).ok(),
                reason: self.reason(ctx, last_read, how),
                path,
            });
        }
    }

    fn apply_checkpoint(&self, path: &Path, ctx: &Ctx) -> Freed {
        let how = self.how(&self.torch_checkpoints);
        let last_read = match fs::symlink_metadata(path) {
            Ok(m) if m.is_file() => how.of(&m),
            Ok(_) => return skipped("not a checkpoint file".into()),
            Err(e) => return skipped(format!("could not read it: {e}")),
        };
        match last_read {
            Ok(t) if t < self.cutoff(ctx) => {}
            Ok(_) => return skipped("read since the plan".into()),
            Err(e) => return skipped(format!("could not read its dates: {e}")),
        }
        if let Some(why) = ctx.in_use.keep_reason(path) {
            return skipped(why);
        }
        remove_all(ctx, &[path.to_path_buf()])
    }

    fn apply_revision(&self, repo: &Path, rev: &str, ctx: &Ctx) -> Freed {
        let how = self.how(&self.hf_hub);
        let revs = match scan_repo(repo, how) {
            Ok(r) => r,
            Err(e) => return skipped(format!("could not read the repo: {e}")),
        };
        let Some(this) = revs.iter().find(|r| r.rev == rev) else {
            return skipped("revision is gone".into());
        };
        if this.last_read >= self.cutoff(ctx) {
            return skipped("read since the plan".into());
        }
        let scan = match ctx.in_use.scan() {
            Ok(s) => s,
            Err(e) => return skipped(format!("could not list processes: {e}")),
        };
        if let Some(why) = revision_in_use(this, repo, &scan) {
            return skipped(why);
        }
        let others: Vec<&Revision> = revs.iter().filter(|r| r.rev != rev).collect();
        if others.is_empty() {
            // The repo's last revision: the whole repo folder goes, unless
            // anything in it is in use (a download writes
            // `blobs/<hash>.incomplete` before its snapshot exists).
            if let Some(why) = scan.keep_reason(repo) {
                return skipped(why);
            }
            return remove_all(ctx, &[repo.to_path_buf()]);
        }
        let shared: BTreeSet<&PathBuf> = others.iter().flat_map(|o| &o.blobs).collect();
        let mut paths = vec![this.dir.clone()];
        paths.extend(
            this.blobs
                .iter()
                .filter(|b| !shared.contains(b) && fs::symlink_metadata(b).is_ok())
                .cloned(),
        );
        paths.extend(refs_to(repo, rev));
        for extra in [
            repo.join("trees").join(format!("{rev}.json")),
            repo.join(".no_exist").join(rev),
        ] {
            if fs::symlink_metadata(&extra).is_ok() {
                paths.push(extra);
            }
        }
        remove_all(ctx, &paths)
    }
}

fn skipped(why: String) -> Freed {
    Freed {
        bytes: Some(0),
        outcome: Outcome::Skipped(why),
    }
}

/// Remove `paths` in order through the Guard; the first failure stops it.
/// The snapshot goes first, so a revision is never left pointing at missing
/// blobs.
fn remove_all(ctx: &Ctx, paths: &[PathBuf]) -> Freed {
    let mut freed = 0u64;
    for p in paths {
        match ctx.guard.remove(p) {
            Ok(b) => freed += b,
            Err(RemoveError::Refused(r)) => {
                return Freed {
                    bytes: Some(freed),
                    outcome: Outcome::Refused(format!("{}: {r}", p.display())),
                }
            }
            Err(RemoveError::Io {
                bytes_freed,
                source,
            }) => {
                return Freed {
                    bytes: Some(freed + bytes_freed),
                    outcome: Outcome::Failed(format!("{}: {source}", p.display())),
                }
            }
        }
    }
    Freed {
        bytes: Some(freed),
        outcome: Outcome::Freed,
    }
}

impl Bucket for ModelCaches {
    fn name(&self) -> &'static str {
        MODEL_CACHES
    }

    /// Idle revisions and checkpoints not read for `model_max_age_days`,
    /// least recently read first.
    fn plan(&self, ctx: &Ctx) -> anyhow::Result<Vec<Action>> {
        let hf = self.hf_hub.exists();
        let torch = self.torch_checkpoints.exists();
        if !hf && !torch {
            return Ok(Vec::new());
        }
        let scan = ctx
            .in_use
            .scan()
            .context("listing processes; no model deleted this Run")?;
        let mut found = Vec::new();
        if hf {
            self.hf_candidates(ctx, &scan, &mut found)?;
        }
        if torch {
            self.torch_candidates(ctx, &scan, &mut found);
        }
        found.sort_by(|a, b| (a.last_read, &a.path).cmp(&(b.last_read, &b.path)));
        Ok(found
            .into_iter()
            .map(|c| Action {
                bucket: MODEL_CACHES.into(),
                kind: ActionKind::Path(c.path),
                estimate: c.estimate,
                reason: Some(c.reason),
            })
            .collect())
    }

    fn apply(&self, action: &Action, ctx: &Ctx) -> Freed {
        let ActionKind::Path(path) = &action.kind else {
            return Freed {
                bytes: None,
                outcome: Outcome::Failed("model-caches has no commands".into()),
            };
        };
        if let Some((repo, rev)) = self.revision_of(path) {
            self.apply_revision(repo, &rev, ctx)
        } else if path.parent() == Some(self.torch_checkpoints.as_path()) {
            self.apply_checkpoint(path, ctx)
        } else {
            Freed {
                bytes: Some(0),
                outcome: Outcome::Refused("not a model revision or checkpoint".into()),
            }
        }
    }
}
