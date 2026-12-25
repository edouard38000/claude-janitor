//! Config: TOML at `~/.config/claude-janitor/config.toml`; a missing file
//! means the built-in defaults. Unknown keys are an error, so a typo can't
//! silently fall back to a default.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

/// Bytes in one GB (decimal, as Finder counts).
pub const GB: f64 = 1_000_000_000.0;

/// Bucket names the config may enable.
pub const PACKAGE_CACHES: &str = "package-caches";
pub const SESSION_SCRATCH: &str = "session-scratch";
pub const WORKTREE_TARGETS: &str = "worktree-targets";
pub const MODEL_CACHES: &str = "model-caches";
pub const KNOWN_BUCKETS: &[&str] = &[
    PACKAGE_CACHES,
    SESSION_SCRATCH,
    WORKTREE_TARGETS,
    MODEL_CACHES,
];

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Free-space Floor in GB: at or above it a Run does nothing.
    pub floor_gb: f64,
    /// Per-run cap in GB: a Run stops once it has freed this much.
    pub per_run_cap_gb: f64,
    /// Enabled Buckets, worked through in this order.
    pub buckets: Vec<String>,
    /// Timeout for one bucket command (uv, npm), in seconds.
    pub command_timeout_secs: u64,
    /// pip cache files older than this many days are deleted.
    pub pip_max_age_days: u64,
    /// An open-PR `target/` nothing has built in for this many days is
    /// deleted (a merged or closed PR's goes as soon as it is Idle).
    pub target_max_age_days: u64,
    /// Notify once after this many Runs in a row skipped `uv cache prune`
    /// because the cache was held by something other than idle uvx servers.
    pub uv_alert_after_runs: u32,
    /// Hugging Face revisions and torch checkpoints not read for this many
    /// days are deleted.
    pub model_max_age_days: u64,
    /// Narrow the compiled-in allowlist to these roots (intersection only).
    pub allow_roots: Option<Vec<PathBuf>>,
    /// Extra directories never to delete from (added to the denylist).
    pub extra_deny: Vec<PathBuf>,
    /// Programs the package-caches Bucket runs (name or absolute path;
    /// `install` stores the folders it finds them in for the hourly Runs).
    pub programs: Programs,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Programs {
    pub uv: String,
    pub npm: String,
}

impl Default for Programs {
    fn default() -> Self {
        Programs {
            uv: "uv".into(),
            npm: "npm".into(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            floor_gb: 60.0,
            per_run_cap_gb: 20.0,
            buckets: vec![
                SESSION_SCRATCH.into(),
                PACKAGE_CACHES.into(),
                WORKTREE_TARGETS.into(),
                MODEL_CACHES.into(),
            ],
            command_timeout_secs: 900,
            pip_max_age_days: 30,
            target_max_age_days: 2,
            uv_alert_after_runs: 3,
            model_max_age_days: 30,
            allow_roots: None,
            extra_deny: Vec::new(),
            programs: Programs::default(),
        }
    }
}

fn expand_tilde(p: &Path, home: &Path) -> PathBuf {
    match p.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => p.to_path_buf(),
    }
}

impl Config {
    /// Parse TOML text, expand `~/` against `home`, and validate.
    pub fn from_toml(text: &str, home: &Path) -> Result<Config> {
        let mut c: Config = toml::from_str(text).context("invalid config")?;
        if let Some(roots) = &mut c.allow_roots {
            for r in roots.iter_mut() {
                *r = expand_tilde(r, home);
            }
        }
        for d in c.extra_deny.iter_mut() {
            *d = expand_tilde(d, home);
        }
        c.validate()?;
        Ok(c)
    }

    /// Load `path`; a missing file gives the defaults.
    pub fn load(path: &Path, home: &Path) -> Result<Config> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                Config::from_toml(&text, home).with_context(|| format!("in {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn validate(&self) -> Result<()> {
        if !(self.floor_gb.is_finite() && self.floor_gb >= 0.0) {
            bail!("floor_gb must be a number >= 0");
        }
        if !(self.per_run_cap_gb.is_finite() && self.per_run_cap_gb > 0.0) {
            bail!("per_run_cap_gb must be a number > 0");
        }
        if self.command_timeout_secs == 0 {
            bail!("command_timeout_secs must be > 0");
        }
        if self.pip_max_age_days == 0 {
            bail!("pip_max_age_days must be >= 1");
        }
        if self.target_max_age_days == 0 {
            bail!("target_max_age_days must be >= 1");
        }
        if self.model_max_age_days == 0 {
            bail!("model_max_age_days must be >= 1");
        }
        if self.uv_alert_after_runs == 0 {
            bail!("uv_alert_after_runs must be >= 1");
        }
        for b in &self.buckets {
            if !KNOWN_BUCKETS.contains(&b.as_str()) {
                bail!("unknown bucket {b:?} (known: {KNOWN_BUCKETS:?})");
            }
        }
        for p in self
            .extra_deny
            .iter()
            .chain(self.allow_roots.iter().flatten())
        {
            if !p.is_absolute() {
                bail!("{} must be absolute or start with ~/", p.display());
            }
        }
        Ok(())
    }

    pub fn floor_bytes(&self) -> u64 {
        (self.floor_gb * GB) as u64
    }

    pub fn cap_bytes(&self) -> u64 {
        (self.per_run_cap_gb * GB) as u64
    }

    pub fn bucket_enabled(&self, name: &str) -> bool {
        self.buckets.iter().any(|b| b == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_spec() {
        let c = Config::default();
        assert_eq!(c.floor_bytes(), 60_000_000_000);
        assert_eq!(c.cap_bytes(), 20_000_000_000);
        assert!(c.bucket_enabled(PACKAGE_CACHES));
        assert_eq!(
            c.buckets,
            vec![
                SESSION_SCRATCH,
                PACKAGE_CACHES,
                WORKTREE_TARGETS,
                MODEL_CACHES
            ]
        );
        assert_eq!(c.pip_max_age_days, 30);
        assert_eq!(c.target_max_age_days, 2);
        assert_eq!(c.uv_alert_after_runs, 3);
        assert_eq!(c.model_max_age_days, 30);
        assert_eq!(c.buckets.last().map(String::as_str), Some(MODEL_CACHES));
    }

    #[test]
    fn missing_file_gives_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let c = Config::load(&tmp.path().join("nope.toml"), tmp.path()).unwrap();
        assert_eq!(c, Config::default());
    }

    #[test]
    fn partial_file_overrides_and_expands_tilde() {
        let home = Path::new("/Users/e");
        let c = Config::from_toml(
            "floor_gb = 80\nuv_alert_after_runs = 5\ntarget_max_age_days = 7\nbuckets = [\"package-caches\"]\nextra_deny = [\"~/.cache/uv/keep\"]\n[programs]\nuv = \"/opt/homebrew/bin/uv\"\n",
            home,
        )
        .unwrap();
        assert_eq!(c.floor_bytes(), 80_000_000_000);
        assert_eq!(c.cap_bytes(), 20_000_000_000);
        assert!(!c.bucket_enabled(SESSION_SCRATCH));
        assert_eq!(c.extra_deny, vec![PathBuf::from("/Users/e/.cache/uv/keep")]);
        assert_eq!(c.programs.uv, "/opt/homebrew/bin/uv");
        assert_eq!(c.programs.npm, "npm");
        assert_eq!(c.uv_alert_after_runs, 5);
        assert_eq!(c.target_max_age_days, 7);
    }

    #[test]
    fn unknown_keys_and_bad_values_are_errors() {
        let home = Path::new("/Users/e");
        for bad in [
            "allowlist = [\"/\"]",
            "denylist = []",
            "floor_gb = -1",
            "per_run_cap_gb = 0",
            "uv_alert_after_runs = 0",
            "target_max_age_days = 0",
            "model_max_age_days = 0",
            "buckets = [\"cargo-target\"]",
            "extra_deny = [\"relative/path\"]",
            "[programs]\npip = \"pip\"",
        ] {
            assert!(Config::from_toml(bad, home).is_err(), "accepted: {bad}");
        }
    }
}
