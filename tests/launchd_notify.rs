//! LaunchAgent and notification tests: a golden plist, a fake `launchctl`
//! and a fake notifier. No test touches the real home dir, launchctl or
//! osascript.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use claude_janitor::command::CmdOutput;
use claude_janitor::launchd::{install, plist, uninstall, AgentPaths, Launchctl};
use claude_janitor::notify::{notify_run, Notifier, TITLE};
use claude_janitor::runlog::RunRecord;

const GOLDEN: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>com.edouard.claude-janitor</string>
	<key>ProgramArguments</key>
	<array>
		<string>/Users/edouard/.cargo/bin/claude-janitor</string>
		<string>run</string>
	</array>
	<key>EnvironmentVariables</key>
	<dict>
		<key>PATH</key>
		<string>/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin:/Users/edouard/.local/bin</string>
		<key>HOME</key>
		<string>/Users/edouard</string>
	</dict>
	<key>StartInterval</key>
	<integer>3600</integer>
	<key>RunAtLoad</key>
	<true/>
	<key>ProcessType</key>
	<string>Background</string>
	<key>LowPriorityIO</key>
	<true/>
	<key>Nice</key>
	<integer>10</integer>
	<key>StandardOutPath</key>
	<string>/Users/edouard/Library/Logs/claude-janitor/launchd.out.log</string>
	<key>StandardErrorPath</key>
	<string>/Users/edouard/Library/Logs/claude-janitor/launchd.err.log</string>
</dict>
</plist>
"#;

#[test]
fn the_plist_matches_the_golden_file() {
    let paths = AgentPaths::from_home(Path::new("/Users/edouard"));
    assert_eq!(
        paths.plist,
        Path::new("/Users/edouard/Library/LaunchAgents/com.edouard.claude-janitor.plist")
    );
    assert_eq!(
        plist(
            Path::new("/Users/edouard/.cargo/bin/claude-janitor"),
            &paths
        ),
        GOLDEN
    );
}

#[test]
fn plist_strings_are_xml_escaped() {
    let paths = AgentPaths::from_home(Path::new("/Users/a&b"));
    let p = plist(Path::new("/opt/<x>/claude-janitor"), &paths);
    assert!(p.contains("<string>/opt/&lt;x&gt;/claude-janitor</string>"));
    assert!(p.contains("<string>/Users/a&amp;b</string>"));
}

#[test]
fn the_runs_also_look_where_install_finds_a_tool() {
    let tmp = tempfile::tempdir().unwrap();
    // As nvm does it: npm and node share a folder of their own.
    let nvm = tmp.path().join("nvm/v24.1.0/bin");
    fs::create_dir_all(&nvm).unwrap();
    for name in ["npm", "node"] {
        fs::write(nvm.join(name), "").unwrap();
        fs::set_permissions(nvm.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let look = |program: &str, path: &str| {
        let mut paths = AgentPaths::from_home(Path::new("/Users/edouard"));
        // The second tool adds no second copy, the missing one adds nothing.
        paths.look_where_found(&[program, "node", "uv"], path);
        paths.path
    };
    let nvm = nvm.to_str().unwrap();
    let usual = AgentPaths::from_home(Path::new("/Users/edouard")).path;
    assert_eq!(look("npm", nvm), format!("{usual}:{nvm}"));
    // The config can name npm by its whole path. Its `node` is next to it.
    let npm = format!("{nvm}/npm");
    assert_eq!(look(&npm, ""), format!("{usual}:{nvm}"));
    // The job starts in another folder, so a relative one is of no use to it.
    assert_eq!(look("npm", &format!("{}{nvm}", "../".repeat(40))), usual);
}

/// A fake launchd for one user: a loaded flag and the calls it saw.
#[derive(Default)]
struct FakeLaunchctl {
    loaded: RefCell<bool>,
    calls: RefCell<Vec<String>>,
    /// Exit codes for the next bootstrap calls (then success).
    bootstrap_fails: RefCell<Vec<i32>>,
}

fn out(status: i32, stderr: &str) -> io::Result<CmdOutput> {
    Ok(CmdOutput {
        status: Some(status),
        stdout: String::new(),
        stderr: stderr.into(),
        timed_out: false,
        aborted_on: None,
    })
}

impl Launchctl for FakeLaunchctl {
    fn run(&self, args: &[String]) -> io::Result<CmdOutput> {
        self.calls.borrow_mut().push(args.join(" "));
        match args[0].as_str() {
            "bootout" => {
                assert_eq!(args[1], "gui/501/com.edouard.claude-janitor");
                if self.loaded.replace(false) {
                    out(0, "")
                } else {
                    out(3, "Boot-out failed: 3: No such process")
                }
            }
            "bootstrap" => {
                assert_eq!(args[1], "gui/501");
                assert!(Path::new(&args[2]).exists(), "plist written first");
                let mut fails = self.bootstrap_fails.borrow_mut();
                if !fails.is_empty() {
                    let code = fails.remove(0);
                    return out(code, "Bootstrap failed");
                }
                if self.loaded.replace(true) {
                    out(37, "Bootstrap failed: 37: Operation already in progress")
                } else {
                    out(0, "")
                }
            }
            other => panic!("unexpected launchctl {other}"),
        }
    }
}

fn agent() -> (tempfile::TempDir, AgentPaths) {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AgentPaths::from_home(tmp.path());
    (tmp, paths)
}

const BIN: &str = "/Users/edouard/.cargo/bin/claude-janitor";

#[test]
fn install_twice_then_uninstall_twice_is_harmless() {
    let (_tmp, paths) = agent();
    let lc = FakeLaunchctl::default();

    install(Path::new(BIN), 501, &paths, &lc).unwrap();
    assert!(*lc.loaded.borrow());
    assert!(paths.logs.is_dir());
    let written = fs::read_to_string(&paths.plist).unwrap();
    assert!(written.contains(BIN));

    install(Path::new(BIN), 501, &paths, &lc).unwrap();
    assert!(*lc.loaded.borrow());

    uninstall(501, &paths, &lc).unwrap();
    assert!(!*lc.loaded.borrow());
    assert!(!paths.plist.exists());
    uninstall(501, &paths, &lc).unwrap();
    assert!(!paths.plist.exists());

    let calls = lc.calls.borrow();
    let plist = paths.plist.display();
    let svc = "bootout gui/501/com.edouard.claude-janitor".to_string();
    assert_eq!(
        *calls,
        vec![
            svc.clone(),
            format!("bootstrap gui/501 {plist}"),
            svc.clone(),
            format!("bootstrap gui/501 {plist}"),
            svc.clone(),
            svc,
        ]
    );
}

#[test]
fn install_retries_a_bootstrap_racing_the_bootout() {
    let (_tmp, paths) = agent();
    let lc = FakeLaunchctl::default();
    lc.bootstrap_fails.borrow_mut().push(5);
    install(Path::new(BIN), 501, &paths, &lc).unwrap();
    assert!(*lc.loaded.borrow());
}

#[test]
fn a_failing_bootstrap_is_an_error() {
    let (_tmp, paths) = agent();
    let lc = FakeLaunchctl::default();
    lc.bootstrap_fails.borrow_mut().push(78);
    let err = install(Path::new(BIN), 501, &paths, &lc).unwrap_err();
    assert!(format!("{err:#}").contains("exit 78"), "{err:#}");
}

#[test]
fn install_refuses_a_relative_program() {
    let (_tmp, paths) = agent();
    let lc = FakeLaunchctl::default();
    assert!(install(Path::new("claude-janitor"), 501, &paths, &lc).is_err());
    assert!(lc.calls.borrow().is_empty());
}

#[derive(Default)]
struct FakeNotifier {
    shown: RefCell<Vec<(String, String)>>,
    fail: bool,
}

impl Notifier for FakeNotifier {
    fn notify(&self, title: &str, message: &str) -> io::Result<()> {
        if self.fail {
            return Err(io::Error::other("osascript missing"));
        }
        self.shown.borrow_mut().push((title.into(), message.into()));
        Ok(())
    }
}

fn record(freed: u64, dry_run: bool) -> RunRecord {
    RunRecord {
        started_at: String::new(),
        finished_at: String::new(),
        dry_run,
        status: "completed".into(),
        stop_reason: String::new(),
        floor: 0,
        cap: 0,
        free_before: Some(10_000_000_000),
        free_after: Some(10_000_000_000 + freed),
        freed_total: freed,
        freed_by_bucket: BTreeMap::new(),
        actions: Vec::new(),
    }
}

#[test]
fn notifies_only_when_a_real_run_freed_more_than_half_a_gb() {
    let n = FakeNotifier::default();
    assert_eq!(notify_run(&record(500_000_000, false), &n).unwrap(), None);
    assert_eq!(notify_run(&record(3_000_000_000, true), &n).unwrap(), None);
    assert_eq!(notify_run(&record(0, false), &n).unwrap(), None);
    assert!(n.shown.borrow().is_empty());

    let msg = notify_run(&record(2_340_000_000, false), &n).unwrap();
    assert_eq!(msg.as_deref(), Some("🧹 freed 2.3 GB (now 12.3 GB free)"));
    assert_eq!(
        *n.shown.borrow(),
        vec![(
            TITLE.to_string(),
            "🧹 freed 2.3 GB (now 12.3 GB free)".to_string()
        )]
    );
}

#[test]
fn a_notifier_failure_is_returned_not_panicked() {
    let n = FakeNotifier {
        fail: true,
        ..Default::default()
    };
    assert!(notify_run(&record(2_000_000_000, false), &n).is_err());
    assert!(notify_run(&record(1, false), &n).unwrap().is_none());
}
