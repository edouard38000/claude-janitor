//! What a person sees: the built program itself, always with a temp dir as its
//! home, an empty environment and a config that enables only the caches in that
//! home. `install` and a real Run are never started here.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

/// Run the program with `home` as its home and give back what it prints.
fn janitor(home: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_claude-janitor"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let errors = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}{errors}");
    text
}

#[test]
fn a_first_dry_run_shows_the_plan_and_says_nothing_would_go_now() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".config/claude-janitor");
    fs::create_dir_all(&config).unwrap();
    // Any disk has more free space than this Floor.
    fs::write(
        config.join("config.toml"),
        "floor_gb = 0\nbuckets = [\"package-caches\"]\n",
    )
    .unwrap();
    let pip = home.path().join("Library/Caches/pip");
    fs::create_dir_all(&pip).unwrap();
    let old = pip.join("old-wheel");
    fs::write(&old, "x").unwrap();
    let written = SystemTime::now() - Duration::from_secs(90 * 24 * 3600);
    let file = fs::File::options().write(true).open(&old).unwrap();
    file.set_modified(written).unwrap();

    let text = janitor(home.path(), &["run", "--dry-run"]);
    assert!(text.contains("uv cache prune"), "{text}");
    assert!(text.contains("Library/Caches/pip/old-wheel"), "{text}");
    let last = text.lines().last().unwrap();
    assert!(
        last.starts_with("A real Run would delete nothing right now: "),
        "{text}"
    );
    assert!(last.contains("the Floor of 0.0 GB"), "{text}");
    assert!(old.exists());
}

#[test]
fn report_names_the_tools_the_hourly_run_does_not_find() {
    let home = tempfile::tempdir().unwrap();
    let tools = home.path().join("tools & more");
    fs::create_dir_all(&tools).unwrap();
    for (name, mode) in [("uv", 0o755), ("npm", 0o644)] {
        fs::write(tools.join(name), "").unwrap();
        fs::set_permissions(tools.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
    // The job as an earlier `install` left it: its Runs look in this one folder.
    let agents = home.path().join("Library/LaunchAgents");
    fs::create_dir_all(&agents).unwrap();
    let path = tools.to_str().unwrap().replace('&', "&amp;");
    fs::write(
        agents.join("com.edouard.claude-janitor.plist"),
        format!("<dict>\n\t<key>PATH</key>\n\t<string>{path}</string>\n</dict>\n"),
    )
    .unwrap();

    let text = janitor(home.path(), &["report"]);
    let missing = |tool: &str| text.contains(&format!("{tool} was not found"));
    assert!(missing("npm"), "a file that can't be run is no npm: {text}");
    assert!(missing("gh"), "{text}");
    assert!(!missing("uv"), "{text}");
    // Scripts read this one: Run log lines only.
    assert_eq!(janitor(home.path(), &["report", "--json"]), "");
}

#[test]
fn version_names_the_commit_it_was_built_from() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let mut expected = format!("claude-janitor {}", env!("CARGO_PKG_VERSION"));
    // A downloaded archive has no `.git`: the version stands alone.
    if Path::new(dir).join(".git").exists() {
        let git = Command::new("git")
            .args(["-C", dir, "rev-parse", "--short", "HEAD"])
            .output()
            .unwrap();
        let commit = String::from_utf8(git.stdout).unwrap();
        expected += &format!(" ({})", commit.trim());
    }
    let home = tempfile::tempdir().unwrap();
    assert_eq!(janitor(home.path(), &["--version"]).trim_end(), expected);
}
