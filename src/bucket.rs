//! The Bucket trait: a family of regenerable files the Runner can free.
//!
//! A Bucket plans [`Action`]s, oldest and safest first, and applies them one
//! at a time. Path actions must go through the Guard
//! ([`crate::guard::Guard::remove`]); command actions (uv prune, npm verify)
//! are measured by the Runner from the free-space delta.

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
    /// Why the action is eligible (`pr merged`, `no build for 5 d`), shown
    /// in the Run log and the dry-run output.
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Freed,
    Skipped(String),
    Failed(String),
    Refused(String),
}

impl Outcome {
    pub fn label(&self) -> &'static str {
        match self {
            Outcome::Freed => "freed",
            Outcome::Skipped(_) => "skipped",
            Outcome::Failed(_) => "failed",
            Outcome::Refused(_) => "refused",
        }
    }

    pub fn detail(&self) -> Option<String> {
        match self {
            Outcome::Freed => None,
            Outcome::Skipped(d) | Outcome::Failed(d) | Outcome::Refused(d) => Some(d.clone()),
        }
    }
}

/// The result of applying one action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Freed {
    /// Bytes on disk removed by a path action (`None` for commands, which the
    /// Runner measures by free-space delta).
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
