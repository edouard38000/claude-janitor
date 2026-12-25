//! Unreachable Floor tests: a whole Run below the Floor with nothing to clean,
//! then the end-of-Run hook, against a temp dir standing in for HOME. The scan
//! is the real parallel-disk-usage one over that temp dir; the notifier, disk
//! probe, clock and commands are fakes. Nothing scans the real home dir.

use std::cell::{Cell, RefCell};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

mod common;

use claude_janitor::bucket::Bucket;
use claude_janitor::clock::Clock;
use claude_janitor::command::{CmdOutput, CommandRunner, CommandSpec};
use claude_janitor::config::{Config, GB};
use claude_janitor::disk::DiskProbe;
use claude_janitor::guard::{Guard, TARGET_ROOT};
use claude_janitor::notify::{Notifier, TITLE};
use claude_janitor::report::format_unreachable;
use claude_janitor::runlog::{RunLog, RunRecord};
use claude_janitor::runner::{floor_unreachable, Runner, EXHAUSTED};
use claude_janitor::unreachable::{
    bucket_roots, notice_after_run, NoticeCtx, NoticeStore, PduScan, Scan, SizeScan, TOP_N,
};

/// Midday UTC; same-day Runs are a minute apart, so they share a local date
/// in every time zone but for a one-minute window.
const NOON: u64 = 1_800_000_000 - 1_800_000_000 % 86_400 + 12 * 3600;
const MB: usize = 1 << 20;

struct FixedProbe(u64);
impl DiskProbe for FixedProbe {
    fn free_bytes(&self) -> io::Result<u64> {
        Ok(self.0)
    }
}

struct FakeClock(SystemTime);
impl Clock for FakeClock {
    fn now(&self) -> SystemTime {
        self.0
    }
}

struct NoCommands;
impl CommandRunner for NoCommands {
    fn run(&self, spec: &CommandSpec) -> io::Result<CmdOutput> {
        panic!("no command expected, got {}", spec.display());
    }
}

#[derive(Default)]
struct FakeNotifier {
    shown: RefCell<Vec<String>>,
    fail: bool,
}
impl Notifier for FakeNotifier {
    fn notify(&self, title: &str, message: &str) -> io::Result<()> {
        assert_eq!(title, TITLE);
        if self.fail {
            return Err(io::Error::other("osascript missing"));
        }
        self.shown.borrow_mut().push(message.into());
        Ok(())
    }
}

/// Counts scans and delegates to the real one.
struct CountingScan(Cell<usize>);
impl SizeScan for CountingScan {
    fn largest_dirs(&self, home: &Path, excluded: &[PathBuf], n: usize) -> io::Result<Scan> {
        self.0.set(self.0.get() + 1);
        PduScan.largest_dirs(home, excluded, n)
    }
}

struct World {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    config: Config,
    log: RunLog,
    store: NoticeStore,
    bucket_roots: Vec<PathBuf>,
}

fn write(home: &Path, rel: &str, mib: usize) {
    let p = home.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    // Real bytes, not a sparse file: the scan counts allocated blocks.
    fs::write(p, vec![7u8; mib * MB]).unwrap();
}

impl World {
    /// A HOME with app data the janitor may never delete, and a full uv
    /// cache (a Bucket root) bigger than all of it.
    fn new() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        write(
            &home,
            "Library/Application Support/Claude/vm_bundles/claudevm.bundle/rootfs.img",
            6,
        );
        write(
            &home,
            "Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram/media.db",
            4,
        );
        write(
            &home,
            "Library/Caches/Google/Chrome/Default/Cache/data_1",
            3,
        );
        write(&home, "code/notes/big.txt", 1);
        write(&home, ".cache/uv/archive-v0/wheel.whl", 20);
        write(&home, ".cache/other/blob", 2);
        let config = Config {
            buckets: vec![],
            ..Config::default()
        };
        let guard = Guard::builtin(&home, &tmp.path().join("scratch"), 501);
        let bucket_roots = bucket_roots(guard.allow_roots(), &home);
        assert!(bucket_roots.contains(&home.join(".cache/uv")));
        // ~/code is allowed (for ignored target/ dirs) but is no Bucket root.
        let code = home.join(TARGET_ROOT);
        assert!(guard.allow_roots().contains(&code));
        let code_canonical = code.canonicalize().unwrap();
        assert!(!bucket_roots.contains(&code));
        assert!(!bucket_roots.contains(&code_canonical));
        World {
            log: RunLog::new(home.join("Library/Logs/claude-janitor/runs.jsonl")),
            store: NoticeStore::new(home.join("Library/Logs/claude-janitor/unreachable.json")),
            home,
            config,
            bucket_roots,
            _tmp: tmp,
        }
    }

    /// One real Run at `free` bytes free and time `at`, with nothing to clean.
    fn run(&self, free: u64, at: SystemTime) -> RunRecord {
        self.run_with(vec![], free, at)
    }

    fn run_with(&self, buckets: Vec<Box<dyn Bucket>>, free: u64, at: SystemTime) -> RunRecord {
        let guard = Guard::builtin(&self.home, &self.home.join("no-scratch"), 501);
        let in_use = common::quiet_in_use(self.home.join("no-scratch"));
        let runner = Runner {
            config: &self.config,
            probe: &FixedProbe(free),
            clock: &FakeClock(at),
            guard: &guard,
            commands: &NoCommands,
            in_use: &in_use,
            buckets,
            log: &self.log,
            lock_path: self.home.join("Library/Logs/claude-janitor/run.lock"),
        };
        runner.run(false).unwrap()
    }

    fn hook(
        &self,
        rec: &RunRecord,
        scan: &dyn SizeScan,
        notifier: &dyn Notifier,
        at: SystemTime,
    ) -> Option<claude_janitor::unreachable::Notice> {
        notice_after_run(
            rec,
            &NoticeCtx {
                home: &self.home,
                excluded: &self.bucket_roots,
                scan,
                store: &self.store,
                notifier,
                now: at,
            },
        )
        .unwrap()
    }
}

fn at(secs: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
}

const LOW: u64 = 6_000_000_000;

#[test]
fn a_run_below_the_floor_with_nothing_to_clean_notifies_once_largest_first() {
    let w = World::new();
    let rec = w.run(LOW, at(NOON));
    assert_eq!(rec.stop_reason, EXHAUSTED);
    assert!(floor_unreachable(&rec));

    let notifier = FakeNotifier::default();
    let scan = CountingScan(Cell::new(0));
    let notice = w.hook(&rec, &scan, &notifier, at(NOON)).expect("a notice");

    let rel: Vec<String> = notice
        .dirs
        .iter()
        .map(|d| d.path.strip_prefix(&w.home).unwrap().display().to_string())
        .collect();
    // Then only the tiny Run log dir.
    assert_eq!(
        rel[..5],
        [
            "Library/Application Support/Claude/vm_bundles",
            "Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram",
            "Library/Caches/Google/Chrome",
            ".cache/other",
            "code/notes",
        ]
    );
    assert!(notice.dirs.windows(2).all(|p| p[0].bytes >= p[1].bytes));
    assert!(notice.dirs.len() <= TOP_N);
    assert!(notice.notified);

    let shown = notifier.shown.borrow();
    assert_eq!(shown.len(), 1);
    let msg = &shown[0];
    assert!(msg.contains("6.0 GB free"), "{msg}");
    assert!(msg.contains("60.0 GB Floor"), "{msg}");
    let vm = msg.find("vm_bundles").unwrap();
    let tg = msg.find("Telegram").unwrap();
    assert!(vm < tg, "largest first: {msg}");

    // Nothing was deleted.
    assert!(w
        .home
        .join("Library/Application Support/Claude/vm_bundles")
        .exists());
    assert_eq!(scan.0.get(), 1);
}

#[test]
fn a_second_such_run_the_same_day_sends_none_and_does_not_rescan() {
    let w = World::new();
    let notifier = FakeNotifier::default();
    let scan = CountingScan(Cell::new(0));
    let first = w.run(LOW, at(NOON));
    assert!(w.hook(&first, &scan, &notifier, at(NOON)).is_some());

    let second = w.run(LOW, at(NOON + 60));
    assert!(floor_unreachable(&second));
    assert!(w.hook(&second, &scan, &notifier, at(NOON + 60)).is_none());
    assert_eq!(notifier.shown.borrow().len(), 1);
    assert_eq!(scan.0.get(), 1);

    // The next day it notifies again.
    let next = w.run(LOW, at(NOON + 86_400));
    assert!(w.hook(&next, &scan, &notifier, at(NOON + 86_400)).is_some());
    assert_eq!(notifier.shown.borrow().len(), 2);
}

#[test]
fn bucket_roots_are_neither_listed_nor_counted() {
    let w = World::new();
    let rec = w.run(LOW, at(NOON));
    let notice = w
        .hook(&rec, &PduScan, &FakeNotifier::default(), at(NOON))
        .unwrap();
    // The 20 MiB uv cache would top the list; it is not there, and the
    // ~/.cache entry that is listed holds only the 2 MiB outside it.
    assert!(notice
        .dirs
        .iter()
        .all(|d| !d.path.starts_with(w.home.join(".cache/uv"))));
    let other = notice
        .dirs
        .iter()
        .find(|d| d.path.ends_with(".cache/other"))
        .unwrap();
    assert!(other.bytes < 3 * MB as u64, "{}", other.bytes);
    let total: u64 = notice.dirs.iter().map(|d| d.bytes).sum();
    assert!(total < 20 * MB as u64, "uv counted somewhere: {total}");
}

#[test]
fn report_prints_the_last_list() {
    let w = World::new();
    let rec = w.run(LOW, at(NOON));
    w.hook(&rec, &PduScan, &FakeNotifier::default(), at(NOON))
        .unwrap();
    let stored = w.store.load().unwrap().expect("stored list");
    let text = format_unreachable(&stored, &w.home);
    assert!(text.contains("Unreachable Floor on"), "{text}");
    assert!(text.contains("6.0 GB free, Floor 60.0 GB"), "{text}");
    let vm = text
        .find("~/Library/Application Support/Claude/vm_bundles")
        .unwrap();
    let notes = text.find("~/code/notes").unwrap();
    assert!(vm < notes, "{text}");
    assert!(!text.contains("no notification"), "{text}");
}

#[test]
fn an_item_bigger_than_the_cap_is_named_in_the_notice_and_in_the_report() {
    let w = World::new();
    let targets = common::Items("worktree-targets", vec![30 * GB as u64]);
    let rec = w.run_with(vec![Box::new(targets)], LOW, at(NOON));
    let notifier = FakeNotifier::default();
    let notice = w.hook(&rec, &PduScan, &notifier, at(NOON)).unwrap();
    let item = "/worktree-targets/0: 30.0 GB is bigger than the whole 20.0 GB cap";
    let shown = notifier.shown.borrow();
    let msg = &shown[0];
    assert!(msg.contains(item) && !msg.contains("nothing left"), "{msg}");
    let text = format_unreachable(&notice, &w.home);
    assert!(text.contains(item), "{text}");
}

#[test]
fn no_notice_above_the_floor_in_a_dry_run_or_when_the_floor_was_reached() {
    let w = World::new();
    let notifier = FakeNotifier::default();
    let above = w.run(70 * GB as u64, at(NOON));
    assert!(w.hook(&above, &PduScan, &notifier, at(NOON)).is_none());

    let mut dry = w.run(LOW, at(NOON));
    dry.dry_run = true;
    assert!(w.hook(&dry, &PduScan, &notifier, at(NOON)).is_none());

    let mut capped = w.run(LOW, at(NOON));
    capped.stop_reason = "cap reached".into();
    assert!(w.hook(&capped, &PduScan, &notifier, at(NOON)).is_none());

    assert!(notifier.shown.borrow().is_empty());
    assert!(w.store.load().unwrap().is_none());
}

#[test]
fn a_failing_notifier_is_recorded_and_still_counts_for_the_day() {
    let w = World::new();
    let failing = FakeNotifier {
        fail: true,
        ..Default::default()
    };
    let rec = w.run(LOW, at(NOON));
    let notice = w.hook(&rec, &PduScan, &failing, at(NOON)).unwrap();
    assert!(!notice.notified);
    assert!(notice.error.unwrap().contains("osascript missing"));
    assert!(!w.store.load().unwrap().unwrap().notified);
    let ok = FakeNotifier::default();
    assert!(w.hook(&rec, &PduScan, &ok, at(NOON + 60)).is_none());
    assert!(ok.shown.borrow().is_empty());
}

#[test]
fn unreadable_folders_are_counted_and_reported() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new();
    let locked = w.home.join("Library/Mail");
    fs::create_dir_all(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let rec = w.run(LOW, at(NOON));
    let notice = w
        .hook(&rec, &PduScan, &FakeNotifier::default(), at(NOON))
        .unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    if rustix::process::geteuid().is_root() {
        return; // root reads anything: nothing to observe
    }
    assert_eq!(notice.unreadable, 1);
    let text = format_unreachable(&notice, &w.home);
    assert!(text.contains("1 folders could not be read"), "{text}");
}

#[test]
fn folders_under_the_build_target_root_are_still_listed() {
    let w = World::new();
    let rec = w.run(LOW, at(NOON));
    let notice = w
        .hook(&rec, &PduScan, &FakeNotifier::default(), at(NOON))
        .unwrap();
    let notes = w.home.join(TARGET_ROOT).join("notes");
    assert!(
        notice.dirs.iter().any(|d| d.path == notes),
        "{:?}",
        notice.dirs
    );
}
