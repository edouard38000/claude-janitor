//! The Notifier: a macOS notification when a real Run freed more than
//! [`NOTIFY_ABOVE`] bytes. A notifier failure never fails the Run.

use std::io;
use std::time::Duration;

use crate::command::{CommandRunner, CommandSpec, SystemRunner};
use crate::config::GB;
use crate::runlog::RunRecord;

/// Notify only when a Run freed more than this (0.5 GB).
pub const NOTIFY_ABOVE: u64 = 500_000_000;
pub const TITLE: &str = "claude-janitor";

pub trait Notifier {
    fn notify(&self, title: &str, message: &str) -> io::Result<()>;
}

/// `osascript -e 'display notification "…" with title "…"'`.
pub struct Osascript;

/// An AppleScript string literal.
fn applescript_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

impl Notifier for Osascript {
    fn notify(&self, title: &str, message: &str) -> io::Result<()> {
        let script = format!(
            "display notification {} with title {}",
            applescript_str(message),
            applescript_str(title)
        );
        let out = SystemRunner.run(&CommandSpec {
            program: "/usr/bin/osascript".into(),
            args: vec!["-e".into(), script],
            timeout: Duration::from_secs(30),
            abort_on_stderr: vec![],
        })?;
        if out.status == Some(0) && !out.timed_out {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "osascript failed ({:?}): {}",
                out.status,
                out.stderr.trim()
            )))
        }
    }
}

/// The message for a Run, if it deserves a notification: not a dry run, and
/// freed more than [`NOTIFY_ABOVE`].
pub fn message_for(rec: &RunRecord) -> Option<String> {
    if rec.dry_run || rec.freed_total <= NOTIFY_ABOVE {
        return None;
    }
    let free = rec
        .free_after
        .map_or_else(|| "?".to_string(), |b| format!("{:.1}", b as f64 / GB));
    Some(format!(
        "🧹 freed {:.1} GB (now {free} GB free)",
        rec.freed_total as f64 / GB
    ))
}

/// Notify about `rec` if it deserves it. Returns the message shown, or the
/// notifier's error; the caller only reports the error.
pub fn notify_run(rec: &RunRecord, notifier: &dyn Notifier) -> io::Result<Option<String>> {
    match message_for(rec) {
        None => Ok(None),
        Some(msg) => notifier.notify(TITLE, &msg).map(|()| Some(msg)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applescript_strings_are_escaped() {
        assert_eq!(applescript_str(r#"a "b" \c"#), r#""a \"b\" \\c""#);
    }
}
