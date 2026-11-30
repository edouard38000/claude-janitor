//! CLI wiring only: real probe, clock, command runner and paths. All logic
//! lives in the library and is tested there.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use claude_janitor::bucket::Bucket;
use claude_janitor::clock::{Clock, SystemClock};
use claude_janitor::command::SystemRunner;
use claude_janitor::config::{Config, GB, PACKAGE_CACHES, SESSION_SCRATCH, WORKTREE_TARGETS};
use claude_janitor::disk::StatvfsProbe;
use claude_janitor::guard::{Guard, TARGET_ROOT};
use claude_janitor::in_use::{CargoQueueFiles, InUseCheck, Lsof, PsTable, SysProcesses};
use claude_janitor::launchd::{self, AgentPaths, SystemLaunchctl};
use claude_janitor::notify::{notify_run, Osascript};
use claude_janitor::package_caches::{PackageCaches, UvFallback};
use claude_janitor::report::{format_actions, format_report, format_unreachable};
use claude_janitor::runlog::{RunLog, STATUS_FAILED};
use claude_janitor::runner::Runner;
use claude_janitor::session_scratch::SessionScratch;
use claude_janitor::unreachable::{
    bucket_roots, notice_after_run, NoticeCtx, NoticeStore, PduScan,
};
use claude_janitor::worktree_targets::{GhPrLookup, WorktreeTargets};

#[derive(Parser)]
#[command(
    version,
    about = "Frees disk space taken by regenerable files Claude sessions leave behind"
)]
struct Cli {
    /// Config file (default: ~/.config/claude-janitor/config.toml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Do one Run (the default).
    Run {
        /// Log the planned actions without deleting anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show the last Runs from the Run log.
    Report {
        /// How many Runs to show.
        #[arg(short = 'n', long, default_value_t = 10)]
        last: usize,
        /// Print the raw JSON lines.
        #[arg(long)]
        json: bool,
    },
    /// Install the hourly LaunchAgent for this binary and load it.
    Install,
    /// Unload the LaunchAgent and remove its plist.
    Uninstall,
}

/// Where everything lives, derived from the home dir.
struct Paths {
    home: PathBuf,
    config: PathBuf,
    log: PathBuf,
    lock: PathBuf,
    notice: PathBuf,
    pip_dir: PathBuf,
    uv_lock: PathBuf,
    uv_state: PathBuf,
    scratch_base: PathBuf,
    cargo_queue: PathBuf,
}

impl Paths {
    fn from_home(home: &Path) -> Paths {
        let logs = home.join("Library/Logs/claude-janitor");
        Paths {
            home: home.to_path_buf(),
            config: home.join(".config/claude-janitor/config.toml"),
            log: logs.join("runs.jsonl"),
            lock: logs.join("run.lock"),
            notice: logs.join("unreachable.json"),
            pip_dir: home.join("Library/Caches/pip"),
            uv_lock: home.join(".cache/uv/.lock"),
            uv_state: logs.join("uv-skips.json"),
            scratch_base: PathBuf::from("/private/tmp"),
            cargo_queue: home.join(".cache/cargo-queue"),
        }
    }
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("claude-janitor: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> Result<ExitCode> {
    let cli = Cli::parse();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        .context("HOME is not set to an absolute path")?;
    let paths = Paths::from_home(&home);
    let log = RunLog::new(&paths.log);

    let uid = rustix::process::getuid().as_raw();

    match cli.cmd.unwrap_or(Cmd::Run { dry_run: false }) {
        Cmd::Install => {
            let program = std::env::current_exe()
                .and_then(|p| p.canonicalize())
                .context("finding this binary's path")?;
            let agent = AgentPaths::from_home(&paths.home);
            launchd::install(&program, uid, &agent, &SystemLaunchctl)?;
            println!(
                "installed {} (runs {} run hourly); logs in {}",
                agent.plist.display(),
                program.display(),
                agent.logs.display()
            );
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Uninstall => {
            let agent = AgentPaths::from_home(&paths.home);
            launchd::uninstall(uid, &agent, &SystemLaunchctl)?;
            println!("uninstalled {}", launchd::LABEL);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Report { last, json } => {
            let lines = log.last_lines(last)?;
            if json {
                for l in lines {
                    println!("{l}");
                }
            } else {
                print!("{}", format_report(&lines));
                match NoticeStore::new(&paths.notice).load() {
                    Ok(Some(n)) => print!("{}", format_unreachable(&n, &paths.home)),
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!("claude-janitor: can't read {}: {e}", paths.notice.display())
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Run { dry_run } => {
            let config_path = cli.config.unwrap_or(paths.config.clone());
            let config = Config::load(&config_path, &paths.home)?;
            let builtin = Guard::builtin(&paths.home, &paths.scratch_base, uid);
            // Bucket roots, so the can't-free scan skips them (~/code is not one).
            let bucket_roots = bucket_roots(builtin.allow_roots(), &paths.home);
            let guard = builtin.narrowed(config.allow_roots.as_deref(), &config.extra_deny);
            let sessions_root = paths.scratch_base.join(format!("claude-{uid}"));
            let cargo_queue = CargoQueueFiles {
                dir: paths.cargo_queue.clone(),
            };
            let in_use = InUseCheck {
                procs: &PsTable,
                open_files: &Lsof,
                processes: &SysProcesses,
                cargo_queue: &cargo_queue,
                sessions_root: sessions_root.clone(),
            };
            let mut buckets: Vec<Box<dyn Bucket>> = Vec::new();
            for name in &config.buckets {
                if name == PACKAGE_CACHES {
                    buckets.push(Box::new(
                        PackageCaches::new(&paths.pip_dir).with_uv_fallback(UvFallback {
                            lock: paths.uv_lock.clone(),
                            state: paths.uv_state.clone(),
                            notifier: Box::new(Osascript),
                        }),
                    ));
                } else if name == SESSION_SCRATCH {
                    buckets.push(Box::new(SessionScratch {
                        root: sessions_root.clone(),
                    }));
                } else if name == WORKTREE_TARGETS {
                    buckets.push(Box::new(WorktreeTargets {
                        code_root: paths.home.join(TARGET_ROOT),
                        prs: Box::new(GhPrLookup {
                            runner: SystemRunner,
                        }),
                    }));
                }
            }
            let probe = StatvfsProbe {
                path: paths.home.clone(),
            };
            let runner = Runner {
                config: &config,
                probe: &probe,
                clock: &SystemClock,
                guard: &guard,
                commands: &SystemRunner,
                in_use: &in_use,
                buckets,
                log: &log,
                lock_path: paths.lock.clone(),
            };
            let rec = runner.run(dry_run)?;
            let gb = |b: Option<u64>| b.map_or("?".into(), |b| format!("{:.1} GB", b as f64 / GB));
            println!(
                "{}{}: {} ({} actions), free {} -> {}, {} {:.1} GB",
                if dry_run { "dry run " } else { "" },
                rec.status,
                rec.stop_reason,
                rec.actions.len(),
                gb(rec.free_before),
                gb(rec.free_after),
                if dry_run { "would free" } else { "freed" },
                rec.freed_total as f64 / GB,
            );
            if dry_run {
                print!("{}", format_actions(&rec, &paths.home));
            }
            // A notifier failure never fails the Run.
            if let Err(e) = notify_run(&rec, &Osascript) {
                eprintln!("claude-janitor: notification failed: {e}");
            }
            // End-of-Run hook: the Unreachable Floor notice, at most once a day.
            let store = NoticeStore::new(&paths.notice);
            let notice_ctx = NoticeCtx {
                home: &paths.home,
                excluded: &bucket_roots,
                scan: &PduScan,
                store: &store,
                notifier: &Osascript,
                now: SystemClock.now(),
            };
            match notice_after_run(&rec, &notice_ctx) {
                Ok(Some(n)) => print!("{}", format_unreachable(&n, &paths.home)),
                Ok(None) => {}
                Err(e) => eprintln!("claude-janitor: Unreachable Floor notice failed: {e}"),
            }
            Ok(if rec.status == STATUS_FAILED {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
    }
}
