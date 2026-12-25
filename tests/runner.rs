//! Runner tests at the spec's seam: fake disk probe, fake commands, fake
//! clock, and temp-dir fixtures standing in for the home dir. No test touches
//! real caches, the real home dir, or /tmp outside `tempfile` dirs.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

mod common;

use claude_janitor::bucket::{Action, Bucket, Ctx, Freed};
use claude_janitor::clock::Clock;
use claude_janitor::command::{CmdOutput, CommandRunner, CommandSpec};
use claude_janitor::config::{Config, GB};
use claude_janitor::disk::DiskProbe;
use claude_janitor::guard::{allocated, Guard};
use claude_janitor::lock::RunLock;
use claude_janitor::notify::message_for;
use claude_janitor::package_caches::PackageCaches;
use claude_janitor::report::format_report;
use claude_janitor::runlog::{RunLog, RunRecord, STATUS_COMPLETED, STATUS_OVERLAPPING};
use claude_janitor::runner::{
    floor_unreachable, Runner, ABOVE_FLOOR, CAP_REACHED, EXHAUSTED, FLOOR_REACHED,
};

const NOW: u64 = 1_800_000_000;
const DAY: u64 = 24 * 3600;
/// The commands of a Run that gets past the package caches.
const UV_THEN_NPM: [&str; 3] = ["uv cache prune", "npm config get cache", "npm cache verify"];

/// Free space shared between the fake probe and the fake commands.
#[derive(Clone, Default)]
struct Disk(Rc<Cell<u64>>);

struct FakeProbe {
    disk: Disk,
    /// Scripted readings consumed first; then the shared value.
    script: RefCell<VecDeque<u64>>,
}

impl DiskProbe for FakeProbe {
    fn free_bytes(&self) -> io::Result<u64> {
        if let Some(v) = self.script.borrow_mut().pop_front() {
            self.disk.0.set(v);
        }
        Ok(self.disk.0.get())
    }
}

/// What a fake program does when run.
#[derive(Clone)]
enum Behaviour {
    Frees(u64),
    Exits(i32, &'static str),
    /// Finds its cache in use, while another program frees this much.
    InUse(u64),
    NotFound,
    /// Killed at its timeout after freeing this much.
    TimesOutAfterFreeing(u64),
    /// Removes a file, while another program frees this much.
    Removes {
        file: PathBuf,
        others_free: u64,
        killed: bool,
    },
}

struct FakeCommands {
    disk: Disk,
    behaviour: HashMap<String, Behaviour>,
    /// What `npm config get cache` prints; `None` makes it fail.
    npm_cache: Option<PathBuf>,
    calls: RefCell<Vec<String>>,
}

impl CommandRunner for FakeCommands {
    fn run(&self, spec: &CommandSpec) -> io::Result<CmdOutput> {
        self.calls.borrow_mut().push(spec.display());
        assert!(!spec.args.iter().any(|a| a == "--force" || a == "clean"));
        let ok = CmdOutput {
            status: Some(0),
            ..Default::default()
        };
        if spec.args == ["config", "get", "cache"] {
            return Ok(match &self.npm_cache {
                Some(dir) => CmdOutput {
                    stdout: format!("{}\n", dir.display()),
                    ..ok
                },
                None => CmdOutput {
                    status: Some(1),
                    ..ok
                },
            });
        }
        match self
            .behaviour
            .get(&spec.program)
            .cloned()
            .unwrap_or(Behaviour::Frees(0))
        {
            Behaviour::Frees(n) => {
                self.disk.0.set(self.disk.0.get() + n);
                Ok(ok)
            }
            Behaviour::Exits(code, err) => Ok(CmdOutput {
                status: Some(code),
                stderr: err.into(),
                ..Default::default()
            }),
            Behaviour::InUse(others_free) => {
                self.disk.0.set(self.disk.0.get() + others_free);
                Ok(CmdOutput {
                    status: None,
                    stderr: "Cache is currently in-use, waiting for other uv processes to finish or use `--force` to override".into(),
                    aborted_on: Some("in-use".into()),
                    ..Default::default()
                })
            }
            Behaviour::NotFound => Err(io::Error::new(io::ErrorKind::NotFound, "not found")),
            Behaviour::TimesOutAfterFreeing(n) => {
                self.disk.0.set(self.disk.0.get() + n);
                Ok(CmdOutput {
                    status: None,
                    timed_out: true,
                    ..Default::default()
                })
            }
            Behaviour::Removes {
                file,
                others_free,
                killed,
            } => {
                fs::remove_file(file)?;
                self.disk.0.set(self.disk.0.get() + others_free);
                Ok(CmdOutput {
                    status: (!killed).then_some(0),
                    timed_out: killed,
                    ..Default::default()
                })
            }
        }
    }
}

struct FakeClock;
impl Clock for FakeClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(NOW)
    }
}

struct World {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    pip: PathBuf,
    guard: Guard,
    log: RunLog,
    lock: PathBuf,
    disk: Disk,
    script: Vec<u64>,
    config: Config,
    behaviour: HashMap<String, Behaviour>,
    npm_cache: Option<PathBuf>,
}

fn gb(n: f64) -> u64 {
    (n * GB) as u64
}

impl World {
    fn new(free: u64) -> World {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let home = base.join("home");
        let pip = home.join("Library/Caches/pip");
        fs::create_dir_all(&pip).unwrap();
        fs::create_dir_all(home.join(".cache/uv")).unwrap();
        let guard = Guard::builtin(&home, &base.join("tmp"), 501);
        let logs = home.join("Library/Logs/claude-janitor");
        let disk = Disk::default();
        disk.0.set(free);
        World {
            log: RunLog::new(logs.join("runs.jsonl")),
            lock: logs.join("run.lock"),
            _tmp: tmp,
            home,
            pip,
            guard,
            disk,
            script: Vec::new(),
            config: Config::default(),
            behaviour: HashMap::new(),
            npm_cache: None,
        }
    }

    /// A pip cache file of `kib` KiB, `age_days` old.
    fn pip_file(&self, rel: &str, kib: usize, age_days: u64) -> PathBuf {
        let p = self.pip.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, vec![9u8; kib * 1024]).unwrap();
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(NOW - age_days * DAY);
        fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        p
    }

    fn run_with(
        &self,
        buckets: Vec<Box<dyn Bucket + '_>>,
        dry_run: bool,
    ) -> (RunRecord, Vec<String>) {
        let probe = FakeProbe {
            disk: self.disk.clone(),
            script: RefCell::new(self.script.iter().copied().collect()),
        };
        let commands = FakeCommands {
            disk: self.disk.clone(),
            behaviour: self.behaviour.clone(),
            npm_cache: self.npm_cache.clone(),
            calls: RefCell::new(Vec::new()),
        };
        let in_use = common::quiet_in_use(self.home.join("no-sessions"));
        let runner = Runner {
            config: &self.config,
            probe: &probe,
            clock: &FakeClock,
            guard: &self.guard,
            commands: &commands,
            in_use: &in_use,
            buckets,
            log: &self.log,
            lock_path: self.lock.clone(),
        };
        let rec = runner.run(dry_run).unwrap();
        let calls = commands.calls.borrow().clone();
        (rec, calls)
    }

    fn run(&self, dry_run: bool) -> (RunRecord, Vec<String>) {
        self.run_with(vec![Box::new(PackageCaches::new(&self.pip))], dry_run)
    }

    fn logged(&self) -> Vec<RunRecord> {
        self.log
            .last_lines(100)
            .unwrap()
            .iter()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

fn outcomes(rec: &RunRecord) -> Vec<(String, String)> {
    rec.actions
        .iter()
        .map(|a| {
            let what = a.command.clone().unwrap_or_else(|| {
                a.path
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into()
            });
            (what, a.outcome.clone())
        })
        .collect()
}

fn exists(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

#[test]
fn at_or_above_the_floor_a_run_does_nothing() {
    let w = World::new(gb(60.0));
    let old = w.pip_file("http-v2/a/old", 64, 90);
    let (rec, calls) = w.run(false);
    assert_eq!(rec.status, STATUS_COMPLETED);
    assert_eq!(rec.stop_reason, ABOVE_FLOOR);
    assert!(rec.actions.is_empty());
    assert!(calls.is_empty());
    assert!(exists(&old));
    assert_eq!(w.logged(), vec![rec]);
}

#[test]
fn below_the_floor_works_through_the_caches_until_the_floor() {
    let mut w = World::new(gb(30.0));
    // uv frees 35 GB: the floor (60) is reached, nothing else runs.
    w.behaviour.insert("uv".into(), Behaviour::Frees(gb(35.0)));
    w.config.per_run_cap_gb = 50.0;
    let old = w.pip_file("http-v2/a/old", 64, 90);
    let (rec, calls) = w.run(false);
    assert_eq!(calls, vec!["uv cache prune"]);
    assert_eq!(rec.stop_reason, FLOOR_REACHED);
    assert_eq!(rec.freed_total, gb(35.0));
    assert_eq!(rec.free_after, Some(gb(65.0)));
    assert_eq!(rec.freed_by_bucket["package-caches"], gb(35.0));
    assert_eq!(rec.actions[0].free_delta, Some(gb(35.0) as i64));
    assert!(exists(&old));
}

#[test]
fn a_command_that_overshoots_the_cap_ends_the_run() {
    let mut w = World::new(gb(10.0));
    w.behaviour.insert("uv".into(), Behaviour::Frees(gb(25.0)));
    let old = w.pip_file("http-v2/a/old", 64, 90);
    let (rec, calls) = w.run(false);
    assert_eq!(calls, vec!["uv cache prune"]);
    assert_eq!(rec.stop_reason, CAP_REACHED);
    assert_eq!(rec.freed_total, gb(25.0));
    assert_eq!(rec.actions.len(), 1);
    assert!(exists(&old));
}

#[test]
fn path_actions_stop_at_the_cap() {
    let mut w = World::new(gb(10.0));
    let a = w.pip_file("http-v2/a/a", 64, 90);
    let b = w.pip_file("http-v2/b/b", 64, 80);
    let c = w.pip_file("wheels/c/c", 64, 70);
    let young = w.pip_file("wheels/d/young", 64, 5);
    let size = fs::metadata(&a)
        .map(|m| claude_janitor::guard::allocated(&m))
        .unwrap();
    // Room for exactly two files.
    w.config.per_run_cap_gb = (2 * size) as f64 / GB;
    let (rec, calls) = w.run(false);
    assert_eq!(calls, UV_THEN_NPM);
    assert_eq!(rec.stop_reason, CAP_REACHED);
    assert_eq!(rec.freed_total, 2 * size);
    // Oldest first.
    assert!(!exists(&a));
    assert!(!exists(&b));
    assert!(exists(&c));
    assert!(exists(&young));
}

#[test]
fn an_item_bigger_than_the_cap_holds_up_nothing_and_still_warns() {
    let mut w = World::new(gb(10.0));
    let big = w.pip_file("http-v2/a/big", 256, 90);
    let small = w.pip_file("http-v2/b/small", 64, 80);
    w.config.per_run_cap_gb = (128 * 1024) as f64 / GB;
    for (dry_run, small_one) in [(true, "dry-run"), (false, "freed")] {
        let (rec, _) = w.run(dry_run);
        assert_eq!(
            outcomes(&rec)[2..],
            [
                ("big".into(), "skipped".into()),
                ("small".into(), small_one.into())
            ]
        );
        let skipped = &rec.actions[2];
        assert_eq!(skipped.bytes, 0);
        let why = skipped.detail.as_deref().unwrap();
        assert!(why.contains("bigger than the whole"), "{why}");
        assert_eq!(rec.stop_reason, "only items bigger than the cap left");
        // No Run can ever take it, so the low-disk warning has to go out.
        assert_eq!(floor_unreachable(&rec), !dry_run);
    }
    assert!(exists(&big));
    assert!(!exists(&small));
}

#[test]
fn an_item_too_big_for_the_rest_of_the_cap_goes_in_the_next_run() {
    let mut w = World::new(gb(10.0));
    let a = w.pip_file("http-v2/a/a", 64, 90);
    let b = w.pip_file("http-v2/b/b", 128, 80);
    let c = w.pip_file("wheels/c/c", 64, 70);
    w.config.per_run_cap_gb = (160 * 1024) as f64 / GB;
    let (rec, _) = w.run(false);
    assert!(!exists(&a));
    // a and b together pass the cap. c would still fit, but it is not its turn.
    assert!(exists(&b) && exists(&c), "{:?}", outcomes(&rec));
    // The next Run starts with a whole cap: nothing to warn about yet.
    assert_eq!(rec.stop_reason, CAP_REACHED);
    assert!(!floor_unreachable(&rec));
    w.run(false);
    assert!(!exists(&b));
}

#[test]
fn no_later_bucket_goes_before_an_item_that_waits_for_the_next_run() {
    let w = World::new(gb(10.0));
    let targets = common::Items("worktree-targets", vec![gb(12.0), gb(10.0)]);
    let models = common::Items("model-caches", vec![gb(3.5)]);
    let (rec, _) = w.run_with(vec![Box::new(targets), Box::new(models)], false);
    // 8 GB of the cap are left. The model would fit, but it costs more to get
    // back than the `target/` the next Run takes.
    let freed = BTreeMap::from([("worktree-targets".into(), gb(12.0))]);
    assert_eq!(rec.freed_by_bucket, freed);
    assert_eq!(rec.stop_reason, CAP_REACHED);
}

#[test]
fn no_command_runs_after_an_item_that_waits_for_the_next_run() {
    let mut w = World::new(gb(10.0));
    w.behaviour.insert("uv".into(), Behaviour::Frees(gb(25.0)));
    let scratch = common::Items("session-scratch", vec![gb(12.0), gb(10.0)]);
    let caches = PackageCaches::new(&w.pip);
    let (rec, calls) = w.run_with(vec![Box::new(scratch), Box::new(caches)], false);
    // What a command frees is known only afterwards: uv would take this Run
    // to 37 GB.
    assert!(calls.is_empty(), "{calls:?}");
    assert_eq!(rec.freed_total, gb(12.0));
    assert_eq!(rec.stop_reason, CAP_REACHED);
}

#[test]
fn path_actions_stop_at_the_floor() {
    let mut w = World::new(gb(10.0));
    let a = w.pip_file("http-v2/a/a", 64, 90);
    let b = w.pip_file("http-v2/b/b", 64, 80);
    // Probe readings: initial, around uv, around npm, around a; then the
    // floor shows as reached before b.
    w.script = vec![
        gb(10.0),
        gb(10.0),
        gb(10.0),
        gb(10.0),
        gb(10.0),
        gb(10.0),
        gb(60.0),
    ];
    let (rec, _) = w.run(false);
    assert_eq!(rec.stop_reason, FLOOR_REACHED);
    assert!(!exists(&a));
    assert!(exists(&b));
}

#[test]
fn pip_files_younger_than_30_days_are_kept() {
    let w = World::new(gb(10.0));
    let old = w.pip_file("http-v2/a/old", 64, 31);
    let young = w.pip_file("http-v2/a/young", 64, 29);
    let (rec, _) = w.run(false);
    assert_eq!(rec.stop_reason, EXHAUSTED);
    assert!(!exists(&old));
    assert!(exists(&young));
    let size = rec.actions[2].bytes;
    assert!(size >= 64 * 1024);
    assert_eq!(rec.freed_total, size);
}

#[test]
fn dry_run_deletes_nothing_and_logs_the_plan() {
    let w = World::new(gb(10.0));
    let old = w.pip_file("http-v2/a/old", 64, 90);
    let other = w.pip_file("wheels/b/other", 128, 60);
    let snapshot = |p: &Path| fs::read(p).unwrap();
    let before = (snapshot(&old), snapshot(&other));
    let (rec, calls) = w.run(true);
    assert!(calls.is_empty(), "dry run ran commands: {calls:?}");
    assert_eq!(before, (snapshot(&old), snapshot(&other)));
    assert!(rec.dry_run);
    assert_eq!(
        outcomes(&rec),
        vec![
            ("uv cache prune".into(), "dry-run".into()),
            ("npm cache verify".into(), "dry-run".into()),
            ("old".into(), "dry-run".into()),
            ("other".into(), "dry-run".into()),
        ]
    );
    assert!(rec.freed_total >= 192 * 1024);
    let logged = w.logged();
    assert_eq!(logged.len(), 1);
    assert!(logged[0].dry_run);
    assert!(logged[0].actions.iter().all(|a| a.outcome == "dry-run"));
}

#[test]
fn a_dry_run_above_the_floor_lists_what_one_run_could_free() {
    let mut w = World::new(gb(100.0));
    let a = w.pip_file("http-v2/a/a", 64, 90);
    let b = w.pip_file("http-v2/b/b", 64, 80);
    w.pip_file("wheels/c/c", 64, 70);
    let size = fs::metadata(&a)
        .map(|m| claude_janitor::guard::allocated(&m))
        .unwrap();
    // Room for two of the three files: the cap ends the list as it ends a Run.
    w.config.per_run_cap_gb = (2 * size) as f64 / GB;
    let (rec, calls) = w.run(true);
    assert!(calls.is_empty(), "dry run ran commands: {calls:?}");
    let planned: Vec<String> = outcomes(&rec)
        .into_iter()
        .filter(|(_, outcome)| outcome == "dry-run")
        .map(|(what, _)| what)
        .collect();
    assert_eq!(planned, ["uv cache prune", "npm cache verify", "a", "b"]);
    assert_eq!(rec.freed_total, 2 * size);
    assert!(exists(&a) && exists(&b));
    // A real Run would change nothing now, and the log and `report` say so.
    assert_eq!(rec.stop_reason, ABOVE_FLOOR);
    assert_eq!(rec.free_after, Some(gb(100.0)));
    let text = format_report(&w.log.last_lines(1).unwrap());
    assert!(
        text.contains("free 100.0 GB -> 100.0 GB  would free 0.0 GB if below the Floor"),
        "{text}"
    );
}

#[test]
fn an_overlapping_run_is_skipped_and_logged() {
    let w = World::new(gb(10.0));
    let old = w.pip_file("http-v2/a/old", 64, 90);
    let held = RunLock::try_acquire(&w.lock).unwrap().expect("first lock");
    let (rec, calls) = w.run(false);
    assert_eq!(rec.status, STATUS_OVERLAPPING);
    assert!(rec.actions.is_empty());
    assert!(calls.is_empty());
    assert!(exists(&old));
    assert_eq!(w.logged()[0].status, "skipped: overlapping");
    drop(held);
    // Once released, the next Run proceeds.
    let (rec, _) = w.run(false);
    assert_eq!(rec.status, STATUS_COMPLETED);
    assert!(!exists(&old));
}

#[test]
fn a_failing_command_is_logged_and_the_run_continues() {
    let mut w = World::new(gb(10.0));
    w.behaviour
        .insert("npm".into(), Behaviour::Exits(1, "npm ERR! verify failed"));
    w.behaviour.insert("uv".into(), Behaviour::NotFound);
    let old = w.pip_file("http-v2/a/old", 64, 90);
    let (rec, calls) = w.run(false);
    assert_eq!(calls, UV_THEN_NPM);
    assert_eq!(
        outcomes(&rec),
        vec![
            ("uv cache prune".into(), "failed".into()),
            ("npm cache verify".into(), "failed".into()),
            ("old".into(), "freed".into()),
        ]
    );
    assert!(rec.actions[1]
        .detail
        .as_deref()
        .unwrap()
        .contains("verify failed"));
    assert!(rec.actions[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("could not start uv"));
    assert!(!exists(&old));
}

#[test]
fn uv_cache_in_use_is_skipped() {
    let mut w = World::new(gb(10.0));
    // Another program frees 3 GB while uv waits: that is not uv's doing.
    w.behaviour.insert("uv".into(), Behaviour::InUse(gb(3.0)));
    let (rec, calls) = w.run(false);
    assert_eq!(calls, UV_THEN_NPM);
    assert_eq!(rec.actions[0].outcome, "skipped");
    assert_eq!(rec.actions[0].bytes, 0);
    assert_eq!(rec.actions[0].free_delta, Some(gb(3.0) as i64));
    assert_eq!(rec.freed_total, 0);
    assert_eq!(message_for(&rec), None, "nothing was freed to notify about");
}

/// An npm cache with 256 KiB of garbage and 64 KiB still wanted; returns the
/// garbage file and its size on disk.
fn npm_garbage(w: &mut World) -> (PathBuf, u64) {
    let content = w.home.join(".npm/_cacache/content-v2/sha512/ab");
    fs::create_dir_all(&content).unwrap();
    fs::write(content.join("wanted"), vec![9u8; 64 * 1024]).unwrap();
    let garbage = content.join("garbage");
    fs::write(&garbage, vec![9u8; 256 * 1024]).unwrap();
    w.npm_cache = Some(w.home.join(".npm"));
    let size = allocated(&fs::metadata(&garbage).unwrap());
    (garbage, size)
}

#[test]
fn npm_is_counted_by_what_its_own_folder_lost() {
    // Killed at its timeout or not, whatever free space did meanwhile.
    for killed in [false, true] {
        let mut w = World::new(gb(10.0));
        let (file, size) = npm_garbage(&mut w);
        w.behaviour.insert(
            "npm".into(),
            Behaviour::Removes {
                file,
                others_free: gb(3.0),
                killed,
            },
        );
        let (rec, _) = w.run(false);
        let npm = &rec.actions[1];
        assert_eq!(npm.command.as_deref(), Some("npm cache verify"));
        assert_eq!(npm.outcome, if killed { "failed" } else { "freed" });
        assert_eq!(npm.bytes, size);
        assert_eq!(npm.free_delta, Some(gb(3.0) as i64));
        assert_eq!(rec.freed_total, size);
    }
}

#[test]
fn a_command_counted_by_free_space_says_so() {
    let mut w = World::new(gb(10.0));
    w.behaviour.insert("uv".into(), Behaviour::Frees(gb(2.0)));
    // npm doesn't say where its cache is, so it can't be measured.
    w.behaviour.insert("npm".into(), Behaviour::Frees(gb(1.0)));
    let (rec, _) = w.run(false);
    for (action, bytes) in rec.actions.iter().zip([gb(2.0), gb(1.0)]) {
        assert_eq!(action.outcome, "freed");
        assert_eq!(action.bytes, bytes);
        assert_eq!(
            action.detail.as_deref(),
            Some("counted as the change in free space")
        );
    }
}

#[test]
fn a_refused_path_is_logged_and_left_alone() {
    let w = World::new(gb(10.0));
    // A pip "cache entry" that is really a git checkout.
    let repo = w.pip.join("http-v2/repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let inside = w.pip_file("http-v2/repo/file", 64, 90);
    let old = w.pip_file("http-v2/a/old", 64, 91);
    let (rec, _) = w.run(false);
    let o = outcomes(&rec);
    assert!(o.contains(&("file".into(), "refused".into())), "{o:?}");
    assert!(o.contains(&("old".into(), "freed".into())), "{o:?}");
    assert!(exists(&inside));
    assert!(!exists(&old));
}

/// A Bucket whose plan fails.
struct BrokenBucket;
impl Bucket for BrokenBucket {
    fn name(&self) -> &'static str {
        "broken"
    }
    fn plan(&self, _: &Ctx) -> anyhow::Result<Vec<Action>> {
        anyhow::bail!("cannot list")
    }
    fn apply(&self, _: &Action, _: &Ctx) -> Freed {
        unreachable!()
    }
}

#[test]
fn a_failing_bucket_plan_is_logged_and_the_next_bucket_runs() {
    let w = World::new(gb(10.0));
    let old = w.pip_file("http-v2/a/old", 64, 90);
    let (rec, _) = w.run_with(
        vec![Box::new(BrokenBucket), Box::new(PackageCaches::new(&w.pip))],
        false,
    );
    assert_eq!(rec.actions[0].bucket, "broken");
    assert_eq!(rec.actions[0].kind, "plan");
    assert_eq!(rec.actions[0].outcome, "failed");
    assert!(!exists(&old));
}

#[test]
fn report_shows_the_last_runs() {
    let mut w = World::new(gb(10.0));
    w.behaviour.insert("uv".into(), Behaviour::Frees(gb(5.0)));
    w.run(false);
    w.disk.0.set(gb(70.0));
    w.run(false);
    let lines = w.log.last_lines(10).unwrap();
    assert_eq!(lines.len(), 2);
    let text = format_report(&lines);
    let rows: Vec<&str> = text.lines().collect();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].contains("free 10.0 GB -> 15.0 GB"), "{text}");
    assert!(
        rows[0].contains("freed 5.0 GB [package-caches 5.0 GB]"),
        "{text}"
    );
    assert!(rows[1].contains("above floor"), "{text}");
    // report --json prints the raw lines; they parse back.
    let last_one = w.log.last_lines(1).unwrap();
    let r: RunRecord = serde_json::from_str(&last_one[0]).unwrap();
    assert_eq!(r.stop_reason, ABOVE_FLOOR);
    assert!(w.home.exists());
}

#[test]
fn a_command_killed_at_its_timeout_still_counts_toward_the_cap() {
    let mut w = World::new(gb(10.0));
    w.behaviour
        .insert("uv".into(), Behaviour::TimesOutAfterFreeing(gb(30.0)));
    let old = w.pip_file("http-v2/a/old", 64, 90);
    let (rec, calls) = w.run(false);
    assert_eq!(calls, vec!["uv cache prune"]);
    assert_eq!(rec.actions[0].outcome, "failed");
    assert_eq!(rec.actions[0].bytes, gb(30.0));
    assert_eq!(rec.stop_reason, CAP_REACHED);
    assert!(exists(&old));
}

#[test]
fn dry_run_shows_what_the_guard_would_refuse() {
    let w = World::new(gb(10.0));
    let repo = w.pip.join("http-v2/repo");
    fs::create_dir_all(repo.join(".git")).unwrap();
    let inside = w.pip_file("http-v2/repo/file", 64, 90);
    let (rec, calls) = w.run(true);
    assert!(calls.is_empty());
    let o = outcomes(&rec);
    assert!(o.contains(&("file".into(), "refused".into())), "{o:?}");
    assert!(exists(&inside));
}
