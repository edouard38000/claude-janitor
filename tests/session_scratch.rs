//! Session scratch tests: a fake process table, fake open-file check, a fake
//! clock and temp-dir fixtures standing in for `/private/tmp/claude-<uid>`.
//! No test touches the real `/private/tmp`, `ps` or `lsof`.

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use claude_janitor::clock::Clock;
use claude_janitor::command::{CmdOutput, CommandRunner, CommandSpec};
use claude_janitor::config::{Config, GB};
use claude_janitor::disk::DiskProbe;
use claude_janitor::guard::Guard;
use claude_janitor::in_use::{
    session_number, CargoQueue, InUseCheck, Proc, Processes, QueueWorker,
};
use claude_janitor::runlog::{RunLog, RunRecord};
use claude_janitor::runner::Runner;
use claude_janitor::session_scratch::{OpenFiles, ProcessTable, SessionScratch};

const HOUR: u64 = 3600;
const A: &str = "0f00d5e8-3e2b-4dc9-b1f5-faaa910d747b";
const B: &str = "1ae693be-3e8f-4fdf-8a2e-9718535bd949";
const C: &str = "28b21368-2a8d-4a41-9095-d9a2176dbbf3";
const SLUG: &str = "-Users-edouard-code-claude-janitor";

/// Scripted `ps` output: each call pops the next listing (the last one
/// repeats); `None` is a failing `ps`.
struct FakeProcs(RefCell<VecDeque<Option<Vec<String>>>>);

impl FakeProcs {
    fn new(listings: Vec<Option<Vec<&str>>>) -> FakeProcs {
        FakeProcs(RefCell::new(
            listings
                .into_iter()
                .map(|l| l.map(|v| v.into_iter().map(String::from).collect()))
                .collect(),
        ))
    }
    fn none_live() -> FakeProcs {
        FakeProcs::new(vec![Some(vec!["1 /sbin/launchd"])])
    }
}

impl ProcessTable for FakeProcs {
    fn command_lines(&self) -> io::Result<Vec<String>> {
        let mut q = self.0.borrow_mut();
        let next = if q.len() > 1 {
            q.pop_front().unwrap()
        } else {
            q.front().cloned().unwrap()
        };
        next.ok_or_else(|| io::Error::other("ps failed"))
    }
}

#[derive(Default)]
struct FakeOpen(HashSet<PathBuf>);

impl OpenFiles for FakeOpen {
    fn in_use(&self, dir: &Path) -> bool {
        self.0.iter().any(|p| p.starts_with(dir))
    }
}

/// No process works in the fixtures and no build is queued.
struct NoWorkers;
impl Processes for NoWorkers {
    fn list(&self) -> io::Result<Vec<Proc>> {
        Ok(vec![])
    }
}
impl CargoQueue for NoWorkers {
    fn workers(&self, _: &[Proc]) -> io::Result<Vec<QueueWorker>> {
        Ok(vec![])
    }
}

struct NoCommands;
impl CommandRunner for NoCommands {
    fn run(&self, spec: &CommandSpec) -> io::Result<CmdOutput> {
        panic!("session-scratch ran a command: {}", spec.display())
    }
}

struct Probe;
impl DiskProbe for Probe {
    fn free_bytes(&self) -> io::Result<u64> {
        Ok(GB as u64) // always below the Floor
    }
}

struct FixedClock(SystemTime);
impl Clock for FixedClock {
    fn now(&self) -> SystemTime {
        self.0
    }
}

struct World {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    root: PathBuf,
    guard: Guard,
    log: RunLog,
    lock: PathBuf,
    now: SystemTime,
    config: Config,
}

/// Set the mtime of `p` (a file or dir; never a symlink's target).
fn set_mtime(p: &Path, t: SystemTime) {
    fs::File::open(p).unwrap().set_modified(t).unwrap();
}

impl World {
    fn new() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let home = base.join("home");
        fs::create_dir_all(&home).unwrap();
        let uid = rustix::process::getuid().as_raw();
        let scratch_base = base.join("tmp");
        let root = scratch_base.join(format!("claude-{uid}"));
        fs::create_dir_all(&root).unwrap();
        let guard = Guard::builtin(&home, &scratch_base, uid);
        assert!(guard.allow_roots().contains(&root));
        let logs = home.join("Library/Logs/claude-janitor");
        World {
            log: RunLog::new(logs.join("runs.jsonl")),
            lock: logs.join("run.lock"),
            _tmp: tmp,
            base,
            root,
            guard,
            // Ahead of the real clock, so fresh symlinks count as old.
            now: SystemTime::now() + Duration::from_secs(30 * 24 * HOUR),
            config: Config::default(),
        }
    }

    fn ago(&self, hours: u64) -> SystemTime {
        self.now - Duration::from_secs(hours * HOUR)
    }

    /// `<root>/<slug>/<uuid>/` with a file and a sub-dir, all `age_hours` old.
    fn session(&self, slug: &str, uuid: &str, age_hours: u64) -> PathBuf {
        let dir = self.root.join(slug).join(uuid);
        fs::create_dir_all(dir.join("tasks")).unwrap();
        fs::write(dir.join("tasks/out.txt"), vec![7u8; 8192]).unwrap();
        fs::write(dir.join("notes.md"), "x").unwrap();
        let t = self.ago(age_hours);
        for p in ["tasks/out.txt", "notes.md", "tasks", ""] {
            set_mtime(&dir.join(p), t);
        }
        dir
    }

    fn run(&self, procs: &FakeProcs, open: &FakeOpen, dry_run: bool) -> RunRecord {
        let bucket = SessionScratch {
            root: self.root.clone(),
        };
        let in_use = InUseCheck {
            procs,
            open_files: open,
            processes: &NoWorkers,
            cargo_queue: &NoWorkers,
            sessions_root: self.root.clone(),
        };
        let runner = Runner {
            config: &self.config,
            probe: &Probe,
            clock: &FixedClock(self.now),
            guard: &self.guard,
            commands: &NoCommands,
            in_use: &in_use,
            buckets: vec![Box::new(bucket)],
            log: &self.log,
            lock_path: self.lock.clone(),
        };
        runner.run(dry_run).unwrap()
    }
}

fn exists(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

/// (uuid dir name, outcome) for every action.
fn outcomes(rec: &RunRecord) -> Vec<(String, String)> {
    rec.actions
        .iter()
        .map(|a| {
            let name = a
                .path
                .as_ref()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .unwrap_or_else(|| a.kind.clone());
            (name, a.outcome.clone())
        })
        .collect()
}

fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect()
}

#[test]
fn a_session_in_a_running_process_argv_is_kept() {
    let w = World::new();
    let a = w.session(SLUG, A, 100);
    let b = w.session(SLUG, B, 100);
    let c = w.session("-Users-edouard-code-other", C, 100);
    let claude = "/Users/edouard/Library/Application Support/Claude/claude-code/2.1/claude.app/Contents/MacOS/claude";
    let procs = FakeProcs::new(vec![Some(vec![
        &format!("4242 {claude} --output-format stream-json --resume={A}"),
        &format!(
            "4243 disclaimer --pgroup -- {claude} --session-id {}",
            B.to_uppercase()
        ),
    ])]);
    let rec = w.run(&procs, &FakeOpen::default(), false);
    assert_eq!(outcomes(&rec), pairs(&[(C, "freed")]));
    assert!(exists(&a) && exists(&b) && !exists(&c));
    assert!(rec.freed_total > 0);
    assert!(
        exists(&w.root.join("-Users-edouard-code-other")),
        "slug dir kept"
    );
}

/// `s/<number>/` with a scratchpad, 100 hours old.
fn numbered(w: &World, uuid: &str) -> PathBuf {
    w.session("s", &session_number(uuid), 100)
}

#[test]
fn numbered_folders_go_too_except_a_live_sessions() {
    let w = World::new();
    let (live, ended) = (numbered(&w, A), numbered(&w, B));
    // Not a number, and a number outside `s`.
    let other = w.session("s", "scratch", 100);
    let elsewhere = w.session(SLUG, &session_number(C), 100);
    let procs = FakeProcs::new(vec![Some(vec![&format!(
        "7 claude {{\"sessionId\":\"{A}\"}}"
    )])]);
    let rec = w.run(&procs, &FakeOpen::default(), false);
    assert_eq!(outcomes(&rec), pairs(&[(&session_number(B), "freed")]));
    assert!(exists(&live) && !exists(&ended) && exists(&other) && exists(&elsewhere));
}

#[test]
fn numbered_folders_stay_while_no_live_session_has_one() {
    let w = World::new();
    let ended = numbered(&w, B);
    w.session(SLUG, C, 100);
    // A is live but has no folder: the numbers may be made in another way now.
    let procs = FakeProcs::new(vec![Some(vec![&format!("7 claude --resume {A}")])]);
    let rec = w.run(&procs, &FakeOpen::default(), false);
    assert_eq!(outcomes(&rec), pairs(&[(C, "freed")]));
    assert!(exists(&ended));
}

#[test]
fn a_session_modified_in_the_last_48_hours_is_kept() {
    let w = World::new();
    let recent = w.session(SLUG, A, 47);
    let old = w.session(SLUG, B, 49);
    // Old everywhere except one deep file.
    let deep = w.session(SLUG, C, 200);
    set_mtime(&deep.join("tasks/out.txt"), w.ago(1));
    let rec = w.run(&FakeProcs::none_live(), &FakeOpen::default(), false);
    assert_eq!(outcomes(&rec), pairs(&[(B, "freed")]));
    assert!(exists(&recent) && !exists(&old) && exists(&deep));
}

#[test]
fn idle_sessions_with_no_process_go_oldest_first() {
    let w = World::new();
    w.session(SLUG, A, 60);
    w.session(SLUG, B, 500);
    w.session(SLUG, C, 100);
    let rec = w.run(&FakeProcs::none_live(), &FakeOpen::default(), false);
    assert_eq!(
        outcomes(&rec),
        pairs(&[(B, "freed"), (C, "freed"), (A, "freed")])
    );
    assert_eq!(fs::read_dir(w.root.join(SLUG)).unwrap().count(), 0);
    assert!(
        exists(&w.root.join(SLUG)),
        "the project-slug dir is never deleted"
    );
}

#[test]
fn a_session_with_an_open_file_is_kept() {
    let w = World::new();
    let a = w.session(SLUG, A, 100);
    let b = w.session(SLUG, B, 100);
    let open = FakeOpen([a.join("tasks/out.txt")].into_iter().collect());
    let rec = w.run(&FakeProcs::none_live(), &open, false);
    assert_eq!(outcomes(&rec), pairs(&[(B, "freed")]));
    assert!(exists(&a) && !exists(&b));
}

#[test]
fn a_failing_process_listing_deletes_nothing() {
    let w = World::new();
    let a = w.session(SLUG, A, 100);
    let rec = w.run(&FakeProcs::new(vec![None]), &FakeOpen::default(), false);
    assert_eq!(outcomes(&rec), pairs(&[("plan", "failed")]));
    assert!(exists(&a));
    assert_eq!(rec.freed_total, 0);
}

#[test]
fn liveness_is_checked_again_right_before_deleting() {
    let w = World::new();
    let a = w.session(SLUG, A, 100);
    // Idle when planned; resumed before it is applied.
    let procs = FakeProcs::new(vec![
        Some(vec!["1 /sbin/launchd"]),
        Some(vec![&format!("7 claude --resume {A}")]),
    ]);
    let rec = w.run(&procs, &FakeOpen::default(), false);
    assert_eq!(outcomes(&rec), pairs(&[(A, "skipped")]));
    assert_eq!(rec.actions[0].detail.as_deref(), Some("session is running"));
    assert!(exists(&a));
}

#[test]
fn only_uuid_dirs_inside_a_project_slug_are_candidates() {
    let w = World::new();
    let a = w.session(SLUG, A, 100);
    // Not a uuid; a uuid straight under the root; a file in the root.
    let other = w.root.join(SLUG).join("scratchpad");
    fs::create_dir_all(&other).unwrap();
    set_mtime(&other, w.ago(100));
    let top = w.root.join(B);
    fs::create_dir_all(top.join("x")).unwrap();
    set_mtime(&top, w.ago(100));
    fs::write(w.root.join("stray.txt"), "x").unwrap();
    let rec = w.run(&FakeProcs::none_live(), &FakeOpen::default(), false);
    assert_eq!(outcomes(&rec), pairs(&[(A, "freed")]));
    assert!(!exists(&a));
    assert!(exists(&other) && exists(&top) && exists(&w.root.join("stray.txt")));
}

#[test]
fn symlinks_out_of_the_scratch_root_are_never_followed() {
    let w = World::new();
    // Outside the root: a dir with a file "modified" in the future, which
    // would keep the session if the mtime walk followed the link.
    let outside = w.base.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("precious.txt"), "keep me").unwrap();
    set_mtime(&outside.join("precious.txt"), w.now);
    let s = w.session(SLUG, A, 100);
    symlink(&outside, s.join("link-to-dir")).unwrap();
    symlink(outside.join("precious.txt"), s.join("link-to-file")).unwrap();
    set_mtime(&s, w.ago(100));

    // A slug that is a symlink to a dir holding an idle session, and a
    // session entry that is a symlink to a dir outside: both left alone.
    let elsewhere = w.base.join("elsewhere");
    let lured = elsewhere.join(B);
    fs::create_dir_all(&lured).unwrap();
    set_mtime(&lured, w.ago(100));
    symlink(&elsewhere, w.root.join("-linked-slug")).unwrap();
    symlink(&outside, w.root.join(SLUG).join(C)).unwrap();

    let rec = w.run(&FakeProcs::none_live(), &FakeOpen::default(), false);
    assert_eq!(outcomes(&rec), pairs(&[(A, "freed")]));
    assert!(!exists(&s));
    assert_eq!(
        fs::read_to_string(outside.join("precious.txt")).unwrap(),
        "keep me"
    );
    assert!(exists(&lured));
    assert!(exists(&w.root.join(SLUG).join(C)));
}

#[test]
fn dry_run_deletes_nothing_and_lists_idle_sessions() {
    let w = World::new();
    let a = w.session(SLUG, A, 100);
    let b = w.session(SLUG, B, 1);
    let rec = w.run(&FakeProcs::none_live(), &FakeOpen::default(), true);
    assert_eq!(outcomes(&rec), pairs(&[(A, "dry-run")]));
    assert!(rec.actions[0].bytes >= 8192);
    assert!(exists(&a) && exists(&b));
}

#[test]
fn a_missing_scratch_root_plans_nothing() {
    let w = World::new();
    fs::remove_dir(&w.root).unwrap();
    let rec = w.run(&FakeProcs::new(vec![None]), &FakeOpen::default(), false);
    assert!(rec.actions.is_empty());
}
