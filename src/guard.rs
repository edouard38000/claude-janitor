//! The Guard: the safety core every path deletion goes through.
//!
//! Stub: the table tests in `tests/guard.rs` are written first and fail.

use std::path::{Path, PathBuf};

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

/// The compiled-in allowlist and denylist, possibly narrowed by config.
#[derive(Debug, Clone)]
pub struct Guard {
    allow: Vec<PathBuf>,
    deny: Vec<PathBuf>,
}

impl Guard {
    /// The compiled-in roots for `home` and the session scratch base
    /// (`/private/tmp` in production) of user `uid`.
    pub fn builtin(_home: &Path, _scratch_base: &Path, _uid: u32) -> Guard {
        Guard {
            allow: Vec::new(),
            deny: Vec::new(),
        }
    }

    /// Narrow the Guard: keep only allow roots inside `allow_roots` (when
    /// given) and add `extra_deny` entries. Never widens.
    pub fn narrowed(self, _allow_roots: Option<&[PathBuf]>, _extra_deny: &[PathBuf]) -> Guard {
        self
    }

    pub fn allow_roots(&self) -> &[PathBuf] {
        &self.allow
    }

    /// Check `path`; on success return its resolved real path.
    pub fn check(&self, path: &Path) -> Result<PathBuf, Refusal> {
        Ok(path.to_path_buf())
    }
}
