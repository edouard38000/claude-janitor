//! `claude-janitor report`: the last N Runs, human-readable.

use crate::config::GB;
use crate::runlog::RunRecord;

fn gb(bytes: u64) -> String {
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
