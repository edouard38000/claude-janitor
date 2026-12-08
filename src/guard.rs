//! The Guard: the safety core every path deletion goes through.
//!
//! A path may be deleted only when, after resolving symlinks in its parent
//! directories, it lies strictly inside one of the allowlisted roots, outside
//! every denylisted directory, does not escape through a symlink, and neither
//! it nor any directory between it and its root holds a `.git` entry.
//!
//! The allowlist and denylist are compiled in ([`Guard::builtin`]); config can
//! only narrow them ([`Guard::narrowed`]). A root that is, or resolves to, an
//! ancestor of the home dir or of a denylisted dir is dropped, and the session
//! scratch root must be a real directory owned by the user.
//! A path that is, or holds, a kept entry ([`KEEP_IN_ROOTS`]) where it really
//! lies is refused, so a token symlinked into the cache keeps its target.
//!
//! One exception to the `.git` rule (ADR 0001): under `~/code`, a root for
//! this exception only, the Guard allows a directory named `target` that sits
//! next to a `Cargo.toml`, is ignored (and not tracked) by git and holds no
//! `.git`. Nothing else under `~/code` is deletable.
//!
//! Removal works relative to directory file descriptors opened with
//! `O_NOFOLLOW` (`openat`/`unlinkat`), so swapping a directory for a symlink
//! mid-removal can't redirect it; it never crosses into another filesystem.
//! Every deletion of the crate lives in this module.

use std::ffi::{CStr, CString};
use std::fs;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};

/// Why the Guard refused a path.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("path is not absolute")]
    NotAbsolute,
    #[error("path has a `..` component")]
    ParentComponent,
    #[error("path cannot be resolved: {0}")]
    Unresolvable(String),
    #[error("path is under denylisted {0}")]
    Denylisted(PathBuf),
    #[error("path is outside every allowlisted root")]
    OutsideAllowlist,
    #[error("path escapes its root through a symlink to {0}")]
    SymlinkEscape(PathBuf),
    #[error("path is an allowlisted root itself")]
    AllowRoot,
    #[error("path is or holds {1}, where kept {0} really lies")]
    HoldsKept(PathBuf, PathBuf),
    #[error("path is in or contains a git working tree ({0})")]
    ContainsGit(PathBuf),
    #[error("not an ignored build target: {0}")]
    NotBuildTarget(&'static str),
}

/// A failed [`Guard::remove`].
#[derive(Debug, thiserror::Error)]
pub enum RemoveError {
    #[error("refused by the Guard: {0}")]
    Refused(#[from] Refusal),
    #[error("removal failed after freeing {bytes_freed} bytes: {source}")]
    Io {
        bytes_freed: u64,
        #[source]
        source: io::Error,
    },
}

/// Directories under the home dir that are never deletable (story 10).
pub const DENYLIST: &[&str] = &[
    "Movies",
    "Documents",
    "Desktop",
    "Downloads",
    "Pictures",
    "Music",
    "Library/Mobile Documents",
    ".claude/projects",
];

/// Cache roots under the home dir that may be deleted from.
/// uv: `~/.cache/uv` (uv's default on macOS and Linux); npm: the `_cacache`
/// content store; pip: `~/Library/Caches/pip` (pip's default on macOS);
/// model caches: `~/.cache/huggingface` and `~/.cache/torch` (the Hugging
/// Face hub and torch hub defaults).
pub const HOME_ALLOW_ROOTS: &[&str] = &[
    ".cache/uv",
    ".npm/_cacache",
    "Library/Caches/pip",
    ".cache/huggingface",
    ".cache/torch",
];

/// Files inside an allow root that are not regenerable cache entries: the
/// Hugging Face login tokens and accelerate config live in its cache dir.
/// Refused like the denylist, but a root may contain them.
pub const KEEP_IN_ROOTS: &[&str] = &[
    ".cache/huggingface/token",
    ".cache/huggingface/stored_tokens",
    ".cache/huggingface/accelerate",
];

/// The root, under the home dir, of the build-target exception: inside it
/// only an ignored `target/` next to a `Cargo.toml` may be deleted.
pub const TARGET_ROOT: &str = "code";

/// The one directory name the build-target exception allows.
const TARGET_DIR: &str = "target";

/// The compiled-in allowlist and denylist, possibly narrowed by config.
///
/// Every entry is kept both as given and canonicalised (when it exists), so
/// that `/tmp` → `/private/tmp`-style symlinks can't slip a path past a check.
#[derive(Debug, Clone)]
pub struct Guard {
    allow: Vec<PathBuf>,
    /// The built-in roots, never narrowed: the `.git` walk in [`Guard::check`]
    /// goes up to the built-in root, so narrowing to a root below a `.git`
    /// can't hide that `.git`.
    builtin_allow: Vec<PathBuf>,
    deny: Vec<PathBuf>,
    /// The compiled-in denylist only: a root may not contain one of these.
    /// (A config `extra_deny` entry inside a root just carves it out.)
    core_deny: Vec<PathBuf>,
    /// The home dir, as given and canonicalised: no root may contain it.
    homes: Vec<PathBuf>,
    /// The kept entries ([`KEEP_IN_ROOTS`]) as given: a path that holds one
    /// where it really lies (resolved again at each check) is refused.
    kept: Vec<PathBuf>,
    /// `~/code`, as given and canonicalised: an allow root at or under one
    /// of these allows only the build-target exception.
    target_roots: Vec<PathBuf>,
}

fn with_canonical(p: PathBuf) -> Vec<PathBuf> {
    let mut v = vec![p.clone()];
    if let Ok(c) = p.canonicalize() {
        if c != p {
            v.push(c);
        }
    }
    v
}

fn lexically_clean(p: &Path) -> bool {
    p.is_absolute() && !p.components().any(|c| c == Component::ParentDir)
}

/// A root is usable only if it is a clean absolute path that is not `/`, not
/// the home dir or an ancestor of it, and neither inside nor an ancestor of a
/// denylisted dir. This stops a root symlinked to `~` (or `/Users`, or
/// `~/Documents`) from widening the allowlist.
fn safe_root(r: &Path, homes: &[PathBuf], deny: &[PathBuf]) -> bool {
    lexically_clean(r)
        && r.parent().is_some()
        && !homes.iter().any(|h| h.starts_with(r))
        && !deny.iter().any(|d| r.starts_with(d) || d.starts_with(r))
}

/// The session scratch root must not be a symlink and, when it exists, must
/// be a directory owned by `uid` (`/private/tmp` is world-writable, so anyone
/// could pre-create it).
fn scratch_root_ok(root: &Path, uid: u32) -> bool {
    match fs::symlink_metadata(root) {
        Ok(m) => m.is_dir() && m.uid() == uid,
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

impl Guard {
    /// The compiled-in roots for `home` and the session scratch base
    /// (`/private/tmp` in production) of user `uid`.
    pub fn builtin(home: &Path, scratch_base: &Path, uid: u32) -> Guard {
        let homes = with_canonical(home.to_path_buf());
        let core_deny: Vec<PathBuf> = DENYLIST
            .iter()
            .flat_map(|d| with_canonical(home.join(d)))
            .collect();
        let kept: Vec<PathBuf> = KEEP_IN_ROOTS.iter().map(|d| home.join(d)).collect();
        let mut deny = core_deny.clone();
        deny.extend(kept.iter().cloned().flat_map(with_canonical));
        let scratch = scratch_base.join(format!("claude-{uid}"));
        let target_roots = with_canonical(home.join(TARGET_ROOT));
        let mut lexical: Vec<PathBuf> = HOME_ALLOW_ROOTS.iter().map(|r| home.join(r)).collect();
        lexical.push(home.join(TARGET_ROOT));
        if scratch_root_ok(&scratch, uid) {
            lexical.push(scratch);
        }
        let mut allow = Vec::new();
        for root in lexical {
            let forms = with_canonical(root);
            // If either form of a root is unsafe, the root is dropped whole.
            if forms.iter().all(|r| safe_root(r, &homes, &core_deny)) {
                allow.extend(forms);
            }
        }
        allow.sort();
        allow.dedup();
        Guard {
            builtin_allow: allow.clone(),
            allow,
            core_deny,
            deny,
            homes,
            kept,
            target_roots,
        }
    }

    /// Narrow the Guard. With `allow_roots`, keep only the intersection of the
    /// built-in roots with the given ones (an entry outside every built-in root
    /// is dropped; an empty list leaves nothing deletable). `extra_deny`
    /// entries are added to the denylist. This can never widen the Guard.
    pub fn narrowed(self, allow_roots: Option<&[PathBuf]>, extra_deny: &[PathBuf]) -> Guard {
        let homes = self.homes;
        let kept = self.kept;
        let target_roots = self.target_roots;
        let core_deny = self.core_deny;
        let mut deny = self.deny;
        deny.extend(extra_deny.iter().cloned().flat_map(with_canonical));
        // Usable: safe against the compiled-in denylist, and not inside any
        // deny entry (an extra entry inside a root only carves it out).
        let usable =
            |r: &Path| safe_root(r, &homes, &core_deny) && !deny.iter().any(|d| r.starts_with(d));
        let mut allow = match allow_roots {
            None => self.allow,
            Some(wanted) => {
                let mut out = Vec::new();
                for w in wanted.iter().cloned().flat_map(with_canonical) {
                    if !usable(&w) {
                        continue;
                    }
                    for b in &self.allow {
                        if w.starts_with(b) {
                            out.push(w.clone());
                        } else if b.starts_with(&w) {
                            out.push(b.clone());
                        }
                    }
                }
                out
            }
        };
        allow.retain(|r| usable(r));
        allow.sort();
        allow.dedup();
        Guard {
            allow,
            builtin_allow: self.builtin_allow,
            deny,
            core_deny,
            homes,
            kept,
            target_roots,
        }
    }

    /// The effective allowlisted roots.
    pub fn allow_roots(&self) -> &[PathBuf] {
        &self.allow
    }

    fn root_of(&self, p: &Path) -> Option<&Path> {
        deepest_root(&self.allow, p)
    }

    /// Refuse `real` (a canonical parent joined with a leaf) when it is or
    /// holds a place where a kept entry's data lies, resolved now (see
    /// [`kept_places`]). A kept entry can be a symlink, say the Hugging Face
    /// token pointing at a file in the cache: removing the directory that
    /// holds its target, or a link along the way, would lose the kept data.
    fn check_kept(&self, real: &Path) -> Result<(), Refusal> {
        for k in &self.kept {
            let places = kept_places(k)
                .map_err(|e| Refusal::Unresolvable(format!("kept {}: {e}", k.display())))?;
            if let Some(p) = places.into_iter().find(|p| p.starts_with(real)) {
                return Err(Refusal::HoldsKept(k.clone(), p));
            }
        }
        Ok(())
    }

    fn denied_by(&self, p: &Path) -> Option<&Path> {
        self.deny
            .iter()
            .find(|d| p.starts_with(d))
            .map(PathBuf::as_path)
    }

    /// Check `path`; on success return its resolved path (parent directories
    /// canonicalised, the final component kept as is, so a symlink leaf is
    /// returned as the link itself, never its target).
    pub fn check(&self, path: &Path) -> Result<PathBuf, Refusal> {
        if !path.is_absolute() {
            return Err(Refusal::NotAbsolute);
        }
        if path.components().any(|c| c == Component::ParentDir) {
            return Err(Refusal::ParentComponent);
        }
        if let Some(d) = self.denied_by(path) {
            return Err(Refusal::Denylisted(d.to_path_buf()));
        }
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(Refusal::OutsideAllowlist);
        };
        let real_parent = parent
            .canonicalize()
            .map_err(|e| Refusal::Unresolvable(e.to_string()))?;
        let real = real_parent.join(name);
        let meta = fs::symlink_metadata(&real).map_err(|e| Refusal::Unresolvable(e.to_string()))?;

        let lexical_root = self.root_of(path);
        let Some(root) = self.root_of(&real) else {
            if lexical_root.is_some() {
                return Err(Refusal::SymlinkEscape(real));
            }
            if let Some(d) = self.denied_by(&real) {
                return Err(Refusal::Denylisted(d.to_path_buf()));
            }
            return Err(Refusal::OutsideAllowlist);
        };
        // A path that leaves its root through a symlink into another root is
        // an escape too (#35): below its root as written, it must stay below
        // where that root resolves now. A path that is a root itself is
        // skipped: its last name is never followed (it is refused below).
        // Its built-in root too: a narrowed root symlinked out of its
        // built-in one must not let a path out with it.
        let builtin_root = deepest_root(&self.builtin_allow, path);
        for l in [lexical_root, builtin_root]
            .into_iter()
            .flatten()
            .filter(|l| *l != path)
        {
            let l = l
                .canonicalize()
                .map_err(|e| Refusal::Unresolvable(format!("root {}: {e}", l.display())))?;
            if !real.starts_with(&l) {
                return Err(Refusal::SymlinkEscape(real));
            }
        }
        if let Some(d) = self.denied_by(&real) {
            return Err(Refusal::Denylisted(d.to_path_buf()));
        }
        if real == root {
            return Err(Refusal::AllowRoot);
        }
        // Before the build-target exception: a kept entry may point into a
        // `target/` too. A symlink leaf holds nothing (unlinking it never
        // touches its target), and a canonical path never runs through one.
        self.check_kept(&real)?;
        if let Some(code) = self.target_roots.iter().find(|t| root.starts_with(t)) {
            return build_target(&real, &real_parent, &meta, code);
        }

        if meta.file_type().is_symlink() {
            // Unlinking never touches the target, but a link that resolves
            // outside every root (or into the denylist) is refused anyway.
            if let Ok(target) = real.canonicalize() {
                if self.root_of(&target).is_none() || self.denied_by(&target).is_some() {
                    return Err(Refusal::SymlinkEscape(target));
                }
            }
        }

        // `.git` in the path itself or in any directory from the root down.
        // The walk goes up to the built-in root, not a narrowed one: a config
        // root below a `.git` must not hide it (#32). Every narrowed root lies
        // inside a built-in one, so this is never shallower than `root`.
        let walk_to = deepest_root(&self.builtin_allow, &real).unwrap_or(root);
        let mut dir = Some(real.as_path());
        while let Some(d) = dir {
            if d.file_name().is_some_and(|n| n == ".git") {
                return Err(Refusal::ContainsGit(d.to_path_buf()));
            }
            let dot_git = d.join(".git");
            if fs::symlink_metadata(&dot_git).is_ok() {
                return Err(Refusal::ContainsGit(dot_git));
            }
            if d == walk_to {
                break;
            }
            dir = d.parent();
        }
        // `.git` anywhere below a directory.
        if meta.is_dir() {
            if let Some(g) =
                find_git_below(&real).map_err(|e| Refusal::Unresolvable(e.to_string()))?
            {
                return Err(Refusal::ContainsGit(g));
            }
        }
        Ok(real)
    }

    /// Size on disk of `path` (allocated blocks, never following symlinks),
    /// after a [`Guard::check`]. Used to estimate path actions.
    pub fn size_on_disk(&self, path: &Path) -> Result<u64, RemoveError> {
        let real = self.check(path)?;
        tree_size(&real).map_err(|source| RemoveError::Io {
            bytes_freed: 0,
            source,
        })
    }

    /// Check `path` and remove it (a file, a symlink, or a whole directory
    /// tree), never following symlinks and never leaving the filesystem the
    /// path is on. Returns the bytes on disk freed.
    pub fn remove(&self, path: &Path) -> Result<u64, RemoveError> {
        let real = self.check(path)?;
        let io_err = |bytes_freed, source| RemoveError::Io {
            bytes_freed,
            source,
        };
        let (Some(parent), Some(name)) = (real.parent(), real.file_name()) else {
            return Err(Refusal::OutsideAllowlist.into());
        };
        // `parent` is canonical (no symlinks); O_NOFOLLOW guards its last
        // component against a swap since the check, and the inode must still
        // be the one `check` resolved.
        let dir = rustix::fs::open(
            parent,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| io_err(0, e.into()))?;
        let opened = rustix::fs::fstat(&dir).map_err(|e| io_err(0, e.into()))?;
        let now = fs::symlink_metadata(parent).map_err(|e| io_err(0, e))?;
        if opened.st_ino as u64 != now.ino() || opened.st_dev as u64 != now.dev() {
            return Err(io_err(
                0,
                io::Error::other("parent directory changed under us"),
            ));
        }
        let name = CString::new(name.as_bytes()).map_err(|e| io_err(0, io::Error::other(e)))?;
        let mut freed = 0;
        remove_at(&dir, &name, opened.st_dev as u64, &mut freed)
            .map_err(|source| io_err(freed, source))?;
        Ok(freed)
    }
}

/// The deepest of `roots` that `p` lies under.
fn deepest_root<'a>(roots: &'a [PathBuf], p: &Path) -> Option<&'a Path> {
    roots
        .iter()
        .filter(|r| p.starts_with(r))
        .max_by_key(|r| r.components().count())
        .map(PathBuf::as_path)
}

/// Most places [`kept_places`] visits before it gives up (fail closed).
const KEPT_PLACES_MAX: usize = 100_000;

/// Every place where the data of the kept entry `entry` lies: each hop of
/// its symlink chain (parent directories canonicalised, the leaf not
/// followed), and for a directory, the same for each entry inside it. A
/// missing hop ends its chain (nothing lies there); any other error, or too
/// many places, is an error, so the caller refuses rather than guess.
fn kept_places(entry: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut todo = vec![entry.to_path_buf()];
    let gone = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
    while let Some(mut p) = todo.pop() {
        loop {
            if out.len() >= KEPT_PLACES_MAX {
                return Err(io::Error::other("too many places to resolve"));
            }
            let here = match (p.parent(), p.file_name()) {
                (Some(parent), Some(name)) => match parent.canonicalize() {
                    Ok(d) => d.join(name),
                    Err(e) if gone(&e) => {
                        out.push(p);
                        break;
                    }
                    Err(e) => return Err(e),
                },
                // A path ending in `..` (or `/`): resolve it whole.
                _ => match p.canonicalize() {
                    Ok(d) => d,
                    Err(e) if gone(&e) => break,
                    Err(e) => return Err(e),
                },
            };
            if !seen.insert(here.clone()) {
                break;
            }
            out.push(here.clone());
            let meta = match fs::symlink_metadata(&here) {
                Ok(m) => m,
                Err(e) if gone(&e) => break,
                Err(e) => return Err(e),
            };
            if meta.file_type().is_symlink() {
                let to = fs::read_link(&here)?;
                p = here.parent().unwrap_or(Path::new("/")).join(to);
                continue;
            }
            if meta.is_dir() {
                for e in fs::read_dir(&here)? {
                    todo.push(e?.path());
                }
            }
            break;
        }
    }
    Ok(out)
}

/// The build-target exception (ADR 0001), for a path `real` (canonical
/// `parent`, leaf not followed) strictly inside an allow root under `code`
/// (`~/code`). Anything not named `target` is outside the allowlist, as
/// before.
fn build_target(
    real: &Path,
    parent: &Path,
    meta: &fs::Metadata,
    code: &Path,
) -> Result<PathBuf, Refusal> {
    if real.file_name().is_none_or(|n| n != TARGET_DIR) {
        return Err(Refusal::OutsideAllowlist);
    }
    // The name on disk must be exactly `target`: on a case-insensitive
    // volume `target` would also open a tracked `Target/`.
    let on_disk = fs::read_dir(parent)
        .map_err(|e| Refusal::Unresolvable(e.to_string()))?
        .filter_map(Result::ok)
        .any(|e| e.file_name() == TARGET_DIR);
    if !on_disk {
        return Err(Refusal::NotBuildTarget("no entry named exactly `target`"));
    }
    if let Some(g) = real
        .ancestors()
        .find(|a| a.file_name().is_some_and(|n| n == ".git"))
    {
        return Err(Refusal::ContainsGit(g.to_path_buf()));
    }
    if !meta.is_dir() {
        return Err(Refusal::NotBuildTarget("not a directory"));
    }
    match fs::symlink_metadata(parent.join("Cargo.toml")) {
        Ok(m) if m.is_file() => {}
        _ => return Err(Refusal::NotBuildTarget("no Cargo.toml next to it")),
    }
    if let Some(g) = find_git_below(real).map_err(|e| Refusal::Unresolvable(e.to_string()))? {
        return Err(Refusal::ContainsGit(g));
    }
    // Ask git, from the parent, without looking above ~/code for a repo,
    // ignoring any GIT_* overrides from the environment and the user's
    // global and system config: "ignored" means ignored by the repo itself
    // (its .gitignore files and .git/info/exclude), never by a global
    // excludes file.
    let ceiling = code.parent().unwrap_or(code);
    let git = |args: &[&str]| {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C")
            .arg(parent)
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.excludesFile=/dev/null",
            ])
            .args(args);
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("GIT_") {
                cmd.env_remove(k);
            }
        }
        cmd.env("GIT_CEILING_DIRECTORIES", ceiling)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
    };
    let ignored = git(&["check-ignore", "-q", "--", TARGET_DIR])
        .map_err(|e| Refusal::Unresolvable(format!("git check-ignore: {e}")))?;
    if !ignored.status.success() {
        return Err(Refusal::NotBuildTarget("not ignored by git"));
    }
    let tracked = git(&["ls-files", "-z", "--", ":(icase)target"])
        .map_err(|e| Refusal::Unresolvable(format!("git ls-files: {e}")))?;
    if !tracked.status.success() || !tracked.stdout.is_empty() {
        return Err(Refusal::NotBuildTarget("tracked by git"));
    }
    Ok(real.to_path_buf())
}

/// Remove `name` inside the directory `dir`, recursing through directory
/// fds opened with `O_NOFOLLOW`, so no path is ever re-resolved.
fn remove_at(dir: impl AsFd, name: &CStr, dev: u64, freed: &mut u64) -> io::Result<()> {
    let dir = dir.as_fd();
    if name.to_bytes() == b".git" {
        return Err(io::Error::other("found .git while removing"));
    }
    let st = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let is_dir = FileType::from_raw_mode(st.st_mode as _) == FileType::Directory;
    if is_dir {
        if st.st_dev as u64 != dev {
            return Err(io::Error::other(
                "refusing to cross into another filesystem",
            ));
        }
        let child = rustix::fs::openat(
            dir,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let cst = rustix::fs::fstat(&child)?;
        if cst.st_ino != st.st_ino || cst.st_dev != st.st_dev {
            return Err(io::Error::other("directory changed under us"));
        }
        let mut names = Vec::new();
        for entry in Dir::read_from(&child)? {
            let entry = entry?;
            let n = entry.file_name();
            if n.to_bytes() != b"." && n.to_bytes() != b".." {
                names.push(n.to_owned());
            }
        }
        for n in &names {
            remove_at(&child, n, dev, freed)?;
        }
        rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR)?;
    } else {
        rustix::fs::unlinkat(dir, name, AtFlags::empty())?;
    }
    let blocks = (st.st_blocks as u64).saturating_mul(512);
    // Unlinking one of several hard links frees nothing.
    if is_dir || st.st_nlink as u64 <= 1 {
        *freed = freed.saturating_add(blocks);
    }
    Ok(())
}

/// Bytes freed by unlinking one inode: its allocated blocks (sparse files
/// aren't overcounted), or 0 for a file with other hard links. APFS clones
/// still report their full blocks; the Run log's free-space delta shows the
/// real effect.
pub fn allocated(meta: &fs::Metadata) -> u64 {
    if !meta.is_dir() && meta.nlink() > 1 {
        return 0;
    }
    meta.blocks().saturating_mul(512)
}

fn find_git_below(dir: &Path) -> io::Result<Option<PathBuf>> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if entry.file_name() == ".git" {
            return Ok(Some(p));
        }
        if entry.file_type()?.is_dir() {
            if let Some(g) = find_git_below(&p)? {
                return Ok(Some(g));
            }
        }
    }
    Ok(None)
}

fn tree_size(p: &Path) -> io::Result<u64> {
    let meta = fs::symlink_metadata(p)?;
    let mut total = allocated(&meta);
    if meta.is_dir() {
        for entry in fs::read_dir(p)? {
            total = total.saturating_add(tree_size(&entry?.path())?);
        }
    }
    Ok(total)
}
