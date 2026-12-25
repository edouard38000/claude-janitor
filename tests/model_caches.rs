//! model-caches tests: temp-dir fixtures standing in for
//! `~/.cache/huggingface/hub` and `~/.cache/torch/hub/checkpoints`, a fake
//! clock, a fake volume atime probe and fake In-use probes, driven through
//! whole Runs.

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::fs::{self, FileTimes};
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use claude_janitor::clock::Clock;
use claude_janitor::command::{CmdOutput, CommandRunner, CommandSpec};
use claude_janitor::config::{Config, GB, MODEL_CACHES};
use claude_janitor::disk::DiskProbe;
use claude_janitor::guard::Guard;
use claude_janitor::in_use::{
    CargoQueue, InUseCheck, OpenFiles, Proc, ProcessTable, Processes, QueueWorker,
};
use claude_janitor::model_caches::{AtimeProbe, ModelCaches};
use claude_janitor::runlog::{ActionRecord, RunLog, RunRecord};
use claude_janitor::runner::{Runner, CAP_REACHED, ONLY_OVERSIZED};

const DAY: u64 = 24 * 3600;
const OLD: &str = "1111111111111111111111111111111111111111";
const NEW: &str = "2222222222222222222222222222222222222222";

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

struct NoCommands;
impl CommandRunner for NoCommands {
    fn run(&self, spec: &CommandSpec) -> io::Result<CmdOutput> {
        panic!("model-caches ran a command: {}", spec.display())
    }
}

/// `ps`: one quiet listing, or a failing one.
struct Ps(bool);
impl ProcessTable for Ps {
    fn command_lines(&self) -> io::Result<Vec<String>> {
        if self.0 {
            Ok(vec!["1 /sbin/launchd".into()])
        } else {
            Err(io::Error::other("ps failed"))
        }
    }
}

/// Files a process holds open.
#[derive(Default)]
struct Open(HashSet<PathBuf>);
impl OpenFiles for Open {
    fn in_use(&self, path: &Path) -> bool {
        self.0.iter().any(|p| p.starts_with(path))
    }
}

/// Process listings, one per scan (the last repeats).
struct Procs(RefCell<VecDeque<Vec<Proc>>>);
impl Procs {
    fn none() -> Procs {
        Procs::seq(vec![vec![]])
    }
    fn seq(v: Vec<Vec<Proc>>) -> Procs {
        Procs(RefCell::new(v.into()))
    }
}
impl Processes for Procs {
    fn list(&self) -> io::Result<Vec<Proc>> {
        let mut q = self.0.borrow_mut();
        Ok(if q.len() > 1 {
            q.pop_front().unwrap()
        } else {
            q.front().cloned().unwrap()
        })
    }
}
impl CargoQueue for Procs {
    fn workers(&self, _: &[Proc]) -> io::Result<Vec<QueueWorker>> {
        Ok(vec![])
    }
}

struct Atime(bool);
impl AtimeProbe for Atime {
    fn keeps_atime(&self, _: &Path) -> io::Result<bool> {
        Ok(self.0)
    }
}

/// Set a file's or folder's atime and mtime (never a symlink's).
fn set_times(p: &Path, atime: SystemTime, mtime: SystemTime) {
    fs::File::open(p)
        .unwrap()
        .set_times(FileTimes::new().set_accessed(atime).set_modified(mtime))
        .unwrap();
}

fn exists(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

struct World {
    _tmp: tempfile::TempDir,
    hub: PathBuf,
    torch: PathBuf,
    sessions: PathBuf,
    guard: Guard,
    log: RunLog,
    lock: PathBuf,
    now: SystemTime,
    config: Config,
}

impl World {
    fn new() -> World {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let home = base.join("home");
        let hub = home.join(".cache/huggingface/hub");
        let torch = home.join(".cache/torch/hub/checkpoints");
        fs::create_dir_all(&hub).unwrap();
        fs::create_dir_all(&torch).unwrap();
        let uid = rustix::process::getuid().as_raw();
        let scratch_base = base.join("tmp");
        let sessions = scratch_base.join(format!("claude-{uid}"));
        fs::create_dir_all(&sessions).unwrap();
        let guard = Guard::builtin(&home, &scratch_base, uid);
        let logs = home.join("Library/Logs/claude-janitor");
        World {
            log: RunLog::new(logs.join("runs.jsonl")),
            lock: logs.join("run.lock"),
            _tmp: tmp,
            hub,
            torch,
            sessions,
            guard,
            // Ahead of the real clock, so fixtures can be dated freely.
            now: SystemTime::now() + Duration::from_secs(400 * DAY),
            config: Config::default(),
        }
    }

    fn ago(&self, days: u64) -> SystemTime {
        self.now - Duration::from_secs(days * DAY)
    }

    /// A blob of `size` bytes in `<repo>/blobs`, last read `read_days` ago
    /// and written `written_days` ago.
    fn blob(&self, repo: &Path, name: &str, size: usize, read_days: u64, written_days: u64) {
        let p = repo.join("blobs").join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, vec![name.as_bytes()[0]; size]).unwrap();
        set_times(&p, self.ago(read_days), self.ago(written_days));
    }

    /// `<repo>/snapshots/<rev>/<file>` -> `../../blobs/<blob>` for each pair,
    /// the snapshot folder written `days` ago, and `refs/<r>` naming it.
    fn revision(&self, repo: &Path, rev: &str, files: &[(&str, &str)], refs: &[&str], days: u64) {
        let dir = repo.join("snapshots").join(rev);
        for (file, blob) in files {
            let link = dir.join(file);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            let depth = file.matches('/').count();
            let up = "../".repeat(depth + 2);
            symlink(format!("{up}blobs/{blob}"), &link).unwrap();
        }
        for r in refs {
            let p = repo.join("refs").join(r);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, rev).unwrap();
        }
        let t = self.ago(days);
        for d in walk_dirs(&dir) {
            set_times(&d, t, t);
        }
    }

    /// One model repo with an old revision (shared blob `s`, own blob `o`)
    /// and a new one (shared blob `s`, own blob `n`). `s` and `o` were last
    /// read 60 days ago; `n` 1 day ago.
    fn two_revisions(&self) -> PathBuf {
        let repo = self.hub.join("models--org--whisper");
        self.blob(&repo, "s", 40_000, 60, 60);
        self.blob(&repo, "o", 80_000, 60, 60);
        self.blob(&repo, "n", 20_000, 1, 1);
        self.revision(
            &repo,
            OLD,
            &[("config.json", "s"), ("model/weights.bin", "o")],
            &["pinned"],
            60,
        );
        self.revision(
            &repo,
            NEW,
            &[("config.json", "s"), ("model/weights.bin", "n")],
            &["main"],
            1,
        );
        fs::create_dir_all(repo.join("trees")).unwrap();
        fs::write(repo.join(format!("trees/{OLD}.json")), "{}").unwrap();
        fs::write(repo.join(format!("trees/{NEW}.json")), "{}").unwrap();
        repo
    }

    /// A store blob `<hub>/blobs/<hash[..2]>/<hash>` of `size` bytes with its
    /// `.lock` and `.refs` sidecars, last read `days` ago.
    fn store_blob(&self, hash: &str, size: usize, days: u64) -> PathBuf {
        let p = self.hub.join("blobs").join(&hash[..2]).join(hash);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, vec![7u8; size]).unwrap();
        fs::write(p.with_extension("lock"), "").unwrap();
        fs::write(p.with_extension("refs"), "models--x/blobs/y\n").unwrap();
        set_times(&p, self.ago(days), self.ago(days));
        p
    }

    /// A repo whose one revision's `w.bin` resolves, through its own
    /// `blobs/<link>` symlink, to the store blob `hash`.
    fn store_repo(&self, name: &str, hash: &str, days: u64) -> PathBuf {
        let repo = self.hub.join(name);
        fs::create_dir_all(repo.join("blobs")).unwrap();
        symlink(
            format!("../../blobs/{}/{hash}", &hash[..2]),
            repo.join("blobs/link"),
        )
        .unwrap();
        self.revision(&repo, OLD, &[("w.bin", "link")], &["main"], days);
        repo
    }

    fn run_with(
        &self,
        ps: &Ps,
        open: &Open,
        procs: &Procs,
        keeps_atime: bool,
        dry_run: bool,
    ) -> RunRecord {
        let bucket = ModelCaches {
            hf_hub: self.hub.clone(),
            torch_checkpoints: self.torch.clone(),
            atime: Box::new(Atime(keeps_atime)),
        };
        let in_use = InUseCheck {
            procs: ps,
            open_files: open,
            processes: procs,
            cargo_queue: procs,
            sessions_root: self.sessions.clone(),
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
        self.run_with(&Ps(true), &Open::default(), &Procs::none(), true, dry_run)
    }
}

fn walk_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).unwrap().flatten() {
        if e.file_type().unwrap().is_dir() {
            out.extend(walk_dirs(&e.path()));
        }
    }
    out.push(dir.to_path_buf());
    out
}

fn by_path<'r>(rec: &'r RunRecord, p: &Path) -> Option<&'r ActionRecord> {
    rec.actions.iter().find(|a| a.path.as_deref() == Some(p))
}

#[test]
fn old_revision_goes_shared_blob_stays_and_kept_revision_resolves() {
    let w = World::new();
    let repo = w.two_revisions();
    let rec = w.run(false);

    let old = repo.join("snapshots").join(OLD);
    let a = by_path(&rec, &old).expect("old revision planned");
    assert_eq!(a.bucket, MODEL_CACHES);
    assert_eq!(a.outcome, "freed", "{a:?}");
    assert_eq!(a.reason.as_deref(), Some("not read for 60 d (atime)"));
    assert!(a.bytes >= 80_000, "counts the own blob: {}", a.bytes);
    assert_eq!(rec.actions.len(), 1, "{:?}", rec.actions);

    assert!(!exists(&old));
    assert!(!exists(&repo.join("blobs/o")), "own blob deleted");
    assert!(!exists(&repo.join("refs/pinned")), "its ref deleted");
    assert!(!exists(&repo.join(format!("trees/{OLD}.json"))));
    assert!(exists(&repo.join("blobs/s")), "shared blob kept");
    assert!(exists(&repo.join("refs/main")));
    assert!(exists(&repo.join(format!("trees/{NEW}.json"))));

    // The kept revision still resolves every file.
    let new = repo.join("snapshots").join(NEW);
    assert_eq!(fs::read(new.join("config.json")).unwrap().len(), 40_000);
    assert_eq!(
        fs::read(new.join("model/weights.bin")).unwrap().len(),
        20_000
    );
}

#[test]
fn a_model_file_open_in_a_process_keeps_its_revision() {
    for blob in ["o", "s"] {
        let w = World::new();
        let repo = w.two_revisions();
        let open = Open([repo.join("blobs").join(blob)].into_iter().collect());
        let rec = w.run_with(&Ps(true), &open, &Procs::none(), true, false);
        assert!(rec.actions.is_empty(), "{blob}: {:?}", rec.actions);
        assert!(exists(&repo.join("snapshots").join(OLD)));
        assert!(exists(&repo.join("blobs/o")));
    }
}

#[test]
fn the_in_use_check_runs_again_right_before_the_delete() {
    let w = World::new();
    let repo = w.two_revisions();
    let old = repo.join("snapshots").join(OLD);
    // Idle at plan time; a process works inside the revision by the delete.
    let procs = Procs::seq(vec![
        vec![],
        vec![Proc {
            pid: 42,
            cwd: Some(old.join("model")),
            cmd: vec!["python".into()],
        }],
    ]);
    let rec = w.run_with(&Ps(true), &Open::default(), &procs, true, false);
    let a = by_path(&rec, &old).unwrap();
    assert_eq!(a.outcome, "skipped");
    assert!(a.detail.as_deref().unwrap().contains("process 42"), "{a:?}");
    assert!(exists(&old) && exists(&repo.join("blobs/o")));
}

#[test]
fn a_failing_in_use_probe_deletes_nothing() {
    let w = World::new();
    let repo = w.two_revisions();
    fs::write(w.torch.join("old.pth"), vec![1u8; 4096]).unwrap();
    set_times(&w.torch.join("old.pth"), w.ago(90), w.ago(90));
    let rec = w.run_with(&Ps(false), &Open::default(), &Procs::none(), true, false);
    assert_eq!(rec.actions.len(), 1);
    assert_eq!(rec.actions[0].kind, "plan");
    assert_eq!(rec.actions[0].outcome, "failed");
    assert!(exists(&repo.join("snapshots").join(OLD)));
    assert!(exists(&w.torch.join("old.pth")));
}

#[test]
fn the_last_revision_takes_the_whole_repo() {
    let w = World::new();
    let repo = w.hub.join("datasets--org--old");
    w.blob(&repo, "x", 10_000, 45, 45);
    w.revision(&repo, OLD, &[("data.parquet", "x")], &["main"], 45);
    fs::create_dir_all(repo.join(".no_exist").join(OLD)).unwrap();
    // Not a repo folder: never touched.
    fs::create_dir_all(w.hub.join(".locks/models--org--old")).unwrap();
    let rec = w.run(false);
    let a = by_path(&rec, &repo.join("snapshots").join(OLD)).unwrap();
    assert_eq!(a.outcome, "freed");
    assert!(!exists(&repo));
    assert!(exists(&w.hub.join(".locks/models--org--old")));
    assert!(exists(&w.hub));
}

#[test]
fn a_download_in_progress_keeps_the_last_revision_and_its_repo() {
    let w = World::new();
    let repo = w.hub.join("models--org--big");
    w.blob(&repo, "x", 10_000, 45, 45);
    w.revision(&repo, OLD, &[("w.bin", "x")], &["main"], 45);
    // A new revision is downloading: its blob is open, no snapshot yet.
    let partial = repo.join("blobs/y.incomplete");
    fs::write(&partial, vec![1u8; 4096]).unwrap();
    let open = Open([partial.clone()].into_iter().collect());
    let rec = w.run_with(&Ps(true), &open, &Procs::none(), true, false);
    assert!(rec.actions.is_empty(), "{:?}", rec.actions);
    assert!(exists(&partial) && exists(&repo.join("snapshots").join(OLD)));
}

#[test]
fn a_file_open_in_a_shared_blob_store_keeps_the_revision() {
    let w = World::new();
    let repo = w.hub.join("models--org--xet");
    // `<repo>/blobs/h` is a link into the hub's shared `blobs/ab/<hash>`.
    let store = w.hub.join("blobs/ab");
    fs::create_dir_all(&store).unwrap();
    let real = store.join("abcdef");
    fs::write(&real, vec![2u8; 4096]).unwrap();
    set_times(&real, w.ago(50), w.ago(50));
    fs::create_dir_all(repo.join("blobs")).unwrap();
    symlink("../../blobs/ab/abcdef", repo.join("blobs/h")).unwrap();
    w.revision(&repo, OLD, &[("m.bin", "h")], &["main"], 50);
    let open = Open([real.clone()].into_iter().collect());
    let rec = w.run_with(&Ps(true), &open, &Procs::none(), true, false);
    assert!(rec.actions.is_empty(), "{:?}", rec.actions);
    assert!(exists(&repo) && exists(&real));
    // Idle: the repo goes, then the store blob it was the last link to.
    let rec = w.run(false);
    assert_eq!(rec.actions.len(), 2, "{:?}", rec.actions);
    assert!(rec.actions.iter().all(|a| a.outcome == "freed"));
    assert!(!exists(&repo) && !exists(&real));
}

const H1: &str = "aa11111111111111111111111111111111111111111111111111111111111111";
const H2: &str = "bb22222222222222222222222222222222222222222222222222222222222222";
const H3: &str = "cc33333333333333333333333333333333333333333333333333333333333333";

#[test]
fn a_store_blob_two_repos_link_stays_until_both_go() {
    // One repo old, the other read yesterday: the old revision goes, the
    // store blob stays for the kept repo.
    let w = World::new();
    let blob = w.store_blob(H1, 100_000, 60);
    let a = w.store_repo("models--org--a", H1, 60);
    let b = w.store_repo("models--org--b", H1, 1);
    let rec = w.run(false);
    assert_eq!(rec.actions.len(), 1, "{:?}", rec.actions);
    assert_eq!(rec.actions[0].outcome, "freed");
    assert!(!exists(&a) && exists(&b));
    assert!(exists(&blob) && exists(&blob.with_extension("lock")));
    assert_eq!(
        fs::read(b.join("snapshots").join(OLD).join("w.bin"))
            .unwrap()
            .len(),
        100_000
    );

    // Both old: both repos go, then the store blob and its sidecars.
    let w = World::new();
    let blob = w.store_blob(H1, 100_000, 60);
    let a = w.store_repo("models--org--a", H1, 60);
    let b = w.store_repo("models--org--b", H1, 50);
    let rec = w.run(false);
    let paths: Vec<PathBuf> = rec
        .actions
        .iter()
        .map(|a| a.path.clone().unwrap())
        .collect();
    assert_eq!(
        paths,
        vec![
            a.join("snapshots").join(OLD),
            b.join("snapshots").join(OLD),
            blob.clone()
        ]
    );
    assert!(
        rec.actions.iter().all(|a| a.outcome == "freed"),
        "{:?}",
        rec.actions
    );
    assert!(rec.actions[2].bytes >= 100_000, "{:?}", rec.actions[2]);
    assert!(!exists(&a) && !exists(&b) && !exists(&blob));
    assert!(!exists(&blob.with_extension("lock")) && !exists(&blob.with_extension("refs")));
    assert!(
        exists(&w.hub.join("blobs")),
        "the store folder itself stays"
    );
}

#[test]
fn a_revision_going_from_a_kept_repo_frees_only_its_own_store_blobs() {
    let w = World::new();
    let x = w.store_blob(H1, 60_000, 60);
    let y = w.store_blob(H2, 40_000, 60);
    let repo = w.hub.join("models--org--two");
    fs::create_dir_all(repo.join("blobs")).unwrap();
    symlink(format!("../../blobs/aa/{H1}"), repo.join("blobs/l1")).unwrap();
    symlink(format!("../../blobs/bb/{H2}"), repo.join("blobs/l2")).unwrap();
    w.revision(
        &repo,
        OLD,
        &[("a.bin", "l1"), ("b.bin", "l2")],
        &["pinned"],
        60,
    );
    w.revision(&repo, NEW, &[("b.bin", "l2")], &["main"], 1);
    let rec = w.run(false);
    let paths: Vec<PathBuf> = rec
        .actions
        .iter()
        .map(|a| a.path.clone().unwrap())
        .collect();
    assert_eq!(paths, vec![repo.join("snapshots").join(OLD), x.clone()]);
    assert!(
        rec.actions.iter().all(|a| a.outcome == "freed"),
        "{:?}",
        rec.actions
    );
    assert_eq!(
        rec.actions[1].reason.as_deref().unwrap(),
        format!("last link goes with models--org--two/snapshots/{OLD}, not read for 60 d (atime)")
    );
    assert!(!exists(&x) && exists(&y));
    assert_eq!(
        fs::read(repo.join("snapshots").join(NEW).join("b.bin"))
            .unwrap()
            .len(),
        40_000
    );
}

#[test]
fn a_model_whose_store_file_is_bigger_than_the_cap_keeps_its_links() {
    let mut w = World::new();
    w.config.per_run_cap_gb = 0.0001; // 100 kB
    let file = w.store_blob(H1, 150_000, 60);
    let repo = w.store_repo("models--org--a", H1, 60);
    let old = repo.join("snapshots").join(OLD);
    let rec = w.run(false);
    // No Run can take the file, so without its links the model would be lost
    // and nothing freed.
    assert!(exists(&file) && exists(&old), "{:?}", rec.actions);
    assert_eq!(rec.freed_total, 0);
    assert_eq!(rec.stop_reason, ONLY_OVERSIZED);

    // Once a newer revision links to the file too, the old one can go.
    let new = repo.join("snapshots").join(NEW);
    w.revision(&repo, NEW, &[("w.bin", "link")], &["main"], 1);
    w.run(false);
    assert!(!exists(&old));
    assert_eq!(fs::read(new.join("w.bin")).unwrap().len(), 150_000);
}

#[test]
fn a_link_inside_the_store_or_a_hard_link_keeps_a_store_blob() {
    let w = World::new();
    let aliased = w.store_blob(H1, 30_000, 60);
    symlink(H1, w.hub.join("blobs/aa").join("aa22")).unwrap();
    let hard = w.store_blob(H2, 30_000, 60);
    fs::hard_link(&hard, w.hub.join("other")).unwrap();
    let rec = w.run(false);
    assert!(rec.actions.is_empty(), "{:?}", rec.actions);
    assert!(exists(&aliased) && exists(&hard));
}

#[test]
fn links_are_counted_again_right_before_a_store_blob_goes() {
    let w = World::new();
    let blob = w.store_blob(H1, 100_000, 60);
    let a = w.store_repo("models--org--a", H1, 60);
    let old = a.join("snapshots").join(OLD);
    // Idle at plan time; by the delete a process works in the revision, so
    // it stays, and with it the link to the store blob.
    let procs = Procs::seq(vec![
        vec![],
        vec![Proc {
            pid: 42,
            cwd: Some(old.clone()),
            cmd: vec!["python".into()],
        }],
    ]);
    let rec = w.run_with(&Ps(true), &Open::default(), &procs, true, false);
    assert_eq!(rec.actions.len(), 2, "{:?}", rec.actions);
    assert_eq!(by_path(&rec, &old).unwrap().outcome, "skipped");
    let b = by_path(&rec, &blob).unwrap();
    assert_eq!(b.outcome, "skipped");
    assert!(
        b.detail
            .as_deref()
            .unwrap()
            .starts_with("still linked from"),
        "{b:?}"
    );
    assert!(exists(&old) && exists(&blob));
}

#[test]
fn an_orphan_store_blob_past_the_age_goes_a_young_or_open_one_stays() {
    let w = World::new();
    let old = w.store_blob(H1, 50_000, 45);
    let young = w.store_blob(H2, 50_000, 10);
    let open = w.store_blob(H3, 50_000, 45);
    // Not a blob: a download in progress and a stray file are never touched.
    let partial = w.hub.join("blobs/aa/aa99.incomplete");
    fs::write(&partial, "x").unwrap();
    set_times(&partial, w.ago(90), w.ago(90));
    let files = Open([open.clone()].into_iter().collect());
    let rec = w.run_with(&Ps(true), &files, &Procs::none(), true, false);
    assert_eq!(rec.actions.len(), 1, "{:?}", rec.actions);
    let a = by_path(&rec, &old).unwrap();
    assert_eq!(a.outcome, "freed");
    assert_eq!(
        a.reason.as_deref(),
        Some("orphan, not read for 45 d (atime)")
    );
    assert!(!exists(&old) && !exists(&old.with_extension("lock")));
    assert!(!exists(&old.with_extension("refs")));
    assert!(exists(&young) && exists(&open) && exists(&open.with_extension("lock")));
    assert!(exists(&partial));
}

#[test]
fn a_held_lock_keeps_an_orphan_store_blob() {
    let w = World::new();
    let blob = w.store_blob(H1, 50_000, 45);
    let files = Open([blob.with_extension("lock")].into_iter().collect());
    let rec = w.run_with(&Ps(true), &files, &Procs::none(), true, false);
    assert!(rec.actions.is_empty(), "{:?}", rec.actions);
    assert!(exists(&blob) && exists(&blob.with_extension("lock")));
}

#[test]
fn dry_run_lists_store_blobs_with_size_and_reason() {
    let w = World::new();
    let orphan = w.store_blob(H2, 30_000, 70);
    let linked = w.store_blob(H1, 100_000, 60);
    let a = w.store_repo("models--org--a", H1, 60);
    let rec = w.run(true);
    let listed: Vec<(PathBuf, u64, String)> = rec
        .actions
        .iter()
        .map(|a| (a.path.clone().unwrap(), a.bytes, a.reason.clone().unwrap()))
        .collect();
    assert_eq!(listed.len(), 3, "{listed:?}");
    assert_eq!(listed[0].0, orphan);
    assert!(listed[0].1 >= 30_000);
    assert_eq!(listed[0].2, "orphan, not read for 70 d (atime)");
    assert_eq!(listed[1].0, a.join("snapshots").join(OLD));
    assert_eq!(listed[2].0, linked);
    assert!(listed[2].1 >= 100_000);
    assert_eq!(
        listed[2].2,
        format!("last link goes with models--org--a/snapshots/{OLD}, not read for 60 d (atime)")
    );
    assert!(rec.actions.iter().all(|a| a.outcome == "dry-run"));
    assert!(exists(&orphan) && exists(&linked) && exists(&a));
}

#[test]
fn two_old_revisions_sharing_a_blob_both_go() {
    let w = World::new();
    let repo = w.hub.join("models--org--bert");
    w.blob(&repo, "s", 30_000, 50, 50);
    w.revision(&repo, OLD, &[("w.bin", "s")], &[], 50);
    w.revision(&repo, NEW, &[("w.bin", "s")], &["main"], 40);
    let rec = w.run(true);
    let sizes: Vec<u64> = rec.actions.iter().map(|a| a.bytes).collect();
    // The shared blob is counted once, with the revision deleted last.
    assert_eq!(rec.actions.len(), 2);
    assert!(sizes[0] < 30_000 && sizes[1] >= 30_000, "{sizes:?}");
    let rec = w.run(false);
    assert!(
        rec.actions.iter().all(|a| a.outcome == "freed"),
        "{:?}",
        rec.actions
    );
    assert!(!exists(&repo));
}

#[test]
fn two_old_revisions_over_the_cap_together_go_in_two_runs() {
    let mut w = World::new();
    w.config.per_run_cap_gb = 0.0002; // 200 kB
    let repo = w.hub.join("models--org--llama");
    w.blob(&repo, "a", 100_000, 60, 60);
    w.blob(&repo, "b", 120_000, 50, 50);
    w.revision(&repo, OLD, &[("w.bin", "a")], &[], 60);
    w.revision(&repo, NEW, &[("w.bin", "b")], &["main"], 50);
    let rec = w.run(false);
    let outcomes: Vec<&str> = rec.actions.iter().map(|a| a.outcome.as_str()).collect();
    // The last one takes what the first left of the repo. That fits a whole
    // cap, so it is not too big for good: it waits for the next Run.
    assert_eq!(outcomes, ["freed"]);
    assert_eq!(rec.stop_reason, CAP_REACHED);
    assert!(exists(&repo.join("blobs/b")));
    w.run(false);
    assert!(!exists(&repo));
}

#[test]
fn torch_checkpoints_older_than_the_threshold_go_newer_stay() {
    let w = World::new();
    let old = w.torch.join("htdemucs-old.th");
    let new = w.torch.join("silero.pth");
    let edge = w.torch.join("edge.pt");
    for (p, days) in [(&old, 31), (&new, 3), (&edge, 29)] {
        fs::write(p, vec![9u8; 8192]).unwrap();
        set_times(p, w.ago(days), w.ago(days));
    }
    let rec = w.run(false);
    let a = by_path(&rec, &old).unwrap();
    assert_eq!(a.outcome, "freed");
    assert_eq!(a.reason.as_deref(), Some("not read for 31 d (atime)"));
    assert_eq!(rec.actions.len(), 1);
    assert!(!exists(&old));
    assert!(exists(&new) && exists(&edge));
}

#[test]
fn last_read_falls_back_to_mtime_when_the_volume_keeps_no_atime() {
    // Written 90 days ago, atime says read yesterday.
    let make = |w: &World| {
        let p = w.torch.join("model.pth");
        fs::write(&p, vec![3u8; 4096]).unwrap();
        set_times(&p, w.ago(1), w.ago(90));
        p
    };
    let w = World::new();
    let p = make(&w);
    let rec = w.run_with(&Ps(true), &Open::default(), &Procs::none(), true, false);
    assert!(rec.actions.is_empty(), "atime counts: {:?}", rec.actions);
    assert!(exists(&p));

    let w = World::new();
    let p = make(&w);
    let rec = w.run_with(&Ps(true), &Open::default(), &Procs::none(), false, false);
    let a = by_path(&rec, &p).unwrap();
    assert_eq!(a.reason.as_deref(), Some("not read for 90 d (mtime)"));
    assert_eq!(a.outcome, "freed");
    assert!(!exists(&p));
}

#[test]
fn dry_run_lists_each_revision_with_size_and_reason() {
    let w = World::new();
    let repo = w.two_revisions();
    let other = w.hub.join("models--org--clip");
    w.blob(&other, "c", 50_000, 70, 70);
    w.revision(&other, OLD, &[("clip.bin", "c")], &["main"], 70);
    let ckpt = w.torch.join("resnet.pth");
    fs::write(&ckpt, vec![5u8; 8192]).unwrap();
    set_times(&ckpt, w.ago(40), w.ago(40));

    let rec = w.run(true);
    let listed: Vec<(PathBuf, u64, String, String)> = rec
        .actions
        .iter()
        .map(|a| {
            (
                a.path.clone().unwrap(),
                a.bytes,
                a.outcome.clone(),
                a.reason.clone().unwrap(),
            )
        })
        .collect();
    // Least recently read first.
    assert_eq!(
        listed.iter().map(|l| l.0.clone()).collect::<Vec<_>>(),
        vec![
            other.join("snapshots").join(OLD),
            repo.join("snapshots").join(OLD),
            ckpt.clone(),
        ]
    );
    assert!(listed.iter().all(|l| l.2 == "dry-run"));
    assert!(listed[0].1 >= 50_000 && listed[1].1 >= 80_000 && listed[2].1 >= 8192);
    assert_eq!(listed[0].3, "not read for 70 d (atime)");
    assert_eq!(listed[1].3, "not read for 60 d (atime)");
    assert_eq!(listed[2].3, "not read for 40 d (atime)");
    // Nothing deleted, and the reason reaches the Run log.
    assert!(exists(&repo.join("blobs/o")) && exists(&other) && exists(&ckpt));
    let line = &w.log.last_lines(1).unwrap()[0];
    assert!(
        line.contains("\"reason\":\"not read for 70 d (atime)\""),
        "{line}"
    );
}

#[test]
fn a_young_config_threshold_is_honoured() {
    let mut w = World::new();
    w.config.model_max_age_days = 2;
    let p = w.torch.join("m.pth");
    fs::write(&p, vec![3u8; 4096]).unwrap();
    set_times(&p, w.ago(3), w.ago(3));
    let rec = w.run(false);
    assert_eq!(by_path(&rec, &p).unwrap().outcome, "freed");
}
