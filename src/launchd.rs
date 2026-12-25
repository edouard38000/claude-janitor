//! The LaunchAgent: `install` writes
//! `~/Library/LaunchAgents/com.edouard.claude-janitor.plist` and bootstraps it
//! into `gui/<uid>`; `uninstall` boots it out and removes the plist. Both are
//! idempotent. `launchctl` sits behind [`Launchctl`] so tests use a fake.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::command::{find_program, CmdOutput, CommandRunner, CommandSpec, SystemRunner};

pub const LABEL: &str = "com.edouard.claude-janitor";
/// Where the Runs look for uv, npm and gh, since launchd's own PATH is
/// minimal: Homebrew on Apple silicon, the system, Homebrew on Intel.
const USUAL_PATH: &str = "/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin";
pub const START_INTERVAL_SECS: u32 = 3600;
pub const NICE: i32 = 10;

/// Runs `launchctl` with the given arguments.
pub trait Launchctl {
    fn run(&self, args: &[String]) -> io::Result<CmdOutput>;
}

/// The real `/bin/launchctl`.
pub struct SystemLaunchctl;

impl Launchctl for SystemLaunchctl {
    fn run(&self, args: &[String]) -> io::Result<CmdOutput> {
        SystemRunner.run(&CommandSpec {
            program: "/bin/launchctl".into(),
            args: args.to_vec(),
            timeout: Duration::from_secs(60),
            abort_on_stderr: vec![],
        })
    }
}

/// Where the agent's files go and where its Runs look for programs, from the
/// home dir.
#[derive(Debug, Clone)]
pub struct AgentPaths {
    pub plist: PathBuf,
    pub logs: PathBuf,
    pub home: PathBuf,
    /// The PATH of its Runs.
    pub path: String,
}

impl AgentPaths {
    pub fn from_home(home: &Path) -> AgentPaths {
        AgentPaths {
            plist: home.join(format!("Library/LaunchAgents/{LABEL}.plist")),
            logs: home.join("Library/Logs/claude-janitor"),
            home: home.to_path_buf(),
            // uv's own installer puts it in ~/.local/bin.
            path: format!("{USUAL_PATH}:{}", home.join(".local/bin").display()),
        }
    }

    /// Look last in the folders where `programs` are found on `path` now: nvm,
    /// say, keeps npm in a folder of its own.
    pub fn look_where_found(&mut self, programs: &[&str], path: &str) {
        for program in programs {
            let found = find_program(program, path);
            let Some(dir) = found.as_deref().and_then(Path::parent) else {
                continue;
            };
            let dir = dir.to_string_lossy();
            let known = self.path.split(':').any(|d| d == dir);
            if dir.starts_with('/') && !dir.contains(':') && !known {
                self.path = format!("{}:{dir}", self.path);
            }
        }
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

fn string(p: &Path) -> String {
    format!("<string>{}</string>", xml_escape(&p.to_string_lossy()))
}

/// The plist for running `program run` hourly at background priority.
pub fn plist(program: &Path, paths: &AgentPaths) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		{program}
		<string>run</string>
	</array>
	<key>EnvironmentVariables</key>
	<dict>
		<key>PATH</key>
		<string>{path}</string>
		<key>HOME</key>
		{home}
	</dict>
	<key>StartInterval</key>
	<integer>{START_INTERVAL_SECS}</integer>
	<key>RunAtLoad</key>
	<true/>
	<key>ProcessType</key>
	<string>Background</string>
	<key>LowPriorityIO</key>
	<true/>
	<key>Nice</key>
	<integer>{NICE}</integer>
	<key>StandardOutPath</key>
	{stdout}
	<key>StandardErrorPath</key>
	{stderr}
</dict>
</plist>
"#,
        program = string(program),
        path = xml_escape(&paths.path),
        home = string(&paths.home),
        stdout = string(&paths.logs.join("launchd.out.log")),
        stderr = string(&paths.logs.join("launchd.err.log")),
    )
}

/// The PATH in an installed plist's text, as [`plist`] writes it.
pub fn path_in(plist: &str) -> Option<String> {
    let (_, rest) = plist.split_once("<key>PATH</key>")?;
    let (_, rest) = rest.split_once("<string>")?;
    let (path, _) = rest.split_once("</string>")?;
    Some(xml_unescape(path))
}

fn service(uid: u32) -> String {
    format!("gui/{uid}/{LABEL}")
}

/// What launchctl says when the agent isn't loaded: `bootout` exits 3 ("No
/// such process") or 113 ("Could not find specified service").
fn not_loaded(out: &CmdOutput) -> bool {
    let text = format!("{} {}", out.stdout, out.stderr).to_ascii_lowercase();
    matches!(out.status, Some(3) | Some(113))
        || ["no such process", "could not find specified service"]
            .iter()
            .any(|p| text.contains(p))
}

fn describe(out: &CmdOutput) -> String {
    format!(
        "exit {}: {}",
        out.status
            .map_or_else(|| "by signal".to_string(), |c| c.to_string()),
        format!("{} {}", out.stderr.trim(), out.stdout.trim()).trim()
    )
}

/// Boot the agent out of `gui/<uid>`; "not loaded" is fine.
fn bootout(uid: u32, launchctl: &dyn Launchctl) -> Result<()> {
    let out = launchctl
        .run(&["bootout".into(), service(uid)])
        .context("running launchctl bootout")?;
    if out.status == Some(0) || not_loaded(&out) {
        Ok(())
    } else {
        bail!(
            "launchctl bootout {} failed, {}",
            service(uid),
            describe(&out)
        )
    }
}

/// Write the plist (atomically) and (re)load the agent. Safe to repeat.
pub fn install(
    program: &Path,
    uid: u32,
    paths: &AgentPaths,
    launchctl: &dyn Launchctl,
) -> Result<()> {
    if !program.is_absolute() {
        bail!("program path {} is not absolute", program.display());
    }
    let dir = paths.plist.parent().context("plist has no parent dir")?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    fs::create_dir_all(&paths.logs)
        .with_context(|| format!("creating {}", paths.logs.display()))?;
    let tmp = paths.plist.with_extension("plist.tmp");
    fs::write(&tmp, plist(program, paths))
        .and_then(|()| fs::rename(&tmp, &paths.plist))
        .with_context(|| format!("writing {}", paths.plist.display()))?;

    bootout(uid, launchctl)?;
    let args = [
        "bootstrap".to_string(),
        format!("gui/{uid}"),
        paths.plist.to_string_lossy().into_owned(),
    ];
    // Right after a bootout, launchd may still be tearing the old job down
    // and bootstrap fails with "Input/output error" (5): retry a few times.
    let mut last = None;
    for attempt in 0..5 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(500));
        }
        let out = launchctl
            .run(&args)
            .context("running launchctl bootstrap")?;
        if out.status == Some(0) {
            return Ok(());
        }
        let retry = out.status == Some(5);
        last = Some(out);
        if !retry {
            break;
        }
    }
    let out = last.expect("at least one attempt");
    bail!(
        "launchctl bootstrap gui/{uid} {} failed, {}",
        paths.plist.display(),
        describe(&out)
    )
}

/// Boot the agent out and remove the plist. Safe to repeat.
pub fn uninstall(uid: u32, paths: &AgentPaths, launchctl: &dyn Launchctl) -> Result<()> {
    bootout(uid, launchctl)?;
    match fs::remove_file(&paths.plist) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", paths.plist.display())),
    }
}
