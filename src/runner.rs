//! The Runner: one Run end to end.
//!
//! Take the lock (if held: log "skipped: overlapping", exit cleanly), probe
//! free space, and when it is below the Floor work through the Buckets in
//! order, stopping once free space reaches the Floor or the Run has freed the
//! Per-run cap. A command action counts as one unit: if it takes the Run past
//! the cap, no further action runs. A path action that would take the Run past
//! the cap is left to the next Run, and this one ends. Only one bigger than the
//! whole cap, which no Run can take, is skipped, with the reason logged. A
//! failing action is logged and the Run continues. Every Run appends one record
//! to the Run log.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::SystemTime;

use anyhow::{Context, Result};
use chrono::{DateTime, Local, SecondsFormat};

use crate::bucket::{ActionKind, Bucket, Ctx, Outcome};
use crate::clock::Clock;
use crate::command::CommandRunner;
use crate::config::Config;
use crate::disk::DiskProbe;
use crate::guard::Guard;
use crate::in_use::InUseCheck;
use crate::lock::RunLock;
use crate::report::gb;
use crate::runlog::{
    ActionRecord, RunLog, RunRecord, STATUS_COMPLETED, STATUS_FAILED, STATUS_OVERLAPPING,
};

pub const ABOVE_FLOOR: &str = "above floor";
pub const FLOOR_REACHED: &str = "floor reached";
pub const CAP_REACHED: &str = "cap reached";
pub const EXHAUSTED: &str = "nothing left to clean";
pub const ONLY_OVERSIZED: &str = "only items bigger than the cap left";
pub const OVERLAPPING: &str = "another Run holds the lock";

/// In an action's `detail` when its bytes are the change in free space around
/// it: what other programs wrote or deleted meanwhile is in that figure too.
pub const BY_FREE_SPACE: &str = "counted as the change in free space";

/// In an action's `detail` when no Run can take it, because it or a file it
/// links to is bigger than the whole Per-run cap.
pub const OVER_CAP: &str = "is bigger than the whole";

pub struct Runner<'a> {
    pub config: &'a Config,
    pub probe: &'a dyn DiskProbe,
    pub clock: &'a dyn Clock,
    pub guard: &'a Guard,
    pub commands: &'a dyn CommandRunner,
    /// Handed to every Bucket through the Run context.
    pub in_use: &'a InUseCheck<'a>,
    pub buckets: Vec<Box<dyn Bucket + 'a>>,
    pub log: &'a RunLog,
    pub lock_path: PathBuf,
}

/// The end-of-Run hook's test: whether `rec` is an Unreachable Floor Run, a
/// real (not dry) completed Run that ended below the Floor with nothing left
/// it is allowed to clean. [`crate::unreachable::notice_after_run`] acts on it.
pub fn floor_unreachable(rec: &RunRecord) -> bool {
    !rec.dry_run
        && rec.status == STATUS_COMPLETED
        && [EXHAUSTED, ONLY_OVERSIZED].contains(&rec.stop_reason.as_str())
        && rec.free_after.is_some_and(|f| f < rec.floor)
}

fn stamp(t: SystemTime) -> String {
    DateTime::<Local>::from(t).to_rfc3339_opts(SecondsFormat::Secs, false)
}

fn signed_delta(before: u64, after: u64) -> i64 {
    (after as i128 - before as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

impl Runner<'_> {
    /// Do one Run, append it to the Run log, and return it. At or above the
    /// Floor a real Run does nothing; a dry run still plans, up to the cap, to
    /// show what one Run could free.
    pub fn run(&self, dry_run: bool) -> Result<RunRecord> {
        let started = self.clock.now();
        let mut rec = RunRecord {
            started_at: stamp(started),
            finished_at: String::new(),
            dry_run,
            status: STATUS_COMPLETED.into(),
            stop_reason: String::new(),
            floor: self.config.floor_bytes(),
            cap: self.config.cap_bytes(),
            free_before: None,
            free_after: None,
            freed_total: 0,
            freed_by_bucket: BTreeMap::new(),
            actions: Vec::new(),
        };

        let lock = RunLock::try_acquire(&self.lock_path)
            .with_context(|| format!("opening lock {}", self.lock_path.display()))?;
        if lock.is_none() {
            rec.status = STATUS_OVERLAPPING.into();
            rec.stop_reason = OVERLAPPING.into();
            return self.finish(rec);
        }

        match self.probe.free_bytes() {
            Ok(free) => {
                rec.free_before = Some(free);
                let above = free >= rec.floor;
                if dry_run || !above {
                    self.clean(&mut rec, free, dry_run);
                }
                if above {
                    rec.stop_reason = ABOVE_FLOOR.into();
                    rec.free_after = Some(free);
                }
            }
            Err(e) => {
                rec.status = STATUS_FAILED.into();
                rec.stop_reason = format!("disk probe failed: {e}");
            }
        }
        let rec = self.finish(rec);
        drop(lock);
        rec
    }

    fn finish(&self, mut rec: RunRecord) -> Result<RunRecord> {
        rec.finished_at = stamp(self.clock.now());
        self.log
            .append(&rec)
            .with_context(|| format!("writing Run log {}", self.log.path().display()))?;
        Ok(rec)
    }

    fn clean(&self, rec: &mut RunRecord, free_before: u64, dry_run: bool) {
        let floor = match self.config.floor_bytes() {
            // Above the Floor, a dry run plans on to the cap.
            floor if dry_run && free_before >= floor => u64::MAX,
            floor => floor,
        };
        let cap = self.config.cap_bytes();
        let mut free = free_before;
        let ctx = Ctx {
            config: self.config,
            guard: self.guard,
            commands: self.commands,
            in_use: self.in_use,
            now: self.clock.now(),
        };
        let mut stop = None;
        // Whether a path action was skipped because no Run can ever take it.
        let mut oversized = false;
        'buckets: for bucket in &self.buckets {
            let name = bucket.name().to_string();
            let plan = match bucket.plan(&ctx) {
                Ok(p) => p,
                Err(e) => {
                    rec.actions.push(ActionRecord {
                        bucket: name,
                        kind: "plan".into(),
                        command: None,
                        path: None,
                        bytes: 0,
                        free_delta: None,
                        outcome: "failed".into(),
                        detail: Some(format!("{e:#}")),
                        reason: None,
                    });
                    continue;
                }
            };
            for action in plan {
                if free >= floor {
                    stop = Some(FLOOR_REACHED);
                    break 'buckets;
                }
                if rec.freed_total >= cap {
                    stop = Some(CAP_REACHED);
                    break 'buckets;
                }
                let (kind, command, path) = match &action.kind {
                    ActionKind::Command(spec) => ("command", Some(spec.display()), None),
                    ActionKind::Path(p) => ("path", None, Some(p.clone())),
                };
                let mut ar = ActionRecord {
                    bucket: name.clone(),
                    kind: kind.into(),
                    command,
                    path,
                    bytes: 0,
                    free_delta: None,
                    outcome: String::new(),
                    detail: None,
                    reason: action.reason.clone(),
                };
                if let (ActionKind::Path(_), Some(est)) = (&action.kind, action.estimate) {
                    if est > cap {
                        oversized = true;
                        ar.outcome = "skipped".into();
                        ar.detail = Some(format!("{} {OVER_CAP} {} cap", gb(est), gb(cap)));
                        rec.actions.push(ar);
                        continue;
                    }
                    if rec.freed_total.saturating_add(est) > cap {
                        // It fits the next Run. Going on would first take what
                        // costs more to get back, or run a command, whose size
                        // nobody knows before.
                        stop = Some(CAP_REACHED);
                        break 'buckets;
                    }
                }

                if dry_run {
                    // Nothing is applied: the plan is logged with path
                    // estimates, and free space is projected from them.
                    let est = action.estimate.unwrap_or(0);
                    let refusal = match &action.kind {
                        ActionKind::Path(p) => self.guard.check(p).err(),
                        ActionKind::Command(_) => None,
                    };
                    if let Some(r) = refusal {
                        // Show what the real Run would refuse as refused.
                        ar.outcome = "refused".into();
                        ar.detail = Some(r.to_string());
                    } else {
                        ar.bytes = est;
                        ar.outcome = "dry-run".into();
                        if action.estimate.is_none() {
                            ar.detail = Some("size unknown until run".into());
                        }
                        free = free.saturating_add(est);
                    }
                } else {
                    let before = self.probe.free_bytes().unwrap_or(free);
                    let result = bucket.apply(&action, &ctx);
                    let after = self.probe.free_bytes().unwrap_or(before);
                    ar.bytes = match (result.bytes, &action.kind, &result.outcome) {
                        (Some(bytes), ..) => bytes,
                        // A skipped command freed nothing, whatever free
                        // space did meanwhile.
                        (None, ActionKind::Command(_), Outcome::Skipped(_))
                        | (None, ActionKind::Path(_), _) => 0,
                        // Any other outcome counts: a command killed at its
                        // timeout may still have freed a lot.
                        (None, ActionKind::Command(_), _) => after.saturating_sub(before),
                    };
                    ar.free_delta = Some(signed_delta(before, after));
                    ar.outcome = result.outcome.label().into();
                    ar.detail = result.outcome.detail();
                    if result.bytes.is_none() && ar.bytes > 0 {
                        let detail = ar.detail.take().map_or(String::new(), |d| d + "; ");
                        ar.detail = Some(detail + BY_FREE_SPACE);
                    }
                    free = after;
                }
                rec.freed_total = rec.freed_total.saturating_add(ar.bytes);
                *rec.freed_by_bucket.entry(name.clone()).or_default() += ar.bytes;
                let is_command = matches!(action.kind, ActionKind::Command(_));
                rec.actions.push(ar);
                if is_command && rec.freed_total >= cap {
                    // A command overshooting the cap ends the Run.
                    stop = Some(CAP_REACHED);
                    break 'buckets;
                }
            }
        }
        rec.stop_reason = match stop {
            Some(s) => s.into(),
            None if free >= floor => FLOOR_REACHED.into(),
            None if oversized => ONLY_OVERSIZED.into(),
            None => EXHAUSTED.into(),
        };
        rec.free_after = Some(if dry_run {
            free
        } else {
            self.probe.free_bytes().unwrap_or(free)
        });
    }
}
