//! `claude-janitor report`: the last N Runs, human-readable, then the
//! can't-free list of the last Unreachable Floor Run.

use std::path::Path;

use crate::command::find_program;
use crate::config::{Config, GB, PACKAGE_CACHES, WORKTREE_TARGETS};
use crate::runlog::RunRecord;
use crate::runner::ABOVE_FLOOR;
use crate::unreachable::{tilde, Notice};

pub(crate) fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / GB)
}

fn opt_gb(b: Option<u64>) -> String {
    b.map_or_else(|| "?".into(), gb)
}

/// One line per Run, oldest first.
pub fn format_report(lines: &[String]) -> String {
    if lines.is_empty() {
        return "No Runs logged yet.\n".into();
    }
    let mut out = String::new();
    for line in lines {
        let r: RunRecord = match serde_json::from_str(line) {
            Ok(r) => r,
            Err(e) => {
                out.push_str(&format!("(unreadable Run log line: {e})\n"));
                continue;
            }
        };
        let freed_verb = if r.dry_run { "would free" } else { "freed" };
        // Dry runs of earlier versions planned nothing above the Floor.
        let planned_above = r.stop_reason == ABOVE_FLOOR && !r.actions.is_empty();
        let when = if planned_above {
            " if below the Floor"
        } else {
            ""
        };
        let per_bucket = if r.freed_by_bucket.is_empty() {
            String::new()
        } else {
            let parts: Vec<String> = r
                .freed_by_bucket
                .iter()
                .map(|(b, n)| format!("{b} {}", gb(*n)))
                .collect();
            format!(" [{}]", parts.join(", "))
        };
        let failed = r
            .actions
            .iter()
            .filter(|a| a.outcome == "failed" || a.outcome == "refused")
            .count();
        let failed = if failed > 0 {
            format!(", {failed} failed/refused")
        } else {
            String::new()
        };
        out.push_str(&format!(
            "{}{}  {}  free {} -> {}  {} {}{when}{}  ({}{})\n",
            r.started_at,
            if r.dry_run { " DRY-RUN" } else { "" },
            r.status,
            opt_gb(r.free_before),
            opt_gb(r.free_after),
            freed_verb,
            gb(r.freed_total),
            per_bucket,
            r.stop_reason,
            failed,
        ));
    }
    out
}

/// What to say below a dry run's list when there is enough free space, so a
/// real Run would delete nothing.
pub fn above_floor_note(rec: &RunRecord) -> Option<String> {
    (rec.dry_run && rec.stop_reason == ABOVE_FLOOR).then(|| {
        format!(
            "A real Run would delete nothing right now: there is enough free space ({}, at or above \
             the Floor of {}). The list shows the most one Run would delete once free space falls \
             below it.",
            opt_gb(rec.free_before),
            gb(rec.floor)
        )
    })
}

/// The programs the enabled Buckets need, and what is lost without each.
pub fn tools(config: &Config) -> Vec<(&str, &'static str)> {
    let mut tools = Vec::new();
    if config.bucket_enabled(PACKAGE_CACHES) {
        tools.push((config.programs.uv.as_str(), "uv's cache is not cleaned"));
        tools.push((config.programs.npm.as_str(), "npm's cache is not cleaned"));
    }
    if config.bucket_enabled(WORKTREE_TARGETS) {
        tools.push((
            "gh",
            "the `target/` folders of merged pull requests are cleaned later, by age only",
        ));
    }
    tools
}

/// The [`tools`] that can't be found on `path`, and what to do about each.
pub fn missing_tools(config: &Config, path: &str) -> String {
    let mut out = String::new();
    for (tool, lost) in tools(config) {
        if find_program(tool, path).is_some() {
            continue;
        }
        let fix = if tool.contains('/') {
            "Correct its path under [programs] in the config.".to_string()
        } else {
            format!(
                "If you use {tool}, run `claude-janitor install` in a terminal where `{tool}` \
                 works: that stores its folder."
            )
        };
        out.push_str(&format!("\n{tool} was not found, so {lost}. {fix}\n"));
    }
    out
}

/// The can't-free list of the last Unreachable Floor Run, largest first.
pub fn format_unreachable(notice: &Notice, home: &Path) -> String {
    let mut out = format!(
        "\nUnreachable Floor on {}: {} free, Floor {}. Largest folders outside every Bucket (never deleted):\n",
        notice.date,
        gb(notice.free),
        gb(notice.floor),
    );
    for d in &notice.dirs {
        out.push_str(&format!("  {:>9}  {}\n", gb(d.bytes), tilde(&d.path, home)));
    }
    if notice.dirs.is_empty() {
        out.push_str("  (none found)\n");
    }
    if let Some(item) = &notice.oversized {
        out.push_str(&format!(
            "  Can't clean {item}. Raise per_run_cap_gb in the config, or delete it by hand.\n"
        ));
    }
    if notice.unreadable > 0 {
        out.push_str(&format!(
            "  ({} folders could not be read and count as empty; the LaunchAgent may need Full Disk Access)\n",
            notice.unreadable
        ));
    }
    if !notice.notified {
        out.push_str("  (no notification was sent)\n");
    }
    if let Some(e) = &notice.error {
        out.push_str(&format!("  ({e})\n"));
    }
    out
}
