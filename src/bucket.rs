//! The Bucket trait: a family of regenerable files the Runner can free.
//!
//! A Bucket plans [`Action`]s, oldest and safest first, and applies them one
//! at a time. Path actions must go through the Guard
//! ([`crate::guard::Guard::remove`]); a command action the Bucket can't
//! measure itself (uv prune) is measured by the Runner from the free-space
//! delta.

use std::path::PathBuf;
use std::time::SystemTime;

use crate::command::{CommandRunner, CommandSpec};
use crate::config::Config;
use crate::guard::Guard;
use crate::in_use::InUseCheck;

/// What the Runner hands a Bucket.
pub struct Ctx<'a> {
    pub config: &'a Config,
    pub guard: &'a Guard,
    pub commands: &'a dyn CommandRunner,
    /// The shared In-use check; every Bucket asks it before each deletion.
    pub in_use: &'a InUseCheck<'a>,
    pub now: SystemTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionKind {
    /// Run a command; one unit for the cap (it may overshoot it).
    Command(CommandSpec),
    /// Delete a path through the Guard.
    Path(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub bucket: String,
    pub kind: ActionKind,
    /// Size on disk for a path action, when known at plan time.
    pub estimate: Option<u64>,
    /// Why it is eligible (e.g. `not read for 41 d (atime)`), for the Run log.
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Freed,
    /// Freed by going past another program's lock: how, and whose.
    Forced(String),
    Skipped(String),
    Failed(String),
    Refused(String),
}

impl Outcome {
    pub fn label(&self) -> &'static str {
        match self {
            Outcome::Freed | Outcome::Forced(_) => "freed",
            Outcome::Skipped(_) => "skipped",
            Outcome::Failed(_) => "failed",
            Outcome::Refused(_) => "refused",
        }
    }

    pub fn detail(&self) -> Option<String> {
        match self {
            Outcome::Freed => None,
            Outcome::Forced(d) | Outcome::Skipped(d) | Outcome::Failed(d) | Outcome::Refused(d) => {
                Some(d.clone())
            }
        }
    }
}

/// The result of applying one action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Freed {
    /// Bytes on disk removed. `None` for a command the Bucket can't measure:
    /// the Runner then takes the free-space delta, or 0 if it was skipped.
    pub bytes: Option<u64>,
    pub outcome: Outcome,
}

pub trait Bucket {
    /// The config name of the Bucket, e.g. `package-caches`.
    fn name(&self) -> &'static str;
    /// Plan this Run's actions, in the order they should be applied.
    fn plan(&self, ctx: &Ctx) -> anyhow::Result<Vec<Action>>;
    /// Apply one planned action. Failures are reported, never panicked.
    fn apply(&self, action: &Action, ctx: &Ctx) -> Freed;
}
