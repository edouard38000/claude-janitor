//! The Guard: the safety core every path deletion goes through.
//!
//! A path may be deleted only when, after resolving symlinks in its parent
//! directories, it lies strictly inside one of the allowlisted roots, outside
//! every denylisted directory, does not escape through a symlink, and neither
//! it nor any directory between it and its root holds a `.git` entry.
//!
//! The allowlist and denylist are compiled in ([`Guard::builtin`]); config can
//! only narrow them ([`Guard::narrowed`]). Removal never follows symlinks, and
//! every `fs::remove_*` call of the crate lives in this module.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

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
    #[error("path is in or contains a git working tree ({0})")]
    ContainsGit(PathBuf),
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

/// Package-cache roots under the home dir that may be deleted from.
/// uv: `~/.cache/uv` (uv's default on macOS and Linux); npm: the `_cacache`
/// content store; pip: `~/Library/Caches/pip` (pip's default on macOS).
pub const HOME_ALLOW_ROOTS: &[&str] = &[".cache/uv", ".npm/_cacache", "Library/Caches/pip"];

/// The compiled-in allowlist and denylist, possibly narrowed by config.
///
/// Every entry is kept both as given and canonicalised (when it exists), so
/// that `/tmp` → `/private/tmp`-style symlinks can't slip a path past a check.
#[derive(Debug, Clone)]
pub struct Guard {
    allow: Vec<PathBuf>,
    deny: Vec<PathBuf>,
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

impl Guard {
    /// The compiled-in roots for `home` and the session scratch base
    /// (`/private/tmp` in production) of user `uid`.
    pub fn builtin(home: &Path, scratch_base: &Path, uid: u32) -> Guard {
        let deny: Vec<PathBuf> = DENYLIST
            .iter()
            .flat_map(|d| with_canonical(home.join(d)))
            .collect();
        let mut allow: Vec<PathBuf> = HOME_ALLOW_ROOTS
            .iter()
            .map(|r| home.join(r))
            .chain(std::iter::once(scratch_base.join(format!("claude-{uid}"))))
            .flat_map(with_canonical)
            .collect();
        // A root that resolves into a denylisted dir is dropped entirely.
        allow.retain(|r| lexically_clean(r) && !deny.iter().any(|d| r.starts_with(d)));
        let mut g = Guard { allow, deny };
        g.allow.dedup();
        g
    }

    /// Narrow the Guard. With `allow_roots`, keep only the intersection of the
    /// built-in roots with the given ones (an entry outside every built-in root
    /// is dropped; an empty list leaves nothing deletable). `extra_deny`
    /// entries are added to the denylist. This can never widen the Guard.
    pub fn narrowed(self, allow_roots: Option<&[PathBuf]>, extra_deny: &[PathBuf]) -> Guard {
        let mut deny = self.deny;
        deny.extend(extra_deny.iter().cloned().flat_map(with_canonical));
        let mut allow = match allow_roots {
            None => self.allow,
            Some(wanted) => {
                let mut out = Vec::new();
                for w in wanted.iter().cloned().flat_map(with_canonical) {
                    if !lexically_clean(&w) {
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
        allow.retain(|r| !deny.iter().any(|d| r.starts_with(d)));
        allow.sort();
        allow.dedup();
        Guard { allow, deny }
    }

    /// The effective allowlisted roots.
    pub fn allow_roots(&self) -> &[PathBuf] {
        &self.allow
    }

    fn root_of(&self, p: &Path) -> Option<&Path> {
        self.allow
            .iter()
            .filter(|r| p.starts_with(r))
            .max_by_key(|r| r.components().count())
            .map(PathBuf::as_path)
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
        if let Some(d) = self.denied_by(&real) {
            return Err(Refusal::Denylisted(d.to_path_buf()));
        }
        if real == root {
            return Err(Refusal::AllowRoot);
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
        let mut dir = Some(real.as_path());
        while let Some(d) = dir {
            if d.file_name().is_some_and(|n| n == ".git") {
                return Err(Refusal::ContainsGit(d.to_path_buf()));
            }
            let dot_git = d.join(".git");
            if fs::symlink_metadata(&dot_git).is_ok() {
                return Err(Refusal::ContainsGit(dot_git));
            }
            if d == root {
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
    /// tree), never following symlinks. Returns the bytes on disk freed.
    pub fn remove(&self, path: &Path) -> Result<u64, RemoveError> {
        let real = self.check(path)?;
        let mut freed = 0;
        remove_tree(&real, &mut freed).map_err(|source| RemoveError::Io {
            bytes_freed: freed,
            source,
        })?;
        Ok(freed)
    }
}

/// Bytes allocated on disk for one inode (APFS clones are not overcounted
/// the way logical lengths would be).
pub fn allocated(meta: &fs::Metadata) -> u64 {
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

fn remove_tree(p: &Path, freed: &mut u64) -> io::Result<()> {
    // symlink_metadata: a symlink is removed as a link, never followed.
    let meta = fs::symlink_metadata(p)?;
    if meta.is_dir() {
        for entry in fs::read_dir(p)? {
            remove_tree(&entry?.path(), freed)?;
        }
        fs::remove_dir(p)?;
    } else {
        fs::remove_file(p)?;
    }
    *freed = freed.saturating_add(allocated(&meta));
    Ok(())
}
