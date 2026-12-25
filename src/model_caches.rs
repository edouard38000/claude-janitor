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
//! a link only.
//!
//! **Shared blob store** (`hub/blobs/<xx>/<sha256>`): some tools (mlx-audio
//! through huggingface_hub with hf_xet) keep one content-addressed store for
//! the whole hub, and a repo's `blobs/<hash>` is a symlink into it. A store
//! blob goes, with its `.lock` and `.refs` sidecars, when no symlink anywhere
//! under the hub resolves to it any more: either because the revisions
//! planned before it in the same Run delete its last links (`last link goes
//! with <repo>/snapshots/<rev>`), or because nothing links to it already and
//! it is past the age (`orphan, not read for N d`). Links are counted again
//! with a fresh walk of the hub right before each deletion, and a store blob
//! whose blob, `.lock` or `.refs` is in use stays whole. One bigger than the
//! whole Per-run cap stays too, and so does the revision with its last links.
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

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Context;

use crate::bucket::{Action, ActionKind, Bucket, Ctx, Freed, Outcome};
use crate::config::MODEL_CACHES;
use crate::guard::{allocated, RemoveError};
use crate::in_use::InUseScan;
use crate::report::gb;
use crate::runner::OVER_CAP;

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

/// A planned deletion.
struct Candidate {
    /// Plan order: last read, then path; a store blob freed by revisions
    /// takes the key of the last of them, with `1` to come right after it.
    key: (SystemTime, PathBuf, u8),
    path: PathBuf,
    estimate: Option<u64>,
    reason: String,
    /// Path prefixes whose symlinks this deletion removes (a revision's
    /// snapshot folder and own blobs, or its whole repo).
    drops: Vec<PathBuf>,
}

/// Sidecar files of a store blob, deleted with it.
const STORE_SIDECARS: &[&str] = &["refs", "lock"];

/// The `.refs` and `.lock` sidecar paths of a store blob.
fn sidecars(blob: &Path) -> Vec<PathBuf> {
    STORE_SIDECARS
        .iter()
        .map(|ext| {
            let mut name = blob.as_os_str().to_os_string();
            name.push(".");
            name.push(ext);
            PathBuf::from(name)
        })
        .collect()
}

/// Whether `name` looks like a content hash (hex digits only).
fn is_hash(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Every symlink under `hub` (the store included, symlinked folders never
/// followed) that resolves into `store`, keyed by the store blob it
/// resolves to. A link counts if either its lexical target or its fully
/// resolved target lands in the store, so a chain (snapshot link -> repo
/// blob link -> store blob) counts too. Any folder that can't be read makes
/// the walk fail: a link might hide there.
fn store_links(hub: &Path, store: &Path) -> io::Result<BTreeMap<PathBuf, BTreeSet<PathBuf>>> {
    let store_real = fs::canonicalize(store).ok();
    let mut out: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
    let mut stack = vec![hub.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let ft = entry.file_type()?;
            if ft.is_dir() {
                stack.push(path);
                continue;
            }
            if !ft.is_symlink() {
                continue;
            }
            let lexical = normalize(&dir.join(fs::read_link(&path)?));
            let mut keys = Vec::new();
            if lexical.starts_with(store) {
                keys.push(lexical);
            }
            if let (Some(real_store), Ok(real)) = (&store_real, fs::canonicalize(&path)) {
                if let Ok(rel) = real.strip_prefix(real_store) {
                    keys.push(store.join(rel));
                }
            }
            for k in keys {
                out.entry(k).or_default().insert(path.clone());
            }
        }
    }
    Ok(out)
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
            // What the ones planned before this one take.
            let mut gone = 0u64;
            // Blobs a later deletion still needs: kept revisions, and the
            // ones planned after this one.
            for (i, r) in going.iter().enumerate() {
                let others: BTreeSet<&PathBuf> = kept
                    .iter()
                    .chain(&going[i + 1..])
                    .flat_map(|o| &o.blobs)
                    .collect();
                if kept.is_empty() && i + 1 == going.len() {
                    // The repo's last revision takes the whole repo folder,
                    // or what is left of it by then.
                    let whole = ctx.guard.size_on_disk(&repo).ok();
                    out.push(Candidate {
                        key: (r.last_read, r.dir.clone(), 0),
                        path: r.dir.clone(),
                        estimate: whole.map(|w| w.saturating_sub(gone)),
                        reason: self.reason(ctx, r.last_read, how),
                        drops: vec![repo.clone()],
                    });
                    continue;
                }
                let mut estimate = ctx.guard.size_on_disk(&r.dir).ok();
                let mut drops = vec![r.dir.clone()];
                for b in r.blobs.iter().filter(|b| !others.contains(b)) {
                    drops.push(b.clone());
                    estimate = match (estimate, ctx.guard.size_on_disk(b)) {
                        (Some(e), Ok(s)) => Some(e + s),
                        // A blob already gone counts nothing.
                        (Some(e), Err(_)) if fs::symlink_metadata(b).is_err() => Some(e),
                        _ => None,
                    };
                }
                gone += estimate.unwrap_or(0);
                out.push(Candidate {
                    key: (r.last_read, r.dir.clone(), 0),
                    path: r.dir.clone(),
                    estimate,
                    reason: self.reason(ctx, r.last_read, how),
                    drops,
                });
            }
        }
        Ok(())
    }

    /// `<hub>/blobs`, the shared blob store.
    fn store(&self) -> PathBuf {
        self.hf_hub.join("blobs")
    }

    /// Whether `path` is a store blob `<hub>/blobs/<xx>/<hash>`.
    fn is_store_blob(&self, path: &Path) -> bool {
        let store = self.store();
        path.parent().and_then(Path::parent) == Some(store.as_path())
            && path
                .file_name()
                .is_some_and(|n| is_hash(&n.to_string_lossy()))
    }

    /// Every store blob, sorted. A store that can't be read whole fails.
    fn store_blobs(&self) -> io::Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        for shard in fs::read_dir(self.store())? {
            let shard = shard?;
            if !shard.file_type()?.is_dir() {
                continue;
            }
            for e in fs::read_dir(shard.path())? {
                let e = e?;
                let path = e.path();
                if e.file_type()?.is_file() && self.is_store_blob(&path) {
                    out.push(path);
                }
            }
        }
        out.sort();
        Ok(out)
    }

    /// Store blobs no link will point to once the `planned` deletions are
    /// done (each planned right after the last of them), and orphans no
    /// link points to now. Both must be past the age and Idle, sidecars
    /// included. If the hub or the store can't be read whole, no store blob
    /// is planned.
    fn store_candidates(
        &self,
        ctx: &Ctx,
        scan: &InUseScan,
        planned: &[Candidate],
        out: &mut Vec<Candidate>,
    ) {
        let store = self.store();
        if !is_dir_no_follow(&store) {
            return;
        }
        let how = self.how(&self.hf_hub);
        let cutoff = self.cutoff(ctx);
        let (Ok(links), Ok(blobs)) = (store_links(&self.hf_hub, &store), self.store_blobs()) else {
            return;
        };
        'blobs: for blob in blobs {
            let Ok(meta) = fs::symlink_metadata(&blob) else {
                continue;
            };
            // A hard-linked blob frees nothing: another name holds it.
            let Ok(last_read) = how.of(&meta) else {
                continue;
            };
            if last_read >= cutoff || meta.nlink() > 1 {
                continue;
            }
            let age = self.reason(ctx, last_read, how);
            let (key, reason) = match links.get(&blob) {
                None => ((last_read, blob.clone(), 0), format!("orphan, {age}")),
                Some(ls) => {
                    // Every link must go with a planned deletion; the blob
                    // follows the last of them.
                    let mut last: Option<&Candidate> = None;
                    for l in ls {
                        let Some(c) = planned
                            .iter()
                            .find(|c| c.drops.iter().any(|d| l.starts_with(d)))
                        else {
                            continue 'blobs;
                        };
                        if last.is_none_or(|x| c.key > x.key) {
                            last = Some(c);
                        }
                    }
                    let Some(c) = last else { continue };
                    let by = c.path.strip_prefix(&self.hf_hub).unwrap_or(&c.path);
                    (
                        (c.key.0, c.key.1.clone(), 1),
                        format!("last link goes with {}, {age}", by.display()),
                    )
                }
            };
            // In use last: each probe of a file is an `lsof` call.
            let mut paths = vec![blob.clone()];
            paths.extend(
                sidecars(&blob)
                    .into_iter()
                    .filter(|p| fs::symlink_metadata(p).is_ok()),
            );
            if paths.iter().any(|p| scan.keep_reason(p).is_some()) {
                continue;
            }
            let estimate = paths
                .iter()
                .map(|p| ctx.guard.size_on_disk(p).ok())
                .sum::<Option<u64>>();
            out.push(Candidate {
                key,
                path: blob,
                estimate,
                reason,
                drops: Vec::new(),
            });
        }
    }

    /// Delete a store blob and its sidecars once no link points to it,
    /// counted with a fresh walk of the hub, and none of them is in use.
    fn apply_store_blob(&self, blob: &Path, ctx: &Ctx) -> Freed {
        let how = self.how(&self.hf_hub);
        let last_read = match fs::symlink_metadata(blob) {
            Ok(m) if m.is_file() && m.nlink() > 1 => {
                return skipped("hard-linked: another name holds it".into())
            }
            Ok(m) if m.is_file() => how.of(&m),
            Ok(_) => return skipped("not a store blob".into()),
            Err(e) => return skipped(format!("could not read it: {e}")),
        };
        match last_read {
            Ok(t) if t < self.cutoff(ctx) => {}
            Ok(_) => return skipped("read since the plan".into()),
            Err(e) => return skipped(format!("could not read its dates: {e}")),
        }
        match store_links(&self.hf_hub, &self.store()) {
            Err(e) => return skipped(format!("could not count its links: {e}")),
            Ok(links) => {
                if let Some(l) = links.get(blob).and_then(|ls| ls.iter().next()) {
                    return skipped(format!("still linked from {}", l.display()));
                }
            }
        }
        let scan = match ctx.in_use.scan() {
            Ok(s) => s,
            Err(e) => return skipped(format!("could not list processes: {e}")),
        };
        let mut paths = vec![blob.to_path_buf()];
        paths.extend(
            sidecars(blob)
                .into_iter()
                .filter(|p| fs::symlink_metadata(p).is_ok()),
        );
        if let Some(why) = paths.iter().find_map(|p| scan.keep_reason(p)) {
            return skipped(why);
        }
        remove_all(ctx, &paths)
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
                key: (last_read, path.clone(), 0),
                estimate: ctx.guard.size_on_disk(&path).ok(),
                reason: self.reason(ctx, last_read, how),
                path,
                drops: Vec::new(),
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
        let shared: BTreeSet<&PathBuf> = others.iter().flat_map(|o| &o.blobs).collect();
        // No Run can take a store blob bigger than the whole cap. Without its
        // last links the model would be lost and nothing freed.
        let cap = ctx.config.cap_bytes();
        let own = this.targets.iter().filter(|t| !shared.contains(t));
        let biggest = own.flat_map(fs::metadata).map(|m| allocated(&m)).max();
        if let Some(size) = biggest.filter(|size| *size > cap) {
            return skipped(format!("its {} file {OVER_CAP} {} cap", gb(size), gb(cap)));
        }
        if others.is_empty() {
            // The repo's last revision: the whole repo folder goes, unless
            // anything in it is in use (a download writes
            // `blobs/<hash>.incomplete` before its snapshot exists).
            if let Some(why) = scan.keep_reason(repo) {
                return skipped(why);
            }
            return remove_all(ctx, &[repo.to_path_buf()]);
        }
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

    /// Idle revisions, store blobs and checkpoints not read for
    /// `model_max_age_days`, least recently read first; a store blob freed
    /// by revisions comes right after the last of them.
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
            let mut blobs = Vec::new();
            self.store_candidates(ctx, &scan, &found, &mut blobs);
            found.extend(blobs);
        }
        if torch {
            self.torch_candidates(ctx, &scan, &mut found);
        }
        found.sort_by(|a, b| (&a.key, &a.path).cmp(&(&b.key, &b.path)));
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
        if self.is_store_blob(path) {
            self.apply_store_blob(path, ctx)
        } else if let Some((repo, rev)) = self.revision_of(path) {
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
