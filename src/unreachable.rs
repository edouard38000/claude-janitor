//! The Unreachable Floor notice: when a real Run ends below the Floor with
//! nothing left to clean, find the largest folders under the home dir outside
//! every Bucket root, store them for `claude-janitor report`, and send at most
//! one notification a day about them. Nothing here deletes anything: Claude's
//! `vm_bundles` and app caches are listed, never touched.
//!
//! The size scan uses parallel-disk-usage's [`TreeBuilder`] as a library: one
//! parallel walk of the home volume (symlinks never followed, other volumes
//! never entered, Bucket roots skipped), keeping the tree down to
//! [`MAX_DEPTH`] levels below the home dir. Sizes are allocated blocks.

use std::cmp::Reverse;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use chrono::{DateTime, Local, SecondsFormat};
use parallel_disk_usage::data_tree::DataTree;
use parallel_disk_usage::size::Bytes;
use parallel_disk_usage::tree_builder::{Info, TreeBuilder};
use serde::{Deserialize, Serialize};

use crate::guard::{HOME_ALLOW_ROOTS, TARGET_ROOT};
use crate::notify::{Notifier, TITLE};
use crate::report::gb;
use crate::runlog::RunRecord;
use crate::runner::OVER_CAP;

/// How many folders the notice lists.
pub const TOP_N: usize = 10;
/// The deepest folder the notice can name, counted from the home dir
/// (`~/Library/Application Support/Claude/vm_bundles` is 4).
pub const MAX_DEPTH: usize = 4;
/// How many folders the notification itself names; `report` shows them all.
pub const NOTIFY_NAMES: usize = 3;

/// The folders the can't-free scan skips: every built-in Guard allow root, as
/// given and as spelled under `home`, except the build-target root (`~/code`).
/// That root is allowed only so the Guard can pass an ignored `target/` inside
/// it; the rest of `~/code` is no Bucket, so it stays in the list.
pub fn bucket_roots(allow_roots: &[PathBuf], home: &Path) -> Vec<PathBuf> {
    let code = home.join(TARGET_ROOT);
    let code_canonical = code.canonicalize().ok();
    let mut roots: Vec<PathBuf> = allow_roots.to_vec();
    roots.extend(HOME_ALLOW_ROOTS.iter().map(|r| home.join(r)));
    roots.retain(|r| *r != code && Some(r) != code_canonical.as_ref());
    roots
}

/// One folder and its size on disk, Bucket roots inside it not counted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirSize {
    pub path: PathBuf,
    pub bytes: u64,
}

/// The stored can't-free list of the last Unreachable Floor Run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notice {
    /// Local date of the Run (YYYY-MM-DD): one notice per date.
    pub date: String,
    pub scanned_at: String,
    pub free: u64,
    pub floor: u64,
    /// The first item left because it is bigger than the whole Per-run cap,
    /// and why, for humans.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub oversized: Option<String>,
    /// Largest first.
    pub dirs: Vec<DirSize>,
    /// Whether the notification went out.
    pub notified: bool,
    /// Folders the scan could not read (counted as empty): macOS privacy
    /// protection hides some from a launchd agent without Full Disk Access.
    #[serde(default)]
    pub unreadable: usize,
    /// Why it did not, or why the scan failed.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
}

/// What a scan found.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Scan {
    /// Largest first.
    pub dirs: Vec<DirSize>,
    /// Paths that could not be read, so were counted as empty.
    pub unreadable: usize,
}

/// Finds the largest folders under `home`, skipping `excluded` subtrees.
pub trait SizeScan {
    fn largest_dirs(&self, home: &Path, excluded: &[PathBuf], n: usize) -> io::Result<Scan>;
}

/// The real scan, built on parallel-disk-usage.
pub struct PduScan;

/// A tree node's name: the entry name and whether it is a real directory.
struct Entry {
    name: OsString,
    dir: bool,
}

impl SizeScan for PduScan {
    fn largest_dirs(&self, home: &Path, excluded: &[PathBuf], n: usize) -> io::Result<Scan> {
        let dev = fs::symlink_metadata(home)?.dev();
        let unreadable = AtomicUsize::new(0);
        let unreadable_ref = &unreadable;
        let failed = move || {
            unreadable_ref.fetch_add(1, Ordering::Relaxed);
        };
        let get_info = |path: &PathBuf| -> Info<Entry, Bytes> {
            if excluded.iter().any(|r| r == path) {
                return Info::default();
            }
            let Ok(meta) = fs::symlink_metadata(path) else {
                failed();
                return Info::default();
            };
            let size = Bytes::from(crate::guard::allocated(&meta));
            if !meta.is_dir() || meta.dev() != dev {
                return Info {
                    size,
                    children: Vec::new(),
                };
            }
            let children = fs::read_dir(path)
                .map(|it| {
                    it.filter_map(Result::ok)
                        .map(|e| Entry {
                            dir: e.file_type().is_ok_and(|t| t.is_dir()),
                            name: e.file_name(),
                        })
                        .collect()
                })
                .unwrap_or_else(|_| {
                    failed();
                    Vec::new()
                });
            Info { size, children }
        };
        let tree: DataTree<Entry, Bytes> = TreeBuilder {
            path: home.to_path_buf(),
            name: Entry {
                name: home.as_os_str().to_owned(),
                dir: true,
            },
            get_info,
            join_path: |p: &PathBuf, e: &Entry| p.join(&e.name),
            // TreeBuilder keeps children of nodes above this depth; depth
            // MAX_DEPTH nodes are kept with their total size.
            max_depth: MAX_DEPTH as u64 + 1,
        }
        .into();
        Ok(Scan {
            dirs: pick_largest(&tree, home, n),
            unreadable: unreadable.into_inner(),
        })
    }
}

struct Cand<'t> {
    path: PathBuf,
    depth: usize,
    node: &'t DataTree<Entry, Bytes>,
}

impl Cand<'_> {
    fn bytes(&self) -> u64 {
        self.node.size().inner()
    }
}

fn dir_children<'a, 't>(parent: &'a Cand<'t>) -> impl Iterator<Item = Cand<'t>> + 'a {
    parent
        .node
        .children()
        .iter()
        .filter(|c| c.name().dir)
        .map(move |c| Cand {
            path: parent.path.join(&c.name().name),
            depth: parent.depth + 1,
            node: c,
        })
}

/// Whether listing `top`'s subfolders instead of `top` still accounts for more
/// than half of it: of `top`'s subfolders and the other candidates, the
/// `slots` largest are what the list could still hold.
fn splits_well(top: &Cand, others: &[Cand], slots: usize) -> bool {
    let mut sizes: Vec<(u64, bool)> = others.iter().map(|c| (c.bytes(), false)).collect();
    sizes.extend(dir_children(top).map(|c| (c.bytes(), true)));
    sizes.sort_by_key(|&(b, _)| Reverse(b));
    let covered: u64 = sizes
        .iter()
        .take(slots)
        .filter(|&&(_, mine)| mine)
        .map(|&(b, _)| b)
        .sum();
    covered.saturating_mul(2) > top.bytes()
}

/// The `n` largest folders, each named as deep as it can be while the list
/// still accounts for most of its space: take the largest candidate, and
/// replace it by its subfolders when those that would still make the list
/// hold more than half of it; otherwise list it whole. So `~/Library` turns
/// into `~/Library/Application Support/Claude/vm_bundles` and the app
/// containers, while a folder of many small parts, or of loose files, stays
/// whole.
fn pick_largest(tree: &DataTree<Entry, Bytes>, home: &Path, n: usize) -> Vec<DirSize> {
    let root = Cand {
        path: home.to_path_buf(),
        depth: 0,
        node: tree,
    };
    let mut cands: Vec<Cand> = dir_children(&root).collect();
    let mut out = Vec::new();
    while out.len() < n {
        cands.sort_by_key(|c| Reverse(c.bytes()));
        if cands.is_empty() || cands[0].bytes() == 0 {
            break;
        }
        let top = cands.remove(0);
        if top.depth < MAX_DEPTH && splits_well(&top, &cands, n - out.len()) {
            let kids: Vec<Cand> = dir_children(&top).collect();
            cands.extend(kids);
        } else {
            out.push(DirSize {
                bytes: top.bytes(),
                path: top.path,
            });
        }
    }
    out
}

/// Where the last notice is kept (`~/Library/Logs/claude-janitor/unreachable.json`).
pub struct NoticeStore {
    path: PathBuf,
}

impl NoticeStore {
    pub fn new(path: impl Into<PathBuf>) -> NoticeStore {
        NoticeStore { path: path.into() }
    }

    pub fn load(&self) -> io::Result<Option<Notice>> {
        match fs::read(&self.path) {
            Ok(b) => serde_json::from_slice(&b)
                .map(Some)
                .map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Write atomically (temp file, then rename).
    pub fn save(&self, notice: &Notice) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut tmp = self.path.as_os_str().to_owned();
        tmp.push(".tmp");
        let body = serde_json::to_vec_pretty(notice).map_err(io::Error::other)?;
        fs::write(&tmp, body)?;
        fs::rename(&tmp, &self.path)
    }
}

/// What the end-of-Run hook needs.
pub struct NoticeCtx<'a> {
    pub home: &'a Path,
    /// Bucket roots: never scanned, never counted.
    pub excluded: &'a [PathBuf],
    pub scan: &'a dyn SizeScan,
    pub store: &'a NoticeStore,
    pub notifier: &'a dyn Notifier,
    pub now: SystemTime,
}

/// `path` relative to the home dir as `~/…`, for humans.
pub fn tilde(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// The notification text for a notice.
pub fn message_for(notice: &Notice, home: &Path) -> String {
    let names: Vec<String> = notice
        .dirs
        .iter()
        .take(NOTIFY_NAMES)
        .map(|d| format!("{} {}", tilde(&d.path, home), gb(d.bytes)))
        .collect();
    let largest = if names.is_empty() {
        String::new()
    } else {
        format!(" Largest: {}.", names.join(", "))
    };
    let left = match &notice.oversized {
        Some(item) => format!("but I can't clean {item}"),
        None => "nothing left I may clean".into(),
    };
    format!(
        "⚠️ {} free, below the {} Floor, {left}.{largest} See `claude-janitor report`.",
        gb(notice.free),
        gb(notice.floor),
    )
}

/// The end-of-Run hook. When `rec` is an Unreachable Floor Run (see
/// [`crate::runner::floor_unreachable`]) and no notice was made today: scan,
/// store the list, and notify once. Returns the stored notice when one was
/// made. A failing scan or notifier is recorded in the notice, never raised;
/// only a failure to read or write the store is an error.
pub fn notice_after_run(rec: &RunRecord, ctx: &NoticeCtx) -> io::Result<Option<Notice>> {
    if !crate::runner::floor_unreachable(rec) {
        return Ok(None);
    }
    let now = DateTime::<Local>::from(ctx.now);
    let date = now.date_naive().to_string();
    // At most one a day; a corrupt store is simply replaced.
    if matches!(ctx.store.load(), Ok(Some(n)) if n.date == date) {
        return Ok(None);
    }
    let oversized = rec.actions.iter().find_map(|a| {
        let why = a.detail.as_ref().filter(|d| d.contains(OVER_CAP))?;
        Some(format!("{}: {why}", tilde(a.path.as_ref()?, ctx.home)))
    });
    let mut notice = Notice {
        date,
        scanned_at: now.to_rfc3339_opts(SecondsFormat::Secs, false),
        free: rec.free_after.unwrap_or(0),
        floor: rec.floor,
        oversized,
        dirs: Vec::new(),
        unreadable: 0,
        notified: false,
        error: Some("scan in progress".into()),
    };
    // Claim the day before the (slow) scan, so a Run started meanwhile, or
    // after a crash, does not scan or notify again today.
    ctx.store.save(&notice)?;
    notice.error = None;
    match ctx.scan.largest_dirs(ctx.home, ctx.excluded, TOP_N) {
        Ok(scan) => {
            notice.dirs = scan.dirs;
            notice.unreadable = scan.unreadable;
        }
        Err(e) => notice.error = Some(format!("scan failed: {e}")),
    }
    ctx.store.save(&notice)?;
    match ctx.notifier.notify(TITLE, &message_for(&notice, ctx.home)) {
        Ok(()) => notice.notified = true,
        Err(e) => {
            let prev = notice.error.take().map_or(String::new(), |s| s + "; ");
            notice.error = Some(format!("{prev}notification failed: {e}"));
        }
    }
    ctx.store.save(&notice)?;
    Ok(Some(notice))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str, size: u64, children: Vec<DataTree<Entry, Bytes>>) -> DataTree<Entry, Bytes> {
        DataTree::dir(
            Entry {
                name: name.into(),
                dir: true,
            },
            Bytes::from(size),
            children,
        )
    }

    fn file(name: &str, size: u64) -> DataTree<Entry, Bytes> {
        DataTree::file(
            Entry {
                name: name.into(),
                dir: false,
            },
            Bytes::from(size),
        )
    }

    fn names(v: &[DirSize]) -> Vec<String> {
        v.iter().map(|d| tilde(&d.path, Path::new("/h"))).collect()
    }

    #[test]
    fn drills_into_a_folder_whose_subfolder_still_ranks() {
        let tree = dir(
            "/h",
            0,
            vec![
                dir(
                    "Library",
                    0,
                    vec![
                        dir("Containers", 50, vec![]),
                        dir("Caches", 30, vec![]),
                        file("big.db", 40),
                    ],
                ),
                dir("code", 0, vec![dir("a", 10, vec![]), dir("b", 10, vec![])]),
                file("loose.iso", 500),
            ],
        );
        // Library (120) -> its subfolders; code (20) stays whole when only 3 fit.
        let top = pick_largest(&tree, Path::new("/h"), 3);
        assert_eq!(
            names(&top),
            ["~/Library/Containers", "~/Library/Caches", "~/code"]
        );
        assert_eq!(top[0].bytes, 50);
        // With room for more, code splits too; files are never listed.
        let top = pick_largest(&tree, Path::new("/h"), 10);
        assert_eq!(
            names(&top),
            [
                "~/Library/Containers",
                "~/Library/Caches",
                "~/code/a",
                "~/code/b"
            ]
        );
    }
}
