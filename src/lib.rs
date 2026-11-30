//! claude-janitor: frees disk space taken by regenerable files Claude sessions
//! leave behind, under a free-space Floor and a Per-run cap.
//!
//! Platform calls sit behind traits ([`disk::DiskProbe`],
//! [`command::CommandRunner`], [`clock::Clock`]) so the [`runner::Runner`] is
//! tested with fakes and temp-dir fixtures.

pub mod bucket;
pub mod clock;
pub mod command;
pub mod config;
pub mod disk;
pub mod guard;
pub mod in_use;
pub mod launchd;
pub mod lock;
pub mod model_caches;
pub mod notify;
pub mod package_caches;
pub mod report;
pub mod runlog;
pub mod runner;
pub mod session_scratch;
pub mod unreachable;
pub mod worktree_targets;
