//! What a person sees: the built program itself, always with a temp dir as its
//! home, an empty environment and a config that enables only the caches in that
//! home. `install` and a real Run are never started here.

use std::fs;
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
