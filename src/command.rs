//! Command seam: bucket commands (uv, npm) run through [`CommandRunner`], so
//! tests use a fake and never touch real caches.

use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub timeout: Duration,
    /// Kill the command as soon as its stderr contains one of these
    /// (case-insensitive), e.g. uv announcing it waits for a cache lock.
    pub abort_on_stderr: Vec<String>,
}

impl CommandSpec {
    pub fn display(&self) -> String {
        std::iter::once(self.program.as_str())
            .chain(self.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CmdOutput {
    /// Exit code; `None` when killed (timeout, abort) or ended by a signal.
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    /// The `abort_on_stderr` pattern that matched, if the command was aborted.
    pub aborted_on: Option<String>,
}

/// Where `program` is found on `path`, by the rule a command is started with:
/// a name with a `/` in it is a path of its own.
pub fn find_program(program: &str, path: &str) -> Option<PathBuf> {
    let can_run = |p: &PathBuf| {
        fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        return Some(PathBuf::from(program)).filter(can_run);
    }
    std::env::split_paths(path)
        .map(|dir| dir.join(program))
        .find(can_run)
}

pub trait CommandRunner {
    /// Run `spec`. `Err` means it could not be started (e.g. not found).
    fn run(&self, spec: &CommandSpec) -> io::Result<CmdOutput>;
}

/// The real runner: spawns the process, enforces the timeout and the abort
/// patterns, and kills it when either fires.
pub struct SystemRunner;

fn matched(stderr: &str, patterns: &[String]) -> Option<String> {
    let low = stderr.to_lowercase();
    patterns
        .iter()
        .find(|p| low.contains(&p.to_lowercase()))
        .cloned()
}

impl CommandRunner for SystemRunner {
    fn run(&self, spec: &CommandSpec) -> io::Result<CmdOutput> {
        let mut child = Command::new(&spec.program)
            .args(&spec.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Own process group, so a timeout or abort kills its children too
            // (an orphan holding the pipes would block the reader threads).
            .process_group(0)
            .spawn()?;
        let mut out_pipe = child.stdout.take().expect("piped stdout");
        let mut err_pipe = child.stderr.take().expect("piped stderr");
        let stdout_t = thread::spawn(move || {
            let mut s = Vec::new();
            let _ = out_pipe.read_to_end(&mut s);
            String::from_utf8_lossy(&s).into_owned()
        });
        let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let stderr_t = {
            let buf = Arc::clone(&stderr_buf);
            thread::spawn(move || {
                let mut chunk = [0u8; 4096];
                while let Ok(n) = err_pipe.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    buf.lock()
                        .expect("stderr buffer")
                        .extend_from_slice(&chunk[..n]);
                }
            })
        };

        let pid = rustix::process::Pid::from_child(&child);
        // Kill the command's whole process group, so background children
        // can't keep the pipes (and the reader threads) open.
        let kill_group = || {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        };
        let start = Instant::now();
        let mut out = CmdOutput::default();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    out.status = status.code();
                    // Readers still open shortly after the exit mean a
                    // leftover child holds the pipes (its group, and so the
                    // pgid, is still alive): kill it rather than hang the Run.
                    let grace = Instant::now();
                    while !(stdout_t.is_finished() && stderr_t.is_finished())
                        && grace.elapsed() < Duration::from_secs(2)
                    {
                        thread::sleep(Duration::from_millis(20));
                    }
                    if !(stdout_t.is_finished() && stderr_t.is_finished()) {
                        kill_group();
                    }
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    kill_group();
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(e);
                }
            }
            let so_far =
                String::from_utf8_lossy(&stderr_buf.lock().expect("stderr buffer")).into_owned();
            if let Some(p) = matched(&so_far, &spec.abort_on_stderr) {
                out.aborted_on = Some(p);
            } else if start.elapsed() >= spec.timeout {
                out.timed_out = true;
            }
            if out.aborted_on.is_some() || out.timed_out {
                kill_group();
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        out.stdout = stdout_t.join().unwrap_or_default();
        let _ = stderr_t.join();
        out.stderr =
            String::from_utf8_lossy(&stderr_buf.lock().expect("stderr buffer")).into_owned();
        if out.aborted_on.is_none() && out.status != Some(0) {
            out.aborted_on = matched(&out.stderr, &spec.abort_on_stderr);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str, timeout_ms: u64, abort: &[&str]) -> CommandSpec {
        CommandSpec {
            program: "sh".into(),
            args: vec!["-c".into(), script.into()],
            timeout: Duration::from_millis(timeout_ms),
            abort_on_stderr: abort.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn captures_exit_code_and_output() {
        let out = SystemRunner
            .run(&sh("echo hi; echo oops >&2; exit 3", 5000, &[]))
            .unwrap();
        assert_eq!(out.status, Some(3));
        assert_eq!(out.stdout.trim(), "hi");
        assert_eq!(out.stderr.trim(), "oops");
        assert!(!out.timed_out);
    }

    #[test]
    fn aborts_when_stderr_matches() {
        let start = Instant::now();
        let out = SystemRunner
            .run(&sh(
                "echo 'Cache is currently In-Use, waiting' >&2; sleep 10",
                20_000,
                &["in-use"],
            ))
            .unwrap();
        assert_eq!(out.aborted_on.as_deref(), Some("in-use"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn kills_on_timeout() {
        let start = Instant::now();
        // The child forks a grandchild that holds the pipes.
        let out = SystemRunner
            .run(&sh("sleep 10 & sleep 10; wait", 300, &[]))
            .unwrap();
        assert!(out.timed_out);
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(out.status, None);
    }

    #[test]
    fn a_background_grandchild_does_not_hang_the_run() {
        let start = Instant::now();
        let out = SystemRunner
            .run(&sh("sleep 10 & exit 0", 20_000, &[]))
            .unwrap();
        assert_eq!(out.status, Some(0));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_successful_command_is_not_marked_aborted() {
        // The pattern shows up only once the command has exited 0.
        let out = SystemRunner
            .run(&sh(
                "sleep 0.3; echo 'was in-use' >&2; exit 0",
                20_000,
                &["in-use"],
            ))
            .unwrap();
        assert_eq!(out.status, Some(0));
        assert_eq!(out.aborted_on, None);
    }

    #[test]
    fn missing_program_is_an_error() {
        let spec = CommandSpec {
            program: "claude-janitor-no-such-program".into(),
            args: vec![],
            timeout: Duration::from_secs(1),
            abort_on_stderr: vec![],
        };
        assert!(SystemRunner.run(&spec).is_err());
    }
}
