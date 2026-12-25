//! The In-use check, shared by every Bucket: is this path needed right now?
//!
//! A path is **Idle** only if all of these hold:
//!
//! 1. no live Claude session works inside it, or holds it: a session is live
//!    when its uuid appears in a running process's full argv (`ps`), or in the
//!    file Claude Code keeps for that process; the path is in use if it
//!    overlaps one of that session's scratch folders
//!    (`<sessions root>/<project-slug>/<uuid>`, `<sessions root>/s/<number>`)
//!    or the folder the session works in (decoded from the project slug,
//!    conservatively);
//! 2. no process's cwd is inside it (sysinfo);
//! 3. no cargo-queue slot holder or waiter builds inside it, or in a folder
//!    that contains it (its cwd, `--manifest-path`, `--target-dir`, `-C`);
//! 4. no process has a file open under it (`lsof +D`).
//!
//! Any probe error means "in use". Probes sit behind traits so tests fake
//! them; the check reaches Buckets through the Run context
//! ([`crate::bucket::Ctx::in_use`]).
//!
//! A Bucket takes one [`InUseScan`] (one process listing) and checks many
//! paths against it, then checks again with a fresh scan right before each
//! deletion.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::command::{CommandRunner, CommandSpec, SystemRunner};

/// The running processes' full command lines.
pub trait ProcessTable {
    /// One string per process: its full argv as `ps` shows it, with what else
    /// names the session it runs. An error means no path can be shown Idle, so
    /// nothing is deleted.
    fn command_lines(&self) -> io::Result<Vec<String>>;
}

/// Whether any process has a file open under a directory.
pub trait OpenFiles {
    /// `true` if some process has a file open under `dir`, or if that can't
    /// be determined.
    fn in_use(&self, dir: &Path) -> bool;
}

/// One running process: its pid, cwd (when readable) and argv.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    pub pid: u32,
    pub cwd: Option<PathBuf>,
    pub cmd: Vec<String>,
}

/// Every running process with its cwd and argv.
pub trait Processes {
    fn list(&self) -> io::Result<Vec<Proc>>;
}

/// Who holds or waits for a cargo-queue compile slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueWorker {
    pub pid: u32,
    /// `true` for a slot holder, `false` for a waiter.
    pub holder: bool,
    /// Every folder its build works in.
    pub dirs: Vec<PathBuf>,
}

/// The cargo-queue's slot holders and waiters.
pub trait CargoQueue {
    /// `procs` is this scan's process list.
    fn workers(&self, procs: &[Proc]) -> io::Result<Vec<QueueWorker>>;
}

/// `ps -axww -o pid=,command=` (macOS `/bin/ps`): every process, full argv.
/// The Claude app starts sessions with `--args-from-env`, so their argv no
/// longer holds the uuid: the file Claude Code keeps for each running process,
/// `<sessions>/<pid>.json`, is added to that process's line.
pub struct PsTable {
    /// `~/.claude/sessions` in production.
    pub sessions: PathBuf,
}

impl ProcessTable for PsTable {
    fn command_lines(&self) -> io::Result<Vec<String>> {
        let out = SystemRunner.run(&CommandSpec {
            program: "/bin/ps".into(),
            args: vec!["-axww".into(), "-o".into(), "pid=,command=".into()],
            timeout: Duration::from_secs(60),
            abort_on_stderr: vec![],
        })?;
        if out.timed_out || out.status != Some(0) {
            return Err(io::Error::other(format!(
                "ps failed ({:?}): {}",
                out.status,
                out.stderr.trim()
            )));
        }
        let lines: Vec<String> = out.stdout.lines().map(str::to_string).collect();
        if lines.is_empty() {
            // ps always lists at least itself.
            return Err(io::Error::other("ps listed no processes"));
        }
        with_sessions(lines, &self.sessions)
    }
}

/// Each `<pid> <argv>` line with the text of `<sessions>/<pid>.json` after it,
/// if there is one.
fn with_sessions(mut lines: Vec<String>, sessions: &Path) -> io::Result<Vec<String>> {
    for line in &mut lines {
        let pid = line.split_whitespace().next().unwrap_or_default();
        match fs::read_to_string(sessions.join(format!("{pid}.json"))) {
            Ok(session) => *line = format!("{line} {session}"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(lines)
}

/// `lsof -nP +D <dir>` (macOS `/usr/sbin/lsof`), or `lsof -nP -- <file>` for
/// a path that is not a folder (`+D` warns on a file). lsof exits 1 with no
/// output when nothing is open; anything else (output, a warning on stderr,
/// another exit code, a timeout, lsof missing) counts as "in use".
pub struct Lsof;

impl OpenFiles for Lsof {
    fn in_use(&self, dir: &Path) -> bool {
        let path = dir.to_string_lossy().into_owned();
        let args = if fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
            vec!["-nP".into(), "+D".into(), path]
        } else {
            vec!["-nP".into(), "--".into(), path]
        };
        let out = SystemRunner.run(&CommandSpec {
            program: "/usr/sbin/lsof".into(),
            args,
            timeout: Duration::from_secs(120),
            abort_on_stderr: vec![],
        });
        !matches!(out, Ok(o) if !o.timed_out
            && o.status == Some(1)
            && o.stdout.trim().is_empty()
            && o.stderr.trim().is_empty())
    }
}

/// Process cwds and argv from sysinfo. This process itself is left out.
pub struct SysProcesses;

impl Processes for SysProcesses {
    fn list(&self) -> io::Result<Vec<Proc>> {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let mut sys = System::new().map_err(|e| io::Error::other(format!("sysinfo: {e}")))?;
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_cwd(UpdateKind::Always)
                .with_cmd(UpdateKind::Always),
        );
        let me = std::process::id();
        let procs: Vec<Proc> = sys
            .processes()
            .values()
            .filter(|p| p.pid().as_u32() != me)
            .map(|p| Proc {
                pid: p.pid().as_u32(),
                cwd: p.cwd().map(Path::to_path_buf),
                cmd: p
                    .cmd()
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect(),
            })
            .collect();
        if procs.is_empty() {
            return Err(io::Error::other("sysinfo listed no processes"));
        }
        Ok(procs)
    }
}

/// cargo-queue's state as its script (`~/.claude/scripts/cargo-queue`) keeps
/// it in `dir` (`~/.cache/cargo-queue`):
///
/// - a holder writes `slot-<n>.lock.who` when it takes a slot. Since
///   2026-11-30 the script forks: the file reads `pid <cargo pid> (cargo-queue
///   <perl pid>) since <date> in <cwd>: cargo <args>`, where the perl parent
///   holds the slot lock until cargo exits. Older scripts exec'd into cargo and
///   wrote `pid <pid> since …` (no parenthesised part); both are read. The file
///   is never removed, so it counts only while one of its pids runs.
/// - a waiter is not written anywhere: it is the perl process running the
///   cargo-queue script (`perl …/cargo build …`). It is read from the
///   process list, with its cwd; the parent of a running build matches too.
pub struct CargoQueueFiles {
    pub dir: PathBuf,
}

/// A parsed `slot-<n>.lock.who` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Who {
    /// cargo's pid.
    pub pid: u32,
    /// The perl parent that holds the slot lock (new format only).
    pub queue_pid: Option<u32>,
    pub cwd: PathBuf,
    pub args: String,
}

/// `pid <pid> [(cargo-queue <pid>)] since <date> in <cwd>: cargo <args>`.
pub fn parse_who(text: &str) -> Option<Who> {
    let rest = text.trim_end_matches('\n').strip_prefix("pid ")?;
    let (pids, rest) = rest.split_once(" since ")?;
    let (pid, queue_pid) = match pids.split_once(' ') {
        None => (pids, None),
        Some((pid, q)) => {
            let q = q.strip_prefix("(cargo-queue ")?.strip_suffix(')')?;
            (pid, Some(q.parse().ok()?))
        }
    };
    let pid = pid.parse().ok()?;
    let (_date, rest) = rest.split_once(" in ")?;
    let (cwd, args) = rest.split_once(": cargo")?;
    if !cwd.starts_with('/') {
        return None;
    }
    Some(Who {
        pid,
        queue_pid,
        cwd: PathBuf::from(cwd),
        args: args.trim().to_string(),
    })
}

fn base_name(arg: &str) -> &str {
    Path::new(arg)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(arg)
}

/// A perl process running the cargo-queue script: a waiter, or the parent of
/// a running build.
///
/// Since cargo-queue forks, the perl parent of a running build (the slot
/// holder's `queue_pid`) matches too, so a holder is also listed as a waiter.
/// That is harmless: it has the same cwd and args as the build, so it guards
/// the same folders. It also covers the moment between taking the slot and
/// writing the who file, when that file still names the last holder.
fn is_waiter(cmd: &[String]) -> bool {
    let Some(first) = cmd.first() else {
        return false;
    };
    if !base_name(first).starts_with("perl") {
        return false;
    }
    let mut rest = cmd[1..].iter().skip_while(|a| a.starts_with('-'));
    let Some(script) = rest.next() else {
        return false;
    };
    // `cargo-queue status` and `cargo queue status` never build.
    let next = rest.next().map(String::as_str);
    let status = match next {
        Some("status") => true,
        Some("queue") => rest.next().map(String::as_str) == Some("status"),
        _ => false,
    };
    matches!(base_name(script), "cargo" | "cargo-queue") && !status
}

/// Folders a cargo command builds in: its cwd, plus `--manifest-path`'s
/// folder, `--target-dir` and `-C`, resolved against the cwd.
fn build_dirs(cwd: Option<&Path>, args: &[String]) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = cwd.map(Path::to_path_buf).into_iter().collect();
    let resolve = |v: &str| match cwd {
        Some(c) => c.join(v),
        None => PathBuf::from(v),
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let (flag, value) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (a.as_str(), None),
        };
        if !matches!(flag, "--manifest-path" | "--target-dir" | "-C") {
            continue;
        }
        let Some(v) = value.or_else(|| it.next().cloned()) else {
            continue;
        };
        let p = resolve(&v);
        if flag == "--manifest-path" {
            if let Some(parent) = p.parent() {
                dirs.push(parent.to_path_buf());
            }
        } else {
            dirs.push(p);
        }
    }
    dirs
}

impl CargoQueue for CargoQueueFiles {
    fn workers(&self, procs: &[Proc]) -> io::Result<Vec<QueueWorker>> {
        let mut out = Vec::new();
        let entries = match fs::read_dir(&self.dir) {
            Ok(e) => Some(e),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        for entry in entries.into_iter().flatten() {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !(name.starts_with("slot-") && name.ends_with(".lock.who")) {
                continue;
            }
            let text = fs::read_to_string(entry.path())?;
            let who = parse_who(&text).ok_or_else(|| {
                io::Error::other(format!("unreadable {}: {text:?}", entry.path().display()))
            })?;
            // Live while cargo or its slot-holding parent runs; a stale file
            // otherwise.
            let live: Vec<&Proc> = procs
                .iter()
                .filter(|p| p.pid == who.pid || Some(p.pid) == who.queue_pid)
                .collect();
            if live.is_empty() {
                continue;
            }
            let pid = if live.iter().any(|p| p.pid == who.pid) {
                who.pid
            } else {
                live[0].pid
            };
            let args: Vec<String> = who.args.split_whitespace().map(str::to_string).collect();
            let mut dirs = build_dirs(Some(&who.cwd), &args);
            for p in &live {
                dirs.extend(build_dirs(p.cwd.as_deref(), &p.cmd));
            }
            out.push(QueueWorker {
                pid,
                holder: true,
                dirs,
            });
        }
        for p in procs.iter().filter(|p| is_waiter(&p.cmd)) {
            out.push(QueueWorker {
                pid: p.pid,
                holder: false,
                dirs: build_dirs(p.cwd.as_deref(), &p.cmd),
            });
        }
        Ok(out)
    }
}

/// `8-4-4-4-12` hex digits.
pub fn is_uuid(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// The name of a session's numbered scratch folder, `<sessions root>/s/<number>`
/// (Claude Code since 2026-12-04): the first 8 bytes of the SHA-256 of its uuid,
/// modulo 10^12, as 12 digits. Read off real folders, not documented.
pub fn session_number(uuid: &str) -> String {
    let hash = Sha256::digest(uuid.as_bytes());
    let head = hash[..8].iter().fold(0u64, |n, b| n << 8 | u64::from(*b));
    format!("{:012}", head % 1_000_000_000_000)
}

/// 12 digits, as [`session_number`] makes them.
pub fn is_session_number(name: &str) -> bool {
    name.len() == 12 && name.bytes().all(|b| b.is_ascii_digit())
}

/// Every uuid (lowercase) appearing anywhere in the command lines.
/// `pub` only so the property tests (`tests/props.rs`, #31) can reach it.
#[doc(hidden)]
pub fn uuids_in(lines: &[String]) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for line in lines {
        let l = line.to_ascii_lowercase();
        let b = l.as_bytes();
        for i in 0..b.len().saturating_sub(35) {
            if let Some(w) = l.get(i..i + 36) {
                if is_uuid(w) {
                    found.insert(w.to_string());
                }
            }
        }
    }
    found
}

/// A path as a Claude project slug, normalised: every char that is not an
/// ASCII letter or digit becomes `-` (Claude turns at least `/` into `-`;
/// normalising more on both sides only makes the check match more often).
fn slug_of(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// `a` equals `b` or continues it at a `-` boundary.
/// A session working this shallow (`/`, `/Users`, the home dir, `/private/tmp`)
/// does not protect every folder under it: it would block every Bucket.
/// Deeper sessions do (a session in `~/code/x` protects `~/code/x/target`).
const MIN_SESSION_DEPTH: usize = 3;

/// Path components a slug stands for (dashes inside names count too, which
/// only makes the session protect more).
fn slug_depth(slug: &str) -> usize {
    slug.split('-').filter(|c| !c.is_empty()).count()
}

/// `pub` only so the property tests (`tests/props.rs`, #31) can reach it.
#[doc(hidden)]
pub fn slug_within(a: &str, b: &str) -> bool {
    a.strip_prefix(b)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-') || b.ends_with('-'))
}

/// One folder is inside the other (or they are the same).
/// `pub` only so the property tests (`tests/props.rs`, #31) can reach it.
#[doc(hidden)]
pub fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// A live Claude session: its uuid, its scratch folder and project slug.
struct LiveSession {
    uuid: String,
    folder: PathBuf,
    slug: String,
}

/// The In-use check: its probes and where Claude keeps session folders.
pub struct InUseCheck<'a> {
    pub procs: &'a dyn ProcessTable,
    pub open_files: &'a dyn OpenFiles,
    pub processes: &'a dyn Processes,
    pub cargo_queue: &'a dyn CargoQueue,
    /// `/private/tmp/claude-<uid>` in production.
    pub sessions_root: PathBuf,
}

/// One snapshot of the processes, checked against any number of paths.
pub struct InUseScan<'a> {
    open_files: &'a dyn OpenFiles,
    live_uuids: BTreeSet<String>,
    /// The [`session_number`] of each live uuid.
    pub(crate) live_numbers: BTreeSet<String>,
    sessions: Result<Vec<LiveSession>, String>,
    processes: Result<Vec<Proc>, String>,
    workers: Result<Vec<QueueWorker>, String>,
}

impl InUseCheck<'_> {
    /// Take a snapshot. Fails only when the process listing (`ps`) fails;
    /// any other probe error is kept and makes every path count as in use.
    pub fn scan(&self) -> io::Result<InUseScan<'_>> {
        let lines = self.procs.command_lines()?;
        let live_uuids = uuids_in(&lines);
        let sessions = self
            .live_sessions(&live_uuids)
            .map_err(|e| format!("could not list session folders: {e}"));
        let processes = self.processes.list().map_err(|e| e.to_string());
        let workers = match &processes {
            Ok(p) => self
                .cargo_queue
                .workers(p)
                .map_err(|e| format!("could not read cargo-queue: {e}")),
            Err(e) => Err(format!("could not read cargo-queue: {e}")),
        };
        Ok(InUseScan {
            open_files: self.open_files,
            live_numbers: live_uuids.iter().map(|u| session_number(u)).collect(),
            live_uuids,
            sessions,
            processes: processes.map_err(|e| format!("could not list process cwds: {e}")),
            workers,
        })
    }

    /// `None` if `path` is Idle right now; otherwise why it is in use. Takes a
    /// fresh scan; a failing scan counts as in use.
    pub fn keep_reason(&self, path: &Path) -> Option<String> {
        match self.scan() {
            Ok(scan) => scan.keep_reason(path),
            Err(e) => Some(format!("could not list processes: {e}")),
        }
    }

    /// Session folders `<root>/<slug>/<uuid>` of live sessions.
    fn live_sessions(&self, live: &BTreeSet<String>) -> io::Result<Vec<LiveSession>> {
        let mut out = Vec::new();
        if live.is_empty() {
            return Ok(out);
        }
        let slugs = match fs::read_dir(&self.sessions_root) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e),
        };
        for slug in slugs {
            let slug = slug?;
            if !slug.file_type()?.is_dir() {
                continue;
            }
            let Ok(sessions) = fs::read_dir(slug.path()) else {
                continue;
            };
            for s in sessions.flatten() {
                let uuid = s.file_name().to_string_lossy().to_ascii_lowercase();
                if live.contains(&uuid) {
                    out.push(LiveSession {
                        uuid,
                        folder: s.path(),
                        slug: slug_of(&slug.file_name().to_string_lossy()),
                    });
                }
            }
        }
        Ok(out)
    }
}

impl InUseScan<'_> {
    /// `None` if `path` is Idle in this snapshot; otherwise why it is in use.
    pub fn keep_reason(&self, path: &Path) -> Option<String> {
        let mut forms = vec![path.to_path_buf()];
        if let Ok(c) = fs::canonicalize(path) {
            if c != path {
                forms.push(c);
            }
        }

        // 1. Live Claude sessions.
        let in_live_folder = forms.iter().any(|p| {
            p.components().any(|c| {
                let name = c.as_os_str().to_string_lossy().to_ascii_lowercase();
                self.live_uuids.contains(&name) || self.live_numbers.contains(&name)
            })
        });
        if in_live_folder {
            return Some("session is running".into());
        }
        let sessions = match &self.sessions {
            Ok(s) => s,
            Err(e) => return Some(e.clone()),
        };
        for s in sessions {
            if forms.iter().any(|p| overlaps(p, &s.folder)) {
                return Some("session is running".into());
            }
            for p in &forms {
                let ps = slug_of(&p.to_string_lossy());
                let session_in_path = slug_within(&s.slug, &ps);
                let path_in_session =
                    slug_depth(&s.slug) >= MIN_SESSION_DEPTH && slug_within(&ps, &s.slug);
                if session_in_path || path_in_session {
                    return Some(format!(
                        "live Claude session {} works in or around it",
                        s.uuid
                    ));
                }
            }
        }

        // 2. Process cwds.
        let procs = match &self.processes {
            Ok(p) => p,
            Err(e) => return Some(e.clone()),
        };
        for p in procs {
            if let Some(cwd) = &p.cwd {
                if forms.iter().any(|f| cwd.starts_with(f)) {
                    return Some(format!("process {} works inside it", p.pid));
                }
            }
        }

        // 3. cargo-queue holders and waiters.
        let workers = match &self.workers {
            Ok(w) => w,
            Err(e) => return Some(e.clone()),
        };
        for w in workers {
            if w.dirs.iter().any(|d| forms.iter().any(|f| overlaps(f, d))) {
                return Some(if w.holder {
                    format!("cargo-queue slot holder {} builds in or around it", w.pid)
                } else {
                    format!(
                        "cargo-queue waiter {} waits to build in or around it",
                        w.pid
                    )
                });
            }
        }

        // 4. Open files (slowest, last).
        if forms.iter().any(|p| self.open_files.in_use(p)) {
            return Some("a process has a file open under it".into());
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn uuids() {
        assert!(is_uuid("0f00d5e8-3e2b-4dc9-b1f5-faaa910d747b"));
        assert!(is_uuid("0F00D5E8-3E2B-4DC9-B1F5-FAAA910D747B"));
        assert!(!is_uuid("0f00d5e8-3e2b-4dc9-b1f5-faaa910d747"));
        assert!(!is_uuid("0f00d5e8x3e2b-4dc9-b1f5-faaa910d747b"));
        assert!(!is_uuid("scratchpad"));
        assert!(!is_uuid("-home-edouard-code-x"));
    }

    #[test]
    fn uuids_are_found_anywhere_in_a_line() {
        let found = uuids_in(&s(&[
            "1 claude --resume=0F00D5E8-3E2B-4DC9-B1F5-FAAA910D747B --x",
            "2 é claude 1ae693be-3e8f-4fdf-8a2e-9718535bd949",
            "3 short",
        ]));
        assert_eq!(
            found.into_iter().collect::<Vec<_>>(),
            s(&[
                "0f00d5e8-3e2b-4dc9-b1f5-faaa910d747b",
                "1ae693be-3e8f-4fdf-8a2e-9718535bd949"
            ])
        );
    }

    #[test]
    fn a_session_file_names_the_session_of_a_running_process_only() {
        let dir = tempfile::tempdir().unwrap();
        let live = "0f00d5e8-3e2b-4dc9-b1f5-faaa910d747b";
        let write = |pid: &str, text: &str| {
            fs::write(dir.path().join(format!("{pid}.json")), text).unwrap();
        };
        write("42", &format!("{{\"pid\":42,\"sessionId\":\"{live}\"}}"));
        write(
            "43",
            "{\"sessionId\":\"1ae693be-3e8f-4fdf-8a2e-9718535bd949\"}",
        );
        let ps = s(&["    1 /sbin/launchd", "   42 claude --args-from-env"]);
        let lines = with_sessions(ps.clone(), dir.path()).unwrap();
        assert_eq!(uuids_in(&lines).into_iter().collect::<Vec<_>>(), s(&[live]));
        assert_eq!(
            with_sessions(ps.clone(), &dir.path().join("none")).unwrap(),
            ps
        );
        // A session file that can't be read: nobody knows what is live.
        fs::create_dir(dir.path().join("1.json")).unwrap();
        assert!(with_sessions(ps, dir.path()).is_err());
    }

    #[test]
    fn session_numbers_are_the_ones_claude_code_gives() {
        assert_eq!(
            session_number("0f00d5e8-3e2b-4dc9-b1f5-faaa910d747b"),
            "846151711188"
        );
        assert!(!is_session_number("84615171118"));
        assert!(!is_session_number("84615171118x"));
    }

    #[test]
    fn who_files_parse() {
        assert_eq!(
            parse_who(
                "pid 72628 since Mon Nov 30 13:59:02 2026 in /Users/e/code/wt/x-1: cargo test -p a\n"
            ),
            Some(Who {
                pid: 72628,
                queue_pid: None,
                cwd: PathBuf::from("/Users/e/code/wt/x-1"),
                args: "test -p a".into(),
            })
        );
        assert_eq!(
            parse_who(
                "pid 73117 (cargo-queue 61442) since Mon Nov 30 15:58:09 2026 in /Users/e/app/src-tauri: cargo build --bins --release"
            ),
            Some(Who {
                pid: 73117,
                queue_pid: Some(61442),
                cwd: PathBuf::from("/Users/e/app/src-tauri"),
                args: "build --bins --release".into(),
            })
        );
        assert_eq!(parse_who("garbage"), None);
        assert_eq!(
            parse_who("pid 1 (cargo-queue x) since d in /a: cargo b"),
            None
        );
        assert_eq!(parse_who("pid 1 (other 2) since d in /a: cargo b"), None);
        assert_eq!(
            parse_who("pid 1 (cargo-queue 2 since d in /a: cargo b"),
            None
        );
        assert_eq!(parse_who("pid x since d in /a: cargo b"), None);
        assert_eq!(parse_who("pid 1 since d in rel: cargo b"), None);
    }

    #[test]
    fn waiters_are_perl_running_the_queue_script() {
        assert!(is_waiter(&s(&[
            "/usr/bin/perl",
            "/Users/e/.local/bin/cargo",
            "build"
        ])));
        assert!(is_waiter(&s(&["perl", "-w", "/x/cargo-queue", "test"])));
        assert!(!is_waiter(&s(&["perl", "/x/cargo-queue", "status"])));
        assert!(!is_waiter(&s(&["perl", "/x/cargo", "queue", "status"])));
        assert!(!is_waiter(&s(&["/x/cargo", "build"])));
        assert!(!is_waiter(&s(&["perl", "/x/other.pl"])));
        assert!(!is_waiter(&[]));
        // The perl parent of a running build (it holds the slot) matches too.
        assert!(is_waiter(&s(&[
            "/usr/bin/perl",
            "/Users/e/.local/bin/cargo",
            "build",
            "--bins",
            "--release"
        ])));
    }

    #[test]
    fn build_dirs_follow_manifest_and_target_flags() {
        let dirs = build_dirs(
            Some(Path::new("/w")),
            &s(&[
                "build",
                "--manifest-path",
                "sub/Cargo.toml",
                "--target-dir=/t",
                "-C",
                "/c",
            ]),
        );
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/w"),
                PathBuf::from("/w/sub"),
                PathBuf::from("/t"),
                PathBuf::from("/c")
            ]
        );
    }

    #[test]
    fn slugs_match_at_boundaries() {
        let code = slug_of("/Users/e/code");
        assert_eq!(code, "-Users-e-code");
        assert!(slug_within("-Users-e-code-x", &code));
        assert!(slug_within(&code, &code));
        assert!(!slug_within("-Users-e-codex", &code));
        assert!(slug_within("-Users-e", "-"));
        assert_eq!(slug_depth("-"), 0);
        assert_eq!(slug_depth("-Users-e"), 2);
        assert_eq!(slug_depth("-Users-e-code"), 3);
    }
}
