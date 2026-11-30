//! In-use check tests: temp-dir fixtures and fake probes (process table,
//! process cwds, open files, cargo-queue). No test runs the real `ps`,
//! `lsof` or sysinfo, or reads the real cargo-queue dir.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use claude_janitor::in_use::{
    CargoQueue, CargoQueueFiles, InUseCheck, OpenFiles, Proc, ProcessTable, Processes, QueueWorker,
};

const LIVE: &str = "0f00d5e8-3e2b-4dc9-b1f5-faaa910d747b";
const ENDED: &str = "1ae693be-3e8f-4fdf-8a2e-9718535bd949";

struct Ps(Option<Vec<String>>);
impl ProcessTable for Ps {
    fn command_lines(&self) -> io::Result<Vec<String>> {
        self.0.clone().ok_or_else(|| io::Error::other("ps failed"))
    }
}

#[derive(Default)]
struct Open(HashSet<PathBuf>);
impl OpenFiles for Open {
    fn in_use(&self, dir: &Path) -> bool {
        self.0.iter().any(|p| p.starts_with(dir))
    }
}

struct Procs(Option<Vec<Proc>>);
impl Processes for Procs {
    fn list(&self) -> io::Result<Vec<Proc>> {
        self.0
            .clone()
            .ok_or_else(|| io::Error::other("sysinfo failed"))
    }
}

/// A queue that reports fixed workers, or fails.
struct Queue(Option<Vec<QueueWorker>>);
impl CargoQueue for Queue {
    fn workers(&self, _: &[Proc]) -> io::Result<Vec<QueueWorker>> {
        self.0.clone().ok_or_else(|| io::Error::other("unreadable"))
    }
}

fn proc(pid: u32, cwd: &Path, cmd: &[&str]) -> Proc {
    Proc {
        pid,
        cwd: Some(cwd.to_path_buf()),
        cmd: cmd.iter().map(|a| a.to_string()).collect(),
    }
}

struct Fixture {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    /// A worktree with a `target/`.
    wt: PathBuf,
    target: PathBuf,
    sessions_root: PathBuf,
    queue_dir: PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let wt = base.join("code/wt-x");
        let target = wt.join("target");
        fs::create_dir_all(target.join("debug")).unwrap();
        fs::write(wt.join("Cargo.toml"), "[package]").unwrap();
        let sessions_root = base.join("tmp/claude-501");
        fs::create_dir_all(&sessions_root).unwrap();
        let queue_dir = base.join("cargo-queue");
        fs::create_dir_all(&queue_dir).unwrap();
        Fixture {
            _tmp: tmp,
            base,
            wt,
            target,
            sessions_root,
            queue_dir,
        }
    }

    /// A session folder `<root>/<slug of cwd>/<uuid>`.
    fn session(&self, cwd: &Path, uuid: &str) -> PathBuf {
        let slug = cwd.to_string_lossy().replace('/', "-");
        let dir = self.sessions_root.join(slug).join(uuid);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn reason(
        &self,
        ps: &Ps,
        open: &Open,
        procs: &Procs,
        queue: &dyn CargoQueue,
        path: &Path,
    ) -> Option<String> {
        InUseCheck {
            procs: ps,
            open_files: open,
            processes: procs,
            cargo_queue: queue,
            sessions_root: self.sessions_root.clone(),
        }
        .keep_reason(path)
    }

    /// Everything quiet except the given queue.
    fn with_queue(&self, procs: Vec<Proc>, queue: &dyn CargoQueue, path: &Path) -> Option<String> {
        self.reason(
            &quiet_ps(),
            &Open::default(),
            &Procs(Some(procs)),
            queue,
            path,
        )
    }
}

fn quiet_ps() -> Ps {
    Ps(Some(vec!["1 /sbin/launchd".into()]))
}

fn none() -> Queue {
    Queue(Some(vec![]))
}

#[test]
fn a_quiet_dir_is_idle() {
    let f = Fixture::new();
    let shell_elsewhere = proc(10, &f.base.join("code/other"), &["zsh"]);
    assert_eq!(
        f.with_queue(vec![shell_elsewhere], &none(), &f.target),
        None
    );
    assert_eq!(f.with_queue(vec![], &none(), &f.wt), None);
}

#[test]
fn a_cargo_queue_waiter_makes_its_target_in_use() {
    let f = Fixture::new();
    let queue = CargoQueueFiles {
        dir: f.queue_dir.clone(),
    };
    // The perl process running the queue script, waiting for a slot.
    let waiter = proc(
        4242,
        &f.wt,
        &["/usr/bin/perl", "/Users/e/.local/bin/cargo", "test"],
    );
    let why = f
        .with_queue(vec![waiter.clone()], &queue, &f.target)
        .unwrap();
    assert!(why.contains("waiter 4242"), "{why}");
    // The worktree itself, and a folder holding it, are in use too.
    assert!(f.with_queue(vec![waiter.clone()], &queue, &f.wt).is_some());
    assert!(f
        .with_queue(vec![waiter], &queue, &f.base.join("code"))
        .is_some());
    // Without the waiter, Idle.
    assert_eq!(f.with_queue(vec![], &queue, &f.target), None);
    // A finished `cargo-queue status` is not a waiter.
    let status = proc(7, &f.wt, &["perl", "/x/cargo-queue", "status"]);
    assert_eq!(f.with_queue(vec![status], &queue, &f.target), None);
}

#[test]
fn a_waiter_building_another_manifest_protects_that_one() {
    let f = Fixture::new();
    let queue = CargoQueueFiles {
        dir: f.queue_dir.clone(),
    };
    let manifest = f.wt.join("Cargo.toml");
    let waiter = proc(
        5,
        &f.base,
        &[
            "/usr/bin/perl",
            "/u/.local/bin/cargo",
            "build",
            "--manifest-path",
            &manifest.to_string_lossy(),
        ],
    );
    assert!(f.with_queue(vec![waiter], &queue, &f.target).is_some());
}

#[test]
fn a_cargo_queue_slot_holder_counts_only_while_its_pid_runs() {
    let f = Fixture::new();
    let queue = CargoQueueFiles {
        dir: f.queue_dir.clone(),
    };
    fs::write(f.queue_dir.join("slot-0.lock"), "").unwrap();
    fs::write(
        f.queue_dir.join("slot-0.lock.who"),
        format!(
            "pid 777 since Mon Nov 30 13:59:02 2026 in {}: cargo build --release",
            f.wt.display()
        ),
    )
    .unwrap();
    // The holder exec'd into cargo; its cwd is somewhere unrelated here, so
    // only the who file ties it to the worktree.
    let holder = proc(777, &f.base, &["/x/cargo", "build", "--release"]);
    let why = f.with_queue(vec![holder], &queue, &f.target).unwrap();
    assert!(why.contains("slot holder 777"), "{why}");
    // Stale file: pid 777 no longer runs.
    let other = proc(778, &f.base, &["zsh"]);
    assert_eq!(f.with_queue(vec![other], &queue, &f.target), None);
}

#[test]
fn a_new_format_slot_holder_keeps_its_dir_and_leaves_others_idle() {
    let f = Fixture::new();
    let other = f.base.join("code/wt-y");
    fs::create_dir_all(other.join("target")).unwrap();
    let queue = CargoQueueFiles {
        dir: f.queue_dir.clone(),
    };
    fs::write(
        f.queue_dir.join("slot-0.lock.who"),
        format!(
            "pid 73117 (cargo-queue 61442) since Mon Nov 30 15:58:09 2026 in {}: cargo build --bins --release",
            f.wt.display()
        ),
    )
    .unwrap();
    let cargo = proc(73117, &f.wt, &["/x/cargo", "build", "--bins", "--release"]);
    let parent = proc(
        61442,
        &f.wt,
        &[
            "/usr/bin/perl",
            "/x/.local/bin/cargo",
            "build",
            "--bins",
            "--release",
        ],
    );
    let why = f
        .with_queue(vec![cargo.clone(), parent.clone()], &queue, &f.target)
        .unwrap();
    assert!(why.contains("slot holder 73117"), "{why}");
    assert_eq!(
        f.with_queue(
            vec![cargo.clone(), parent.clone()],
            &queue,
            &other.join("target")
        ),
        None
    );
    // Either pid alone keeps the holder live.
    assert!(f.with_queue(vec![cargo], &queue, &f.target).is_some());
    let parent_only = proc(
        61442,
        &f.base.join("elsewhere"),
        &["/usr/bin/perl", "/x/sleep.pl"],
    );
    let why = f.with_queue(vec![parent_only], &queue, &f.target).unwrap();
    assert!(why.contains("slot holder 61442"), "{why}");
    // Both gone: a stale file.
    let zsh = proc(1, &f.base, &["zsh"]);
    assert_eq!(f.with_queue(vec![zsh], &queue, &f.target), None);
}

#[test]
fn an_unreadable_who_file_makes_everything_in_use() {
    let f = Fixture::new();
    let queue = CargoQueueFiles {
        dir: f.queue_dir.clone(),
    };
    fs::write(f.queue_dir.join("slot-1.lock.who"), "garbage").unwrap();
    let why = f.with_queue(vec![], &queue, &f.target).unwrap();
    assert!(why.contains("cargo-queue"), "{why}");
}

#[test]
fn a_missing_cargo_queue_dir_means_no_builds() {
    let f = Fixture::new();
    let queue = CargoQueueFiles {
        dir: f.base.join("never-created"),
    };
    assert_eq!(f.with_queue(vec![], &queue, &f.target), None);
}

#[test]
fn an_open_file_makes_the_dir_in_use() {
    let f = Fixture::new();
    let open = Open([f.target.join("debug/app")].into_iter().collect());
    let check = |o: &Open| f.reason(&quiet_ps(), o, &Procs(Some(vec![])), &none(), &f.target);
    assert_eq!(
        check(&open).as_deref(),
        Some("a process has a file open under it")
    );
    assert_eq!(check(&Open::default()), None);
}

#[test]
fn a_process_cwd_inside_the_dir_makes_it_in_use() {
    let f = Fixture::new();
    let inside = proc(99, &f.target.join("debug"), &["bash"]);
    let why = f.with_queue(vec![inside], &none(), &f.target).unwrap();
    assert_eq!(why, "process 99 works inside it");
    // A cwd above the dir does not count by itself.
    let above = proc(98, &f.wt, &["bash"]);
    assert_eq!(f.with_queue(vec![above], &none(), &f.target), None);
}

#[test]
fn a_live_session_folder_is_in_use_and_an_ended_one_is_idle() {
    let f = Fixture::new();
    let live = f.session(&f.base.join("code/claude-janitor"), LIVE);
    let ended = f.session(&f.base.join("code/claude-janitor"), ENDED);
    let ps = Ps(Some(vec![format!("4242 claude --resume={LIVE}")]));
    let check =
        |ps: &Ps, p: &Path| f.reason(ps, &Open::default(), &Procs(Some(vec![])), &none(), p);
    assert_eq!(check(&ps, &live).as_deref(), Some("session is running"));
    assert_eq!(check(&ps, &ended), None);
    // Nothing live: Idle.
    assert_eq!(check(&quiet_ps(), &live), None);
    // A folder holding a live session folder is in use too.
    assert!(check(&ps, &f.sessions_root).is_some());
}

#[test]
fn a_dir_where_a_live_session_works_is_in_use() {
    let f = Fixture::new();
    f.session(&f.wt, LIVE);
    let ps = Ps(Some(vec![format!(
        "4242 claude --session-id {}",
        LIVE.to_uppercase()
    )]));
    let check = |p: &Path| f.reason(&ps, &Open::default(), &Procs(Some(vec![])), &none(), p);
    let why = check(&f.target).unwrap();
    assert!(why.contains(LIVE), "{why}");
    assert!(check(&f.base.join("code")).is_some());
    // A session working in a shallow folder (here `/`) does not hold
    // everything under it.
    let root_session = Fixture::new();
    root_session.session(Path::new("/"), ENDED);
    let ps = Ps(Some(vec![format!("1 claude --resume {ENDED}")]));
    let open = Open::default();
    let procs = Procs(Some(vec![]));
    assert_eq!(
        root_session.reason(&ps, &open, &procs, &none(), &root_session.target),
        None
    );
    // A sibling worktree is not.
    let sibling = f.base.join("code/wt-y/target");
    fs::create_dir_all(&sibling).unwrap();
    assert_eq!(check(&sibling), None);
}

#[test]
fn any_probe_error_makes_the_path_in_use() {
    let f = Fixture::new();
    let open = Open::default();
    let ok_procs = Procs(Some(vec![]));
    // ps fails.
    let why = f
        .reason(&Ps(None), &open, &ok_procs, &none(), &f.target)
        .unwrap();
    assert!(why.contains("could not list processes"), "{why}");
    // sysinfo fails.
    let why = f
        .reason(&quiet_ps(), &open, &Procs(None), &none(), &f.target)
        .unwrap();
    assert!(why.contains("process cwds"), "{why}");
    // The cargo-queue probe fails.
    let why = f
        .reason(&quiet_ps(), &open, &ok_procs, &Queue(None), &f.target)
        .unwrap();
    assert!(why.contains("cargo-queue"), "{why}");
    // The session folders can't be listed (the root is a file).
    let bad = Fixture::new();
    fs::remove_dir(&bad.sessions_root).unwrap();
    fs::write(&bad.sessions_root, "x").unwrap();
    let ps = Ps(Some(vec![format!("1 claude --resume {LIVE}")]));
    let why = bad
        .reason(&ps, &open, &ok_procs, &none(), &bad.target)
        .unwrap();
    assert!(why.contains("session folders"), "{why}");
    // The same fixture with all probes fine is Idle.
    assert_eq!(
        f.reason(&quiet_ps(), &open, &ok_procs, &none(), &f.target),
        None
    );
}
