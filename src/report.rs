//! `claude-janitor report`: the last N Runs, human-readable, then the
//! can't-free list of the last Unreachable Floor Run.

use std::path::Path;

use crate::config::GB;
use crate::runlog::RunRecord;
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
            "{}{}  {}  free {} -> {}  {} {}{}  ({}{})\n",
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

/// One line per action of a Run: outcome, size, Bucket, path or command,
/// and why it was eligible. `run --dry-run` prints it.
pub fn format_actions(rec: &RunRecord, home: &Path) -> String {
    let mut out = String::new();
    for a in &rec.actions {
        let what = match (&a.path, &a.command) {
            (Some(p), _) => tilde(p, home),
            (None, Some(c)) => c.clone(),
            (None, None) => a.kind.clone(),
        };
        out.push_str(&format!(
            "  {:<8} {:>9}  {}  {}",
            a.outcome,
            gb(a.bytes),
            a.bucket,
            what
        ));
        if let Some(r) = &a.reason {
            out.push_str(&format!("  ({r})"));
        }
        if let Some(d) = &a.detail {
            out.push_str(&format!("  - {d}"));
        }
        out.push('\n');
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
