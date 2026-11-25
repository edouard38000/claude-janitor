//! CLI wiring only: real probe, clock, command runner and paths. All logic
//! lives in the library and is tested there.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use claude_janitor::bucket::Bucket;
use claude_janitor::clock::SystemClock;
use claude_janitor::command::SystemRunner;
use claude_janitor::config::{Config, GB, PACKAGE_CACHES};
use claude_janitor::disk::StatvfsProbe;
use claude_janitor::guard::Guard;
use claude_janitor::package_caches::PackageCaches;
use claude_janitor::report::format_report;
use claude_janitor::runlog::{RunLog, STATUS_FAILED};
use claude_janitor::runner::Runner;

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
}

/// Where everything lives, derived from the home dir.
struct Paths {
    home: PathBuf,
    config: PathBuf,
    log: PathBuf,
    lock: PathBuf,
    pip_dir: PathBuf,
    scratch_base: PathBuf,
}

impl Paths {
    fn from_home(home: &Path) -> Paths {
        let logs = home.join("Library/Logs/claude-janitor");
        Paths {
            home: home.to_path_buf(),
            config: home.join(".config/claude-janitor/config.toml"),
            log: logs.join("runs.jsonl"),
            lock: logs.join("run.lock"),
            pip_dir: home.join("Library/Caches/pip"),
            scratch_base: PathBuf::from("/private/tmp"),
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

    match cli.cmd.unwrap_or(Cmd::Run { dry_run: false }) {
        Cmd::Report { last, json } => {
            let lines = log.last_lines(last)?;
            if json {
                for l in lines {
                    println!("{l}");
                }
            } else {
                print!("{}", format_report(&lines));
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Run { dry_run } => {
            let config_path = cli.config.unwrap_or(paths.config.clone());
            let config = Config::load(&config_path, &paths.home)?;
            let uid = rustix::process::getuid().as_raw();
            let guard = Guard::builtin(&paths.home, &paths.scratch_base, uid)
                .narrowed(config.allow_roots.as_deref(), &config.extra_deny);
            let mut buckets: Vec<Box<dyn Bucket>> = Vec::new();
            for name in &config.buckets {
                if name == PACKAGE_CACHES {
                    buckets.push(Box::new(PackageCaches::new(&paths.pip_dir)));
                }
                // session-scratch arrives with ticket #3.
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
            Ok(if rec.status == STATUS_FAILED {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
    }
}
