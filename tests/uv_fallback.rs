//! The uv fallback, driven through whole Runs: fake uv, lsof and ps through
//! the CommandRunner, a fake notifier, and temp-dir state. uv is never run.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, SystemTime};

mod common;

use claude_janitor::bucket::Bucket;
use claude_janitor::clock::Clock;
use claude_janitor::command::{CmdOutput, CommandRunner, CommandSpec};
use claude_janitor::config::{Config, GB};
use claude_janitor::disk::DiskProbe;
use claude_janitor::guard::Guard;
use claude_janitor::notify::Notifier;
use claude_janitor::package_caches::{PackageCaches, UvFallback, UvSkipState, LSOF, PS};
use claude_janitor::runlog::{RunLog, RunRecord};
use claude_janitor::runner::{Runner, CAP_REACHED};

const UV_LOCK_HOLDER: u32 = 4242;

/// Free space in GB: each reading takes the next one, the last one repeats.
struct Probe(RefCell<VecDeque<f64>>);
impl DiskProbe for Probe {
    fn free_bytes(&self) -> io::Result<u64> {
        let mut q = self.0.borrow_mut();
        let gb = if q.len() > 1 {
            q.pop_front().unwrap()
        } else {
            q[0]
        };
        Ok((gb * GB) as u64)
    }
}

struct FakeClock;
impl Clock for FakeClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)
    }
}

/// uv: plain prune is in use unless `free`; `--force` succeeds. lsof and ps
/// answer from `lsof_out` and `ps_out`.
struct FakeCommands {
    plain_prune_free: bool,
    force_fails: bool,
    /// The plain prune is in use only on its first call.
    in_use_once: bool,
    /// The plain prune's second call is killed at its timeout.
    retry_killed: bool,
    lsof_out: Option<String>,
    ps_out: String,
    calls: RefCell<Vec<String>>,
}

fn ok(stdout: &str) -> io::Result<CmdOutput> {
    Ok(CmdOutput {
        status: Some(0),
        stdout: stdout.into(),
        ..Default::default()
    })
}

impl CommandRunner for FakeCommands {
    fn run(&self, spec: &CommandSpec) -> io::Result<CmdOutput> {
        self.calls.borrow_mut().push(spec.display());
        assert!(!spec.args.iter().any(|a| a == "clean"));
        match spec.program.as_str() {
            "uv" if spec.args.iter().any(|a| a == "--force") && self.force_fails => {
                Ok(CmdOutput {
                    status: Some(2),
                    stderr: "error: boom".into(),
                    ..Default::default()
                })
            }
            "uv" if spec.args.iter().any(|a| a == "--force") => ok(""),
            "uv" if self.plain_prune_free => ok(""),
            "uv" if self.in_use_once
                && self.calls.borrow().iter().filter(|c| *c == "uv cache prune").count() > 1 =>
            {
                Ok(CmdOutput {
                    status: (!self.retry_killed).then_some(0),
                    timed_out: self.retry_killed,
                    ..Default::default()
                })
            }
            "uv" => Ok(CmdOutput {
                status: None,
                stderr: "Cache is currently in-use, waiting for other uv processes to finish (use `--force` to override)".into(),
                aborted_on: Some("in-use".into()),
                ..Default::default()
            }),
            p if p == LSOF => match &self.lsof_out {
                Some(o) => ok(o),
                None => Err(io::Error::new(io::ErrorKind::NotFound, "no lsof")),
            },
            p if p == PS => ok(&self.ps_out),
            _ => ok(""),
        }
    }
}

#[derive(Clone, Default)]
struct Notes(Rc<RefCell<Vec<String>>>);
impl Notifier for Notes {
    fn notify(&self, _title: &str, message: &str) -> io::Result<()> {
        self.0.borrow_mut().push(message.into());
        Ok(())
    }
}

struct World {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    config: Config,
    notes: Notes,
    /// The probe's readings, in GB.
    free: Vec<f64>,
}

impl World {
    fn new() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let config = Config {
            buckets: vec!["package-caches".into()],
            ..Config::default()
        };
        World {
            _tmp: tmp,
            base,
            config,
            notes: Notes::default(),
            free: vec![10.0],
        }
    }

    fn state(&self) -> PathBuf {
        self.base.join("logs/uv-skips.json")
    }

    fn log(&self) -> RunLog {
        RunLog::new(self.base.join("logs/runs.jsonl"))
    }

    /// One real Run with these fake commands; returns the uv action's
    /// (outcome, detail) and the commands run.
    fn run(&self, cmds: FakeCommands) -> (String, Option<String>, Vec<String>) {
        let home = self.base.join("home");
        let guard = Guard::builtin(&home, &self.base.join("tmp"), 501);
        let log = self.log();
        let bucket =
            PackageCaches::new(home.join("Library/Caches/pip")).with_uv_fallback(UvFallback {
                lock: home.join(".cache/uv/.lock"),
                state: self.state(),
                notifier: Box::new(self.notes.clone()),
            });
        let buckets: Vec<Box<dyn Bucket>> = vec![Box::new(bucket)];
        let in_use = common::quiet_in_use(self.base.join("tmp/claude-501"));
        let probe = Probe(RefCell::new(self.free.iter().copied().collect()));
        let runner = Runner {
            config: &self.config,
            probe: &probe,
            clock: &FakeClock,
            guard: &guard,
            commands: &cmds,
            in_use: &in_use,
            buckets,
            log: &log,
            lock_path: self.base.join("logs/run.lock"),
        };
        let rec: RunRecord = runner.run(false).unwrap();
        drop(runner);
        let uv = rec
            .actions
            .iter()
            .find(|a| a.command.as_deref() == Some("uv cache prune"))
            .expect("uv action logged");
        (
            uv.outcome.clone(),
            uv.detail.clone(),
            cmds.calls.into_inner(),
        )
    }
}

/// A process table: `ps -o pid=,ppid=,etime=,command=` rows.
fn ps(rows: &[(u32, u32, &str, &str)]) -> String {
    rows.iter()
        .map(|(pid, ppid, etime, cmd)| format!("{pid:>6} {ppid:>6} {etime:>11} {cmd}\n"))
        .collect()
}

fn in_use(lsof: &str, ps_out: String) -> FakeCommands {
    FakeCommands {
        plain_prune_free: false,
        force_fails: false,
        in_use_once: false,
        retry_killed: false,
        lsof_out: Some(lsof.into()),
        ps_out,
        calls: RefCell::default(),
    }
}

/// An `ableton-mcp` server started by uvx 2 h ago holds the lock (the python
/// child, as uv's lock fd is inherited).
fn old_uvx_table() -> String {
    ps(&[
        (1, 0, "10-00:00:00", "/sbin/launchd"),
        (900, 1, "02:00:05", "/opt/homebrew/bin/uvx ableton-mcp"),
        (
            UV_LOCK_HOLDER,
            900,
            "02:00:04",
            "/Users/e/.cache/uv/archive-v0/x/bin/python ableton-mcp",
        ),
    ])
}

fn uv_sync_table() -> String {
    ps(&[
        (1, 0, "10-00:00:00", "/sbin/launchd"),
        (700, 1, "1-01:00:00", "-zsh"),
        (UV_LOCK_HOLDER, 700, "45:00", "/opt/homebrew/bin/uv sync"),
    ])
}

const FORCED: &str = "uv cache prune --force";

#[test]
fn lock_held_only_by_an_old_uvx_server_forces_the_prune() {
    let w = World::new();
    let (outcome, detail, calls) = w.run(in_use("4242\n", old_uvx_table()));
    assert_eq!(outcome, "freed", "{detail:?}");
    assert!(calls.iter().any(|c| c == FORCED), "{calls:?}");
    assert!(w.notes.0.borrow().is_empty());
    // The Run log shows that it went past the lock, and whose lock it was.
    let detail = detail.unwrap_or_default();
    assert!(
        detail.contains("forced past idle uvx holders")
            && detail.contains("pid 4242")
            && detail.contains(FORCED),
        "{detail}"
    );
}

#[test]
fn a_failing_force_names_the_holders_and_counts_toward_the_alert() {
    let mut w = World::new();
    w.config.uv_alert_after_runs = 2;
    let failing = || FakeCommands {
        force_fails: true,
        ..in_use("4242\n", old_uvx_table())
    };
    let (outcome, detail, _) = w.run(failing());
    assert_eq!(outcome, "failed");
    let detail = detail.unwrap();
    assert!(detail.contains("forced past idle uvx holders") && detail.contains("pid 4242"));
    w.run(failing());
    assert_eq!(w.notes.0.borrow().len(), 1);
}

#[test]
fn a_lock_released_before_lookup_retries_the_plain_prune() {
    let w = World::new();
    let cmds = FakeCommands {
        in_use_once: true,
        ..in_use("", old_uvx_table())
    };
    let (outcome, _, calls) = w.run(cmds);
    assert_eq!(outcome, "freed");
    assert!(!calls.iter().any(|c| c == FORCED), "{calls:?}");
    assert_eq!(UvSkipState::load(&w.state()).skipped_runs, 0);
}

#[test]
fn a_retry_killed_at_its_timeout_counts_what_it_freed() {
    // Free space goes from 10 to 40 GB around the uv action.
    let mut w = World::new();
    w.free = vec![10.0, 10.0, 40.0];
    let (outcome, detail, _) = w.run(FakeCommands {
        in_use_once: true,
        retry_killed: true,
        ..in_use("", old_uvx_table())
    });
    // It ran, so it is no skip, which would count nothing toward the cap.
    assert_eq!(outcome, "failed");
    assert!(detail.unwrap().contains("timed out"));
    let line = w.log().last_lines(1).unwrap().remove(0);
    let rec: RunRecord = serde_json::from_str(&line).unwrap();
    assert_eq!(rec.freed_total, (30.0 * GB) as u64);
    assert_eq!(rec.stop_reason, CAP_REACHED);
    assert_eq!(UvSkipState::load(&w.state()).skipped_runs, 1);
}

#[test]
fn lock_held_by_uv_sync_is_skipped_without_force() {
    let w = World::new();
    let (outcome, detail, calls) = w.run(in_use("4242\n", uv_sync_table()));
    assert_eq!(outcome, "skipped");
    assert!(!calls.iter().any(|c| c == FORCED), "{calls:?}");
    let detail = detail.unwrap();
    assert!(detail.contains("not forced"), "{detail}");
    assert!(
        detail.contains("pid 4242") && detail.contains("uv sync"),
        "{detail}"
    );
}

#[test]
fn a_young_uvx_holder_is_not_forced() {
    let w = World::new();
    let table = ps(&[
        (1, 0, "10-00:00:00", "/sbin/launchd"),
        (900, 1, "05:00", "uvx some-mcp"),
        (UV_LOCK_HOLDER, 900, "04:59", "python some-mcp"),
    ]);
    let (outcome, _, calls) = w.run(in_use("4242\n", table));
    assert_eq!(outcome, "skipped");
    assert!(!calls.iter().any(|c| c == FORCED), "{calls:?}");
}

#[test]
fn one_uv_install_among_old_uvx_holders_blocks_the_force() {
    let w = World::new();
    let mut table = old_uvx_table();
    // A `uv pip install` started from inside a uvx server is still an install.
    table.push_str(&ps(&[(5000, 900, "20:00", "uv pip install numpy")]));
    let (outcome, _, calls) = w.run(in_use("4242\n5000\n", table));
    assert_eq!(outcome, "skipped");
    assert!(!calls.iter().any(|c| c == FORCED), "{calls:?}");
}

#[test]
fn an_unreadable_holder_row_blocks_the_force() {
    // #33: the second holder's etime overflows u64. Its row must not be taken
    // as an exited process, or the prune would be forced past it.
    let w = World::new();
    let mut table = old_uvx_table();
    table.push_str(&ps(&[(5000, 1, "307445734561825861:0:0", "uv sync")]));
    let (outcome, detail, calls) = w.run(in_use("4242\n5000\n", table));
    assert_eq!(outcome, "skipped");
    assert!(detail.unwrap().contains("5000 unreadable"));
    assert!(!calls.iter().any(|c| c == FORCED), "{calls:?}");
}

#[test]
fn a_failed_holder_lookup_skips_without_force() {
    let w = World::new();
    let mut cmds = in_use("", old_uvx_table());
    cmds.lsof_out = None;
    let (outcome, detail, calls) = w.run(cmds);
    assert_eq!(outcome, "skipped");
    assert!(detail.unwrap().contains("lsof failed"));
    assert!(!calls.iter().any(|c| c == FORCED), "{calls:?}");
    // No holder listed at all: also no force.
    let (outcome, _, calls) = w.run(in_use("", old_uvx_table()));
    assert_eq!(outcome, "skipped");
    assert!(!calls.iter().any(|c| c == FORCED), "{calls:?}");
}

#[test]
fn three_skipped_runs_notify_once_and_a_prune_resets_the_count() {
    let w = World::new();
    for _ in 0..2 {
        assert_eq!(w.run(in_use("4242\n", uv_sync_table())).0, "skipped");
    }
    assert!(w.notes.0.borrow().is_empty());
    assert_eq!(UvSkipState::load(&w.state()).skipped_runs, 2);

    // Third and fourth skipped Runs: exactly one notification, naming the holder.
    w.run(in_use("4242\n", uv_sync_table()));
    w.run(in_use("4242\n", uv_sync_table()));
    {
        let notes = w.notes.0.borrow();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("3 Runs"), "{}", notes[0]);
        assert!(notes[0].contains("pid 4242") && notes[0].contains("uv sync"));
    }

    // A successful prune resets the count.
    let free = FakeCommands {
        plain_prune_free: true,
        force_fails: false,
        in_use_once: false,
        retry_killed: false,
        lsof_out: None,
        ps_out: String::new(),
        calls: RefCell::default(),
    };
    assert_eq!(w.run(free).0, "freed");
    assert_eq!(UvSkipState::load(&w.state()), UvSkipState::default());

    // So a new streak of three notifies again, once.
    for _ in 0..3 {
        w.run(in_use("4242\n", uv_sync_table()));
    }
    assert_eq!(w.notes.0.borrow().len(), 2);
}

#[test]
fn a_forced_prune_also_resets_the_count() {
    let w = World::new();
    for _ in 0..2 {
        w.run(in_use("4242\n", uv_sync_table()));
    }
    assert_eq!(w.run(in_use("4242\n", old_uvx_table())).0, "freed");
    assert_eq!(UvSkipState::load(&w.state()).skipped_runs, 0);
    w.run(in_use("4242\n", uv_sync_table()));
    assert!(w.notes.0.borrow().is_empty());
}

#[test]
fn the_alert_threshold_comes_from_config() {
    let mut w = World::new();
    w.config.uv_alert_after_runs = 1;
    w.run(in_use("4242\n", uv_sync_table()));
    assert_eq!(w.notes.0.borrow().len(), 1);
}
