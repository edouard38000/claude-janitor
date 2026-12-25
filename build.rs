//! Makes the text `--version` prints: the version and, when built from a git
//! checkout, the short commit. A downloaded archive has no `.git` and prints
//! the version alone.

use std::path::Path;
use std::process::Command;

/// What `git` prints; `None` if it fails or isn't installed.
fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    out.status.success().then(|| text.trim().to_string())
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let mut version = env!("CARGO_PKG_VERSION").to_string();
    // Without a `.git` here, git would answer for a repository around the folder.
    if Path::new(".git").exists() {
        // Changes each time HEAD moves: a commit, a pull, a checkout.
        if let Some(log) = git(&["rev-parse", "--git-path", "logs/HEAD"]) {
            println!("cargo:rerun-if-changed={log}");
        }
        if let Some(commit) = git(&["rev-parse", "--short", "HEAD"]) {
            version += &format!(" ({commit})");
        }
    }
    println!("cargo:rustc-env=JANITOR_VERSION={version}");
}
