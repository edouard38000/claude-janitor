//! worktree-targets tests: whole Runs over temp-dir git checkouts standing in
//! for `~/code`, with a fake PR lookup, fake process table, fake cargo-queue
//! and a fixed clock. No test touches `gh`, the real `~/code`, `ps` or `lsof`
//! (git runs for real, as the Guard needs it).

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use claude_janitor::clock::Clock;
use claude_janitor::command::{CmdOutput, CommandRunner, CommandSpec};
use claude_janitor::config::{Config, GB};
use claude_janitor::disk::DiskProbe;
use claude_janitor::guard::Guard;
use claude_janitor::in_use::{
    CargoQueue, InUseCheck, OpenFiles, Proc, ProcessTable, Processes, QueueWorker,
};
use claude_janitor::report::format_actions;
use claude_janitor::runlog::{RunLog, RunRecord};
use claude_janitor::runner::Runner;
use claude_janitor::worktree_targets::{PrLookup, PrState, WorktreeTargets};

const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;
const UUID: &str = "0f00d5e8-3e2b-4dc9-b1f5-faaa910d747b";

/// PR states by branch; anything else is unknown.
struct FakePrs(HashMap<String, PrState>);

impl PrLookup for FakePrs {
    fn state(&self, _checkout: &Path, branch: &str) -> PrState {
        self.0.get(branch).copied().unwrap_or(PrState::Unknown)
    }
}

/// Scripted `ps` output: each call pops the next listing (the last one
/// repeats); `None` is a failing `ps`.
struct FakeProcs(RefCell<VecDeque<Option<Vec<String>>>>);

impl FakeProcs {
    fn new(listings: Vec<Option<Vec<String>>>) -> FakeProcs {
        FakeProcs(RefCell::new(listings.into_iter().collect()))
    }
    fn quiet() -> FakeProcs {
        FakeProcs::new(vec![Some(vec!["1 /sbin/launchd".into()])])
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

struct NoOpen;
impl OpenFiles for NoOpen {
    fn in_use(&self, _: &Path) -> bool {
        false
    }
}

struct NoProcesses;
impl Processes for NoProcesses {
    fn list(&self) -> io::Result<Vec<Proc>> {
        Ok(vec![])
    }
}

/// cargo-queue holders and waiters.
struct FakeQueue(Vec<QueueWorker>);
impl CargoQueue for FakeQueue {
    fn workers(&self, _: &[Proc]) -> io::Result<Vec<QueueWorker>> {
        Ok(self.0.clone())
    }
}

struct NoCommands;
impl CommandRunner for NoCommands {
    fn run(&self, spec: &CommandSpec) -> io::Result<CmdOutput> {
        panic!("worktree-targets ran a command: {}", spec.display())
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

/// Run git in `dir` with no global or system config, and assert it worked.
fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// Set the mtime of `p` and of everything under it.
fn set_tree_mtime(p: &Path, t: SystemTime) {
    if fs::symlink_metadata(p).unwrap().is_dir() {
        for e in fs::read_dir(p).unwrap() {
            set_tree_mtime(&e.unwrap().path(), t);
        }
    }
    fs::File::open(p).unwrap().set_modified(t).unwrap();
}

fn exists(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

struct World {
    _tmp: tempfile::TempDir,
    code: PathBuf,
    sessions_root: PathBuf,
    guard: Guard,
    log: RunLog,
    lock: PathBuf,
    now: SystemTime,
    config: Config,
    prs: HashMap<String, PrState>,
}

impl World {
    fn new() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let home = base.join("home");
        let code = home.join("code");
        fs::create_dir_all(&code).unwrap();
        let uid = rustix::process::getuid().as_raw();
        let scratch_base = base.join("tmp");
        let sessions_root = scratch_base.join(format!("claude-{uid}"));
        fs::create_dir_all(&sessions_root).unwrap();
        let guard = Guard::builtin(&home, &scratch_base, uid);
        let logs = home.join("Library/Logs/claude-janitor");
        World {
            log: RunLog::new(logs.join("runs.jsonl")),
            lock: logs.join("run.lock"),
            _tmp: tmp,
            code,
            sessions_root,
            guard,
            now: SystemTime::now() + Duration::from_secs(30 * DAY),
            config: Config::default(),
            prs: HashMap::new(),
        }
    }

    /// Fill `<dir>/target` with a build and date all of it `age` ago.
    fn build(&self, dir: &Path, age: Duration) -> PathBuf {
        let target = dir.join("target");
        fs::create_dir_all(target.join("debug/deps")).unwrap();
        fs::write(target.join("debug/deps/app"), vec![7u8; 64 * 1024]).unwrap();
        fs::write(target.join(".rustc_info.json"), "{}").unwrap();
        set_tree_mtime(&target, self.now - age);
        target
    }

    /// A plain checkout `~/code/<name>` on `branch`, built `age` ago.
    fn checkout(&self, name: &str, branch: &str, age: Duration) -> PathBuf {
        let dir = self.code.join(name);
        fs::create_dir_all(dir.join("src")).unwrap();
        git(&dir, &["init", "-q"]);
        git(
            &dir,
            &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")],
        );
        fs::write(dir.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(dir.join(".gitignore"), "/target\n").unwrap();
        self.build(&dir, age)
    }

    /// A linked worktree `~/code/<name>` of repo `~/code/<repo>` on a new
    /// `branch`, built `age` ago.
    fn worktree(&self, repo: &str, name: &str, branch: &str, age: Duration) -> PathBuf {
        let main = self.code.join(repo);
        fs::create_dir_all(main.join("src")).unwrap();
        git(&main, &["init", "-q"]);
        fs::write(main.join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        fs::write(main.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(main.join(".gitignore"), "/target\n").unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-q", "-m", "init"]);
        let wt = self.code.join(name);
        git(
            &main,
            &["worktree", "add", "-q", "-b", branch, wt.to_str().unwrap()],
        );
        self.build(&wt, age)
    }

    fn pr(&mut self, branch: &str, state: PrState) {
        self.prs.insert(branch.into(), state);
    }

    /// A live Claude session working in `dir`, as `ps` and its scratch
    /// folder show it.
    fn live_session_in(&self, dir: &Path) -> FakeProcs {
        let slug = dir.to_string_lossy().replace('/', "-");
        fs::create_dir_all(self.sessions_root.join(slug).join(UUID)).unwrap();
        FakeProcs::new(vec![Some(vec![
            "1 /sbin/launchd".into(),
            format!("42 /Applications/Claude.app/Contents/MacOS/claude --resume {UUID}"),
        ])])
    }

    fn run_with(&self, procs: &FakeProcs, queue: &FakeQueue, dry_run: bool) -> RunRecord {
        let bucket = WorktreeTargets {
            code_root: self.code.clone(),
            prs: Box::new(FakePrs(self.prs.clone())),
        };
        let in_use = InUseCheck {
            procs,
            open_files: &NoOpen,
            processes: &NoProcesses,
            cargo_queue: queue,
            sessions_root: self.sessions_root.clone(),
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

    fn run(&self, dry_run: bool) -> RunRecord {
        self.run_with(&FakeProcs::quiet(), &FakeQueue(vec![]), dry_run)
    }
}

fn hours(h: u64) -> Duration {
    Duration::from_secs(h * HOUR)
}

/// (checkout name, outcome, reason) for every action.
fn outcomes(rec: &RunRecord) -> Vec<(String, String, Option<String>)> {
    rec.actions
        .iter()
        .map(|a| {
            let name = a
                .path
                .as_ref()
                .and_then(|p| p.parent())
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .unwrap_or_else(|| a.kind.clone());
            (name, a.outcome.clone(), a.reason.clone())
        })
        .collect()
}

fn row(name: &str, outcome: &str, reason: &str) -> (String, String, Option<String>) {
    (name.into(), outcome.into(), Some(reason.into()))
}

#[test]
fn a_queued_build_keeps_its_target_and_a_merged_pr_without_one_loses_it() {
    let mut w = World::new();
    let target = w.worktree("app", "wt-app-12", "ticket/12-x", hours(1));
    w.pr("ticket/12-x", PrState::Merged);
    let wt = target.parent().unwrap().to_path_buf();

    // A cargo-queue waiter in the worktree: kept, no action at all.
    let waiting = FakeQueue(vec![QueueWorker {
        pid: 777,
        holder: false,
        dirs: vec![wt.clone()],
    }]);
    let rec = w.run_with(&FakeProcs::quiet(), &waiting, false);
    assert!(rec.actions.is_empty(), "{:?}", rec.actions);
    assert!(exists(&target.join("debug/deps/app")));

    // No waiter: the merged PR's target/ goes, the worktree stays.
    let rec = w.run(false);
    assert_eq!(outcomes(&rec), vec![row("wt-app-12", "freed", "pr merged")]);
    assert!(rec.actions[0].bytes >= 64 * 1024);
    assert!(!exists(&target));
    assert!(wt.join("Cargo.toml").exists() && wt.join(".git").exists());
    assert!(wt.join("src/main.rs").exists());
}

#[test]
fn an_open_pr_target_goes_only_after_two_days_without_a_build() {
    let mut w = World::new();
    let fresh = w.checkout("fresh", "feat/fresh", hours(24));
    let stale = w.checkout("stale", "feat/stale", hours(3 * 24));
    w.pr("feat/fresh", PrState::Open);
    w.pr("feat/stale", PrState::Open);
    // A checkout with no PR at all (unknown counts as open), built 1 h ago.
    let unknown = w.checkout("unknown", "main", hours(1));

    let rec = w.run(false);
    assert_eq!(
        outcomes(&rec),
        vec![row("stale", "freed", "no build for 3 d")]
    );
    assert!(exists(&fresh) && exists(&unknown));
    assert!(!exists(&stale));
}

#[test]
fn a_target_in_a_live_sessions_folder_is_kept() {
    let mut w = World::new();
    let target = w.checkout("busy", "ticket/1", hours(10 * 24));
    w.pr("ticket/1", PrState::Merged);
    let procs = w.live_session_in(target.parent().unwrap());
    let rec = w.run_with(&procs, &FakeQueue(vec![]), false);
    assert!(rec.actions.is_empty(), "{:?}", rec.actions);
    assert!(exists(&target));
}

#[test]
fn the_in_use_check_runs_again_right_before_each_delete() {
    let mut w = World::new();
    let target = w.checkout("late", "ticket/2", hours(1));
    w.pr("ticket/2", PrState::Closed);
    let live = w.live_session_in(target.parent().unwrap());
    // Quiet when planning; the session shows up before the delete.
    let busy = live.0.borrow().front().cloned().unwrap();
    let procs = FakeProcs::new(vec![Some(vec!["1 /sbin/launchd".into()]), busy]);
    let rec = w.run_with(&procs, &FakeQueue(vec![]), false);
    assert_eq!(outcomes(&rec), vec![row("late", "skipped", "pr closed")]);
    assert!(exists(&target));
}

#[test]
fn a_failing_process_listing_deletes_nothing() {
    let mut w = World::new();
    let target = w.checkout("old", "ticket/3", hours(9 * 24));
    w.pr("ticket/3", PrState::Merged);
    let rec = w.run_with(&FakeProcs::new(vec![None]), &FakeQueue(vec![]), false);
    assert_eq!(rec.actions.len(), 1);
    assert_eq!(rec.actions[0].kind, "plan");
    assert_eq!(rec.actions[0].outcome, "failed");
    assert!(exists(&target));
}

#[test]
fn oldest_build_goes_first_and_guard_refusals_are_no_candidates() {
    let mut w = World::new();
    let newer = w.checkout("newer", "a", hours(5 * 24));
    let older = w.checkout("older", "b", hours(8 * 24));
    w.pr("a", PrState::Merged);
    // Not ignored by git: the Guard refuses it, so it is never planned.
    let tracked = w.checkout("tracked", "c", hours(9 * 24));
    fs::write(tracked.parent().unwrap().join(".gitignore"), "").unwrap();
    // A target/ with no Cargo.toml next to it is not a candidate.
    let loose = w.code.join("loose/target");
    fs::create_dir_all(&loose).unwrap();

    let rec = w.run(false);
    assert_eq!(
        outcomes(&rec),
        vec![
            row("older", "freed", "no build for 8 d"),
            row("newer", "freed", "no build for 5 d"),
        ]
    );
    assert!(!exists(&newer) && !exists(&older));
    assert!(exists(&tracked) && exists(&loose));
}

#[test]
fn a_dry_run_lists_every_candidate_with_size_and_reason_and_deletes_nothing() {
    let mut w = World::new();
    let merged = w.worktree("repo", "wt-repo-5", "ticket/5", hours(2));
    let stale = w.checkout("stale", "main", hours(6 * 24));
    w.pr("ticket/5", PrState::Merged);

    let rec = w.run(true);
    assert_eq!(
        outcomes(&rec),
        vec![
            row("stale", "dry-run", "no build for 6 d"),
            row("wt-repo-5", "dry-run", "pr merged"),
        ]
    );
    assert!(rec.actions.iter().all(|a| a.bytes >= 64 * 1024));
    assert!(exists(&merged.join("debug/deps/app")) && exists(&stale.join("debug/deps/app")));

    let text = format_actions(&rec, Path::new("/nowhere"));
    assert_eq!(text.lines().count(), 2, "{text}");
    assert!(text.contains("worktree-targets"), "{text}");
    assert!(
        text.contains("(pr merged)") && text.contains("(no build for 6 d)"),
        "{text}"
    );

    // The Run log carries the reasons too.
    let logged: RunRecord = serde_json::from_str(&w.log.last_lines(1).unwrap()[0]).unwrap();
    assert_eq!(outcomes(&logged), outcomes(&rec));
}

#[test]
fn checkouts_are_found_deep_but_symlinks_and_skipped_dirs_are_not_followed() {
    let w = World::new();
    // ~/code/<repo>/.claude/worktrees/<name>: depth 4.
    fs::create_dir_all(w.code.join("repo/.claude/worktrees")).unwrap();
    let deep = w.checkout("repo/.claude/worktrees/x", "z", hours(4 * 24));
    // Inside node_modules: never visited.
    let nm = w.checkout("web/node_modules/pkg", "z", hours(4 * 24));
    // A symlink to a checkout outside ~/code: never followed.
    let outside = w._tmp.path().canonicalize().unwrap().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("Cargo.toml"), "").unwrap();
    fs::create_dir_all(outside.join("target")).unwrap();
    std::os::unix::fs::symlink(&outside, w.code.join("link")).unwrap();

    let rec = w.run(false);
    assert_eq!(outcomes(&rec), vec![row("x", "freed", "no build for 4 d")]);
    assert!(!exists(&deep));
    assert!(exists(&nm) && exists(&outside.join("target")));
}
