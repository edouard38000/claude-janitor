//! The Package caches Bucket: `uv cache prune` (never `uv cache clean`),
//! `npm cache verify` (garbage-collects unreferenced content), and pip cache
//! files older than `pip_max_age_days`, deleted one by one through the Guard.
//! npm is measured on its own cache folder, before and after. uv's cache can
//! hold hundreds of thousands of files, too many to measure twice, so the
//! Runner takes the change in free space.
//!
//! The uv fallback: when `uv cache prune` reports the cache in use, the lock
//! holders are looked up (`lsof -t` on the cache lock, then `ps`). If every
//! holder was started by `uvx` and has been up more than [`UVX_MIN_AGE`],
//! `uv cache prune --force` runs; otherwise (a real uv install or sync, an
//! unknown process, or a failed lookup) the prune is skipped as before. After
//! `uv_alert_after_runs` such skipped Runs in a row, one notification names
//! the holders; a successful prune resets the count.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::bucket::{Action, ActionKind, Bucket, Ctx, Freed, Outcome};
use crate::command::{CmdOutput, CommandSpec};
use crate::config::PACKAGE_CACHES;
use crate::guard::{allocated, RemoveError};
use crate::notify::{Notifier, TITLE};

/// What uv prints when another uv process holds the cache, before it waits.
/// Matched loosely: uv 0.13 says "Cache is currently in-use, waiting for other
/// uv processes to finish (use `--force` to override)".
pub const UV_IN_USE: &[&str] = &["in-use", "in use", "waiting for other uv"];

/// A uvx-started lock holder must have been up longer than this before the
/// fallback forces the prune past it.
pub const UVX_MIN_AGE: Duration = Duration::from_secs(10 * 60);

/// macOS paths, as the session-scratch Bucket uses (launchd's PATH is minimal).
pub const LSOF: &str = "/usr/sbin/lsof";
pub const PS: &str = "/bin/ps";

/// The lock had no live holder by the time it was looked up.
const NO_HOLDER: &str = "no live lock holder found";

pub struct PackageCaches {
    /// pip's cache dir (`~/Library/Caches/pip` on macOS).
    pub pip_dir: PathBuf,
    /// The uv fallback; `None` keeps the plain skip on "cache in use".
    pub uv_fallback: Option<UvFallback>,
}

/// What the uv fallback needs beyond the Run context.
pub struct UvFallback {
    /// uv's cache lock file (`~/.cache/uv/.lock`).
    pub lock: PathBuf,
    /// Where the count of skipped Runs in a row is kept between Runs.
    pub state: PathBuf,
    pub notifier: Box<dyn Notifier>,
}

/// One process holding uv's cache lock, as `ps` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    pub uptime: Duration,
    pub command: String,
    /// It, or a process it descends from, is `uvx` (or `uv tool run`).
    pub uvx_started: bool,
    /// It is a uv process itself, not started as `uvx` (an install or sync).
    pub real_uv: bool,
}

impl Holder {
    fn idle_uvx(&self) -> bool {
        self.uvx_started && !self.real_uv && self.uptime > UVX_MIN_AGE
    }

    fn describe(&self) -> String {
        let mut c: String = self.command.chars().take(80).collect();
        if c.len() < self.command.len() {
            c.push('…');
        }
        format!("pid {} up {}m: {c}", self.pid, self.uptime.as_secs() / 60)
    }
}

/// Kept between Runs in the fallback's state file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UvSkipState {
    /// Runs in a row whose uv prune was skipped because the cache was in use.
    pub skipped_runs: u32,
    /// The notification for this streak has been sent.
    pub alerted: bool,
}

impl UvSkipState {
    /// A missing or unreadable file starts a fresh count.
    pub fn load(path: &Path) -> UvSkipState {
        fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(path, serde_json::to_string(self)?)
    }
}

impl PackageCaches {
    pub fn new(pip_dir: impl Into<PathBuf>) -> PackageCaches {
        PackageCaches {
            pip_dir: pip_dir.into(),
            uv_fallback: None,
        }
    }

    /// Turn on the uv fallback.
    pub fn with_uv_fallback(mut self, fallback: UvFallback) -> PackageCaches {
        self.uv_fallback = Some(fallback);
        self
    }

    fn command(&self, ctx: &Ctx, program: &str, args: &[&str], abort: &[&str]) -> Action {
        Action {
            bucket: PACKAGE_CACHES.into(),
            kind: ActionKind::Command(CommandSpec {
                program: program.into(),
                args: args.iter().map(|a| a.to_string()).collect(),
                timeout: Duration::from_secs(ctx.config.command_timeout_secs),
                abort_on_stderr: abort.iter().map(|a| a.to_string()).collect(),
            }),
            estimate: None,
            reason: None,
        }
    }

    /// pip cache files older than the cut-off, oldest first. Entries that
    /// can't be read (vanished mid-walk, no permission) are skipped, so one
    /// bad entry never cancels the uv and npm actions.
    fn old_pip_files(&self, ctx: &Ctx) -> Vec<(std::time::SystemTime, PathBuf, u64)> {
        let secs = ctx.config.pip_max_age_days.saturating_mul(24 * 3600);
        let cutoff = ctx
            .now
            .checked_sub(Duration::from_secs(secs))
            .unwrap_or(std::time::UNIX_EPOCH);
        let mut found = Vec::new();
        if fs::symlink_metadata(&self.pip_dir).is_ok_and(|m| m.is_dir()) {
            walk(&self.pip_dir, cutoff, &mut found);
        }
        found.sort();
        found
    }
}

fn walk(
    dir: &Path,
    cutoff: std::time::SystemTime,
    found: &mut Vec<(std::time::SystemTime, PathBuf, u64)>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        // DirEntry::metadata doesn't follow symlinks.
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let p = entry.path();
        if meta.is_dir() {
            walk(&p, cutoff, found);
        } else if meta.is_file() {
            if let Ok(mtime) = meta.modified() {
                if mtime < cutoff {
                    found.push((mtime, p, allocated(&meta)));
                }
            }
        }
    }
}

fn tail(s: &str) -> String {
    let t = s.trim();
    let start = t.char_indices().rev().nth(300).map(|(i, _)| i).unwrap_or(0);
    t[start..].to_string()
}

/// `[[dd-]hh:]mm:ss`, as `ps -o etime` prints it on macOS and Linux.
/// `None` for anything else, including fields too large to add up in a `u64`
/// of seconds: a garbled `ps` line is skipped, never given a wrapped age.
pub fn parse_etime(s: &str) -> Option<Duration> {
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0, s),
    };
    let parts: Vec<u64> = rest
        .split(':')
        .map(|p| p.parse::<u64>().ok())
        .collect::<Option<_>>()?;
    let (h, m, sec) = match parts.as_slice() {
        [m, s] => (0, *m, *s),
        [h, m, s] => (*h, *m, *s),
        _ => return None,
    };
    let hours = days.checked_mul(24)?.checked_add(h)?;
    let minutes = hours.checked_mul(60)?.checked_add(m)?;
    let secs = minutes.checked_mul(60)?.checked_add(sec)?;
    Some(Duration::from_secs(secs))
}

fn program_name(command: &str) -> &str {
    let first = command.split_whitespace().next().unwrap_or("");
    first.rsplit('/').next().unwrap_or(first)
}

/// `uvx …`, `uv tool uvx …` (what `uvx` runs) or `uv tool run …`.
fn is_uvx_command(command: &str) -> bool {
    let mut words = command.split_whitespace();
    let prog = program_name(command);
    if prog == "uvx" {
        return true;
    }
    words.next();
    // uv's global flags (`uv --quiet tool run x`) may come before `tool`.
    let mut words = words.skip_while(|w| w.starts_with('-'));
    prog == "uv" && words.next() == Some("tool") && matches!(words.next(), Some("uvx" | "run"))
}

/// One `ps -axww -o pid=,ppid=,etime=,command=` row.
struct PsRow {
    ppid: u32,
    uptime: Duration,
    command: String,
}

/// The readable rows by pid, and the pids whose row is there but unreadable
/// (a bad ppid or etime): the caller must not take such a pid as exited.
fn parse_ps(stdout: &str) -> (HashMap<u32, PsRow>, HashSet<u32>) {
    let mut rows = HashMap::new();
    let mut unreadable = HashSet::new();
    for line in stdout.lines() {
        let mut it = line.split_whitespace();
        let Some(Ok(pid)) = it.next().map(str::parse::<u32>) else {
            continue;
        };
        let (Some(Ok(ppid)), Some(Some(uptime))) =
            (it.next().map(str::parse), it.next().map(parse_etime))
        else {
            unreadable.insert(pid);
            continue;
        };
        rows.insert(
            pid,
            PsRow {
                ppid,
                uptime,
                command: it.collect::<Vec<_>>().join(" "),
            },
        );
    }
    (rows, unreadable)
}

/// Classify the holders `pids` against the process table `ps`.
fn holders_from(pids: &[u32], ps: &HashMap<u32, PsRow>) -> Vec<Holder> {
    pids.iter()
        .filter_map(|&pid| {
            let row = ps.get(&pid)?;
            let prog = program_name(&row.command);
            let own_uvx = is_uvx_command(&row.command);
            let real_uv = (prog == "uv" || prog == "uvx") && !own_uvx;
            let mut uvx_started = own_uvx;
            let mut cur = row.ppid;
            // Bounded walk up the parents, in case of a cycle in a bad table.
            for _ in 0..64 {
                if uvx_started || cur <= 1 {
                    break;
                }
                let Some(parent) = ps.get(&cur) else { break };
                uvx_started = is_uvx_command(&parent.command);
                cur = parent.ppid;
            }
            Some(Holder {
                pid,
                uptime: row.uptime,
                command: row.command.clone(),
                uvx_started,
                real_uv,
            })
        })
        .collect()
}

fn describe_all(holders: &[Holder]) -> String {
    holders
        .iter()
        .map(Holder::describe)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Run a quick lookup (lsof, ps, npm's config), a minute at most.
fn look_up(ctx: &Ctx, program: &str, args: &[&str]) -> std::io::Result<CmdOutput> {
    ctx.commands.run(&CommandSpec {
        program: program.into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        timeout: Duration::from_secs(60),
        abort_on_stderr: Vec::new(),
    })
}

/// The folder `npm cache verify` cleans, as npm itself names it.
fn npm_cache(ctx: &Ctx) -> Option<PathBuf> {
    let out = look_up(ctx, &ctx.config.programs.npm, &["config", "get", "cache"]).ok()?;
    let dir = Path::new(out.stdout.trim());
    (out.status == Some(0) && dir.is_absolute()).then(|| dir.join("_cacache"))
}

/// Size on disk of everything below `dir`, never following symlinks. `None`
/// when any of it can't be read: a partial size would make a wrong difference.
fn size_below(dir: &Path) -> Option<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        // DirEntry::metadata doesn't follow symlinks.
        let meta = entry.metadata().ok()?;
        total = total.saturating_add(allocated(&meta));
        if meta.is_dir() {
            total = total.saturating_add(size_below(&entry.path())?);
        }
    }
    Some(total)
}

fn command_outcome(spec: &CommandSpec, result: std::io::Result<CmdOutput>) -> Outcome {
    match result {
        Err(e) => Outcome::Failed(format!("could not start {}: {e}", spec.program)),
        Ok(out) if out.aborted_on.is_some() => {
            Outcome::Skipped("cache in use by another process".into())
        }
        Ok(out) if out.timed_out => Outcome::Failed(format!(
            "timed out after {}s: {}",
            spec.timeout.as_secs(),
            tail(&out.stderr)
        )),
        Ok(out) if out.status == Some(0) => Outcome::Freed,
        Ok(out) => Outcome::Failed(format!(
            "exit {}: {}",
            out.status
                .map_or_else(|| "by signal".to_string(), |c| c.to_string()),
            tail(&out.stderr)
        )),
    }
}

impl PackageCaches {
    fn is_uv_prune(&self, spec: &CommandSpec, ctx: &Ctx) -> bool {
        spec.program == ctx.config.programs.uv && spec.args == ["cache", "prune"]
    }

    /// The processes holding uv's cache lock. `Err` when the lookup failed or
    /// found no live holder: the caller then skips, never forces.
    fn lock_holders(&self, fb: &UvFallback, ctx: &Ctx) -> Result<Vec<Holder>, String> {
        let lsof = look_up(ctx, LSOF, &["-t", &fb.lock.display().to_string()])
            .map_err(|e| format!("lsof failed: {e}"))?;
        if lsof.timed_out {
            return Err("lsof timed out".into());
        }
        let pids: Vec<u32> = lsof
            .stdout
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect();
        if pids.is_empty() {
            // lsof exits 1 with no output when nothing has the file open.
            return Err(NO_HOLDER.into());
        }
        let ps = look_up(ctx, PS, &["-axww", "-o", "pid=,ppid=,etime=,command="])
            .map_err(|e| format!("ps failed: {e}"))?;
        if ps.status != Some(0) {
            return Err(format!("ps failed: {}", tail(&ps.stderr)));
        }
        let (table, unreadable) = parse_ps(&ps.stdout);
        // A holder whose row we can't read is a failed probe, not an exited
        // process: dropping it could force the prune past a live uv.
        if let Some(pid) = pids.iter().find(|p| unreadable.contains(p)) {
            return Err(format!("ps row for lock holder {pid} unreadable"));
        }
        let holders = holders_from(&pids, &table);
        if holders.is_empty() {
            return Err(NO_HOLDER.into());
        }
        Ok(holders)
    }

    /// uv said the cache is in use: force the prune past idle uvx servers, or
    /// skip and count the skip.
    fn uv_in_use(&self, spec: &CommandSpec, fb: &UvFallback, ctx: &Ctx) -> Outcome {
        let holders = self.lock_holders(fb, ctx);
        if holders.as_ref().err().map(String::as_str) == Some(NO_HOLDER) {
            // The holder has just let go: try the plain prune once more.
            match command_outcome(spec, ctx.commands.run(spec)) {
                Outcome::Freed => {
                    self.record_success(fb);
                    return Outcome::Freed;
                }
                // It ran, and may have freed a lot before it was killed: not
                // a skip, which counts nothing toward the cap.
                failed @ Outcome::Failed(_) => {
                    self.record_skip(fb, ctx, &[]);
                    return failed;
                }
                _ => {}
            }
        }
        if let Ok(hs) = &holders {
            if hs.iter().all(Holder::idle_uvx) {
                let mut forced = spec.clone();
                forced.args.push("--force".into());
                forced.abort_on_stderr.clear();
                // The log keeps the planned command, so say here what ran.
                let past = format!("forced past idle uvx holders ({})", describe_all(hs));
                let outcome = match command_outcome(&forced, ctx.commands.run(&forced)) {
                    Outcome::Freed => {
                        Outcome::Forced(format!("{past} with `{}`", forced.display()))
                    }
                    Outcome::Failed(d) => Outcome::Failed(format!("{past}: {d}")),
                    o => o,
                };
                // A failed force pruned nothing: it counts toward the alert.
                if matches!(outcome, Outcome::Forced(_)) {
                    self.record_success(fb);
                } else {
                    self.record_skip(fb, ctx, hs);
                }
                return outcome;
            }
        }
        let why = match &holders {
            Ok(hs) => format!("held by {}", describe_all(hs)),
            Err(e) => e.clone(),
        };
        self.record_skip(fb, ctx, &holders.unwrap_or_default());
        Outcome::Skipped(format!(
            "cache in use by another process, not forced: {why}"
        ))
    }

    fn record_success(&self, fb: &UvFallback) {
        let mut st = UvSkipState::load(&fb.state);
        if st != UvSkipState::default() {
            st = UvSkipState::default();
            if let Err(e) = st.save(&fb.state) {
                eprintln!("claude-janitor: writing {}: {e}", fb.state.display());
            }
        }
    }

    fn record_skip(&self, fb: &UvFallback, ctx: &Ctx, holders: &[Holder]) {
        let mut st = UvSkipState::load(&fb.state);
        st.skipped_runs = st.skipped_runs.saturating_add(1);
        if !st.alerted && st.skipped_runs >= ctx.config.uv_alert_after_runs {
            let who = if holders.is_empty() {
                "unknown holders".to_string()
            } else {
                describe_all(holders)
            };
            let msg = format!(
                "uv cache prune skipped {} Runs in a row; lock held by {who}",
                st.skipped_runs
            );
            match fb.notifier.notify(TITLE, &msg) {
                Ok(()) => st.alerted = true,
                Err(e) => eprintln!("claude-janitor: notification failed: {e}"),
            }
        }
        if let Err(e) = st.save(&fb.state) {
            eprintln!("claude-janitor: writing {}: {e}", fb.state.display());
        }
    }
}

impl Bucket for PackageCaches {
    fn name(&self) -> &'static str {
        PACKAGE_CACHES
    }

    fn plan(&self, ctx: &Ctx) -> anyhow::Result<Vec<Action>> {
        let p = &ctx.config.programs;
        let mut actions = vec![
            self.command(ctx, &p.uv, &["cache", "prune"], UV_IN_USE),
            self.command(ctx, &p.npm, &["cache", "verify"], &[]),
        ];
        actions.extend(
            self.old_pip_files(ctx)
                .into_iter()
                .map(|(_, path, size)| Action {
                    bucket: PACKAGE_CACHES.into(),
                    kind: ActionKind::Path(path),
                    estimate: Some(size),
                    reason: None,
                }),
        );
        Ok(actions)
    }

    fn apply(&self, action: &Action, ctx: &Ctx) -> Freed {
        match &action.kind {
            ActionKind::Command(spec) => {
                debug_assert!(!spec.args.iter().any(|a| a == "--force" || a == "clean"));
                // Cheap next to `npm cache verify`, which reads every file.
                let npm = (spec.program == ctx.config.programs.npm)
                    .then(|| npm_cache(ctx))
                    .flatten();
                let npm_size = || npm.as_deref().and_then(size_below);
                let before = npm_size();
                let outcome = command_outcome(spec, ctx.commands.run(spec));
                let outcome = match (&self.uv_fallback, outcome) {
                    (Some(fb), Outcome::Skipped(_)) if self.is_uv_prune(spec, ctx) => {
                        self.uv_in_use(spec, fb, ctx)
                    }
                    (Some(fb), Outcome::Freed) if self.is_uv_prune(spec, ctx) => {
                        self.record_success(fb);
                        Outcome::Freed
                    }
                    (_, o) => o,
                };
                Freed {
                    bytes: before
                        .zip(npm_size())
                        .map(|(before, after)| before.saturating_sub(after)),
                    outcome,
                }
            }
            ActionKind::Path(path) => match ctx.guard.remove(path) {
                Ok(bytes) => Freed {
                    bytes: Some(bytes),
                    outcome: Outcome::Freed,
                },
                Err(RemoveError::Refused(r)) => Freed {
                    bytes: Some(0),
                    outcome: Outcome::Refused(r.to_string()),
                },
                Err(e @ RemoveError::Io { bytes_freed, .. }) => Freed {
                    bytes: Some(bytes_freed),
                    outcome: Outcome::Failed(e.to_string()),
                },
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ps_etime_forms() {
        assert_eq!(parse_etime("05:07"), Some(Duration::from_secs(307)));
        assert_eq!(parse_etime("01:00:00"), Some(Duration::from_secs(3600)));
        assert_eq!(
            parse_etime("2-03:04:05"),
            Some(Duration::from_secs(2 * 86400 + 3 * 3600 + 4 * 60 + 5))
        );
        for bad in ["", "5", "a:b", "1-2", "1:2:3:4"] {
            assert_eq!(parse_etime(bad), None, "{bad}");
        }
    }

    #[test]
    fn parse_etime_rejects_out_of_range_fields() {
        // #33: these overflowed u64 (a panic in debug, a wrapped age in release).
        for huge in [
            "768614336404564651-0:0",                      // days * 24
            "307445734561825861:0:0",                      // hours * 60
            "37:18446744073709551615:92",                  // + minutes
            "18446744073709551615:1:18446744073709551614", // hours * 60
            "18446744073709551615:0",                      // minutes * 60, mm:ss form
            "1-0:0:18446744073709551615",                  // + seconds
        ] {
            assert_eq!(parse_etime(huge), None, "{huge}");
        }
        // The largest total still fits.
        assert_eq!(
            parse_etime("0:0:18446744073709551615"),
            Some(Duration::from_secs(u64::MAX))
        );
        // parse_ps gives such a row no age: it lists the pid as unreadable.
        let (rows, unreadable) = parse_ps("7 1 307445734561825861:0:0 uvx foo\n");
        assert!(rows.is_empty());
        assert_eq!(unreadable, HashSet::from([7]));
    }

    #[test]
    fn parse_etime_round_trips() {
        // A cheap exhaustive-ish property: format then parse gives the seconds back.
        for secs in (0..400_000u64).step_by(997) {
            let (d, h, m, s) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60, secs % 60);
            let text = if d > 0 {
                format!("{d}-{h:02}:{m:02}:{s:02}")
            } else if h > 0 {
                format!("{h:02}:{m:02}:{s:02}")
            } else {
                format!("{m:02}:{s:02}")
            };
            assert_eq!(
                parse_etime(&text),
                Some(Duration::from_secs(secs)),
                "{text}"
            );
        }
    }

    #[test]
    fn recognises_uvx_commands() {
        for c in [
            "uvx ableton-mcp",
            "/opt/homebrew/bin/uvx --from x y",
            "uv tool uvx ableton-mcp",
            "/Users/e/.local/bin/uv tool run ruff",
            "uv --quiet --offline tool uvx srv",
        ] {
            assert!(is_uvx_command(c), "{c}");
        }
        for c in [
            "uv sync",
            "uv pip install x",
            "uv tool install x",
            "python uvx",
            "",
        ] {
            assert!(!is_uvx_command(c), "{c}");
        }
    }

    #[test]
    fn classifies_holders_through_their_parents() {
        let (table, _) = parse_ps(
            "1 0 1-00:00:00 /sbin/launchd\n\
             10 1 30:00 uvx srv\n\
             11 10 29:00 python srv\n\
             12 11 28:00 uv pip install x\n\
             13 1 40:00 python other\n",
        );
        let hs = holders_from(&[11, 12, 13, 99], &table);
        assert_eq!(hs.len(), 3, "pid 99 has exited");
        assert!(hs[0].idle_uvx());
        assert!(hs[1].uvx_started && hs[1].real_uv && !hs[1].idle_uvx());
        assert!(!hs[2].uvx_started && !hs[2].idle_uvx());
    }
}
