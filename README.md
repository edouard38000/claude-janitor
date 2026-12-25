<a id="readme-top"></a>

<!-- PROJECT SHIELDS -->
[![Contributors][contributors-shield]][contributors-url]
[![Stargazers][stars-shield]][stars-url]
[![Issues][issues-shield]][issues-url]
[![License: MIT][license-shield]][license-url]
[![CI][ci-shield]][ci-url]



<!-- PROJECT LOGO -->
<br />
<div align="center">
  <h3 align="center">🧹 claude-janitor</h3>

  <p align="center">
    A capped, always-on background job for macOS that frees disk space taken by the regenerable files Claude Code sessions leave behind.
    <br />
    <a href="#usage"><strong>Explore the docs »</strong></a>
    <br />
    <br />
    <a href="https://github.com/edouard38000/claude-janitor/issues/new?labels=bug">Report Bug</a>
    &middot;
    <a href="https://github.com/edouard38000/claude-janitor/issues/new?labels=enhancement">Request Feature</a>
  </p>
</div>

> [!WARNING]
> **claude-janitor deletes files.** Every hour, while free space is below the Floor, it removes caches, session scratch folders, Cargo `target/` dirs and model files it judges regenerable and Idle. Every deletion goes through [the Guard](#the-guard), and `claude-janitor run --dry-run` shows what a Run would delete without deleting anything: try it first.

> [!IMPORTANT]
> **macOS only.** It runs as a launchd LaunchAgent, reads free space on the home volume and sends macOS notifications.



<!-- TABLE OF CONTENTS -->
<details>
  <summary>Table of Contents</summary>
  <ol>
    <li>
      <a href="#about-the-project">About The Project</a>
      <ul>
        <li><a href="#built-with">Built With</a></li>
      </ul>
    </li>
    <li>
      <a href="#getting-started">Getting Started</a>
      <ul>
        <li><a href="#prerequisites">Prerequisites</a></li>
        <li><a href="#installation">Installation</a></li>
        <li><a href="#updating">Updating</a></li>
      </ul>
    </li>
    <li>
      <a href="#usage">Usage</a>
      <ul>
        <li><a href="#commands">Commands</a></li>
        <li><a href="#running-hourly-install--uninstall">Running hourly: install / uninstall</a></li>
        <li><a href="#what-a-run-does">What a Run does</a></li>
        <li><a href="#unreachable-floor-notice">Unreachable Floor notice</a></li>
        <li><a href="#package-caches-bucket">Package caches Bucket</a></li>
        <li><a href="#session-scratch-bucket">Session scratch Bucket</a></li>
        <li><a href="#worktree-targets-bucket">Worktree targets Bucket</a></li>
        <li><a href="#model-caches-bucket">Model caches Bucket</a></li>
        <li><a href="#the-in-use-check">The In-use check</a></li>
        <li><a href="#the-guard">The Guard</a></li>
        <li><a href="#config">Config</a></li>
      </ul>
    </li>
    <li><a href="#roadmap">Roadmap</a></li>
    <li>
      <a href="#contributing">Contributing</a>
      <ul>
        <li><a href="#top-contributors">Top contributors</a></li>
      </ul>
    </li>
    <li><a href="#license">License</a></li>
    <li><a href="#contact">Contact</a></li>
    <li><a href="#acknowledgments">Acknowledgments</a></li>
  </ol>
</details>



<!-- ABOUT THE PROJECT -->
## About The Project

Claude Code sessions leave a lot behind on a Mac: package caches (uv, npm, pip), per-session scratch folders under `/private/tmp`, Cargo `target/` dirs in every worktree, and Hugging Face and torch model downloads. All of it can be regenerated, and it fills the disk fast when several sessions build in parallel.

claude-janitor is for Mac users who run Claude Code sessions. It runs every hour in the background and does nothing while free space is at or above the Floor (60 GB by default). Below it, it works through its Buckets in order and stops once free space is back at the Floor or the Run has freed the Per-run cap (20 GB by default). It never deletes anything a live session, a running process or a queued build is using ([the In-use check](#the-in-use-check)), and every deletion goes through [the Guard](#the-guard), a compiled-in allowlist and denylist that the config can only narrow. When nothing it is allowed to clean is left and the disk is still below the Floor, it tells you where the space is instead ([Unreachable Floor notice](#unreachable-floor-notice)).

The words it uses (Run, Floor, Per-run cap, Bucket, Idle, Guard) are defined in [`GLOSSARY.md`](GLOSSARY.md); design decisions are in [`docs/adr/`](docs/adr/).

<p align="right">(<a href="#readme-top">back to top</a>)</p>

### Built With

* [![Rust][Rust-badge]][Rust-url] The CLI.
* [![clap][clap-badge]][clap-url] The command line.
* [rustix](https://github.com/bytecodealliance/rustix) Free-space probe (statvfs) and `O_NOFOLLOW` directory file descriptors for safe removal.
* [parallel-disk-usage](https://github.com/KSXGitHub/parallel-disk-usage) The home-volume scan behind the Unreachable Floor notice, used as a library.
* [launchd](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html) Runs it hourly as a LaunchAgent.

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- GETTING STARTED -->
## Getting Started

### Prerequisites

* macOS
* A Rust toolchain with `cargo` ([rustup.rs](https://rustup.rs))

### Installation

1. Clone the repo
   ```sh
   git clone https://github.com/edouard38000/claude-janitor.git
   cd claude-janitor
   ```
2. Install the binary (to `~/.cargo/bin/claude-janitor`)
   ```sh
   cargo install --path .
   ```
3. See what a Run would delete, without deleting anything
   ```sh
   ~/.cargo/bin/claude-janitor run --dry-run
   ```
   With enough free space a real Run deletes nothing. The dry run says so, and still lists the most one Run would delete once the disk fills up.
4. Run it hourly, from the installed copy (see [Running hourly](#running-hourly-install--uninstall))
   ```sh
   ~/.cargo/bin/claude-janitor install
   ```

### Updating

In the folder you cloned, get the new version, build it, and run `install` again so that the hourly job gets its new settings too:

```sh
git pull
cargo install --path .
~/.cargo/bin/claude-janitor install
```

`~/.cargo/bin/claude-janitor --version` shows the version and the commit it was built from, such as `claude-janitor 0.1.0 (f4a73cf)`. Compare that commit with the one `git log -1 --oneline` shows. A copy built from a downloaded archive, without git, shows only the version.

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- USAGE EXAMPLES -->
## Usage

### Commands

```bash
cargo install --path .          # installs ~/.cargo/bin/claude-janitor
claude-janitor run --dry-run    # log and list what a Run would do (size, reason), delete nothing
claude-janitor run              # one Run (also the default with no subcommand)
claude-janitor report           # the last 10 Runs, one line each, then the last can't-free list and any missing tool
claude-janitor report -n 50     # the last 50
claude-janitor report --json    # the raw Run log lines (JSON Lines)
claude-janitor install          # run hourly via launchd (see below)
claude-janitor uninstall        # stop and remove the LaunchAgent
claude-janitor --version        # the version and the commit it was built from
```

`run` reads its config from `~/.config/claude-janitor/config.toml`, or from `--config <path>` (see [Config](#config)).

### Running hourly: install / uninstall

`claude-janitor install` writes `~/Library/LaunchAgents/com.edouard.claude-janitor.plist` and loads it into `gui/<uid>` (`launchctl bootout` of any old copy, then `launchctl bootstrap`). The agent runs `<this binary> run` at load and every hour (StartInterval 3600) with ProcessType Background, LowPriorityIO and Nice 10; its stdout/stderr go to `~/Library/Logs/claude-janitor/launchd.{out,err}.log`. The program is the canonical path of the binary you ran `install` with, so install from the copy you keep (`cargo install --path .`, then `~/.cargo/bin/claude-janitor install`). Re-run `install` if that binary moves.

launchd itself looks for programs only in the system's folders, so the plist sets `HOME` and a `PATH` (the list of folders to look in): Homebrew's folder on Apple silicon (`/opt/homebrew/bin`), the system's folders, Homebrew's on Intel (`/usr/local/bin`), `~/.local/bin`, where uv's own installer puts it, and any other folder where `install` finds `uv`, `npm` or `gh` on your terminal's `PATH` (nvm, for example, keeps npm in a folder of its own). If one of these tools is not found, `install` and `report` say so, with what you lose without it. A tool can also move later (nvm gives npm a new folder with each version of Node): run `install` again then.

`claude-janitor uninstall` boots the agent out and removes the plist. Both commands are idempotent. Check it with `launchctl print gui/$(id -u)/com.edouard.claude-janitor`.

When a real (not dry) Run frees more than 0.5 GB, a macOS notification says "🧹 freed X GB (now Y GB free)". A failing notification never fails the Run.

### What a Run does

A Run:

1. takes a non-blocking lock (`~/Library/Logs/claude-janitor/run.lock`); if another Run holds it, logs a `skipped: overlapping` Run and exits 0;
2. measures free space on the home volume (statvfs, space available to the user; purgeable space is not counted);
3. at or above the Floor does nothing; below it, works through the enabled Buckets in order and stops once free space reaches the Floor or the Run has freed the Per-run cap. A file or folder too big for what is left of the cap also ends the Run, and gets its turn in the next one. Only what is bigger than the whole cap is skipped, with the reason in the Run log: delete it by hand or raise `per_run_cap_gb`;
4. appends one JSON line to `~/Library/Logs/claude-janitor/runs.jsonl` (rotated to `runs.jsonl.1` at 5 MB) with free space before/after, bytes freed in total and per Bucket, and every action with its path or command, bytes, outcome (`freed`, `dry-run`, `skipped`, `failed`, `refused`) and, when the Bucket gives one, the reason it was eligible.

A dry run (`--dry-run`) deletes nothing. At or above the Floor it still makes its plan, up to the Per-run cap, to show the most one Run would delete once free space falls below the Floor, and it says that a real Run would delete nothing right now.

`run` exits 0 unless the config is invalid, the Run log can't be written or the disk probe fails.

### Unreachable Floor notice

When a real Run ends below the Floor with nothing left it is allowed to clean (stop reason `nothing left to clean`, or `only items bigger than the cap left`), the janitor looks for where the space is instead. It scans the home volume once (parallel-disk-usage as a library; symlinks never followed, other volumes never entered) skipping every Bucket root (`~/.cache/uv`, `~/.npm/_cacache`, `~/Library/Caches/pip`, `~/.cache/huggingface`, `~/.cache/torch`), and lists the 10 largest folders, largest first, at most 4 levels below the home dir. A folder is replaced by its subfolders when those that still make the top 10 hold more than half of it, so `~/Library` shows up as `~/Library/Application Support/Claude/vm_bundles`, the Telegram group container and so on, while a folder of many small parts or of loose files stays whole. Sizes are allocated blocks.

The list is stored in `~/Library/Logs/claude-janitor/unreachable.json`, and a notification names the 3 largest. If something was left because it is bigger than the whole Per-run cap, the notification and `report` name the first such item too. This happens at most once per local date: later Runs that day neither scan nor notify. `claude-janitor report` prints the stored list after the Runs (not with `--json`). The listed folders, Claude's `vm_bundles` and app caches included, are never deleted: they are for you to move or clean by hand. A failing scan or notification is recorded in the list and never fails the Run. Folders the scan can't read (macOS privacy protection hides some, such as `~/Library/Mail`, from a LaunchAgent without Full Disk Access) count as empty, and `report` says how many there were. The roots of all compiled-in Buckets are skipped even when a Bucket is turned off in the config, so a disabled Bucket's cache won't show up in the list.

### Package caches Bucket

In this order:

- `uv cache prune`: never `uv cache clean`, and `--force` only in one case. If uv says the cache is in use, the command is stopped and the janitor looks up the lock holders (`lsof -t ~/.cache/uv/.lock`, then `ps`). If every holder was started by `uvx` (itself or a parent is `uvx` / `uv tool run`, and it is not a uv process of its own) and has been up more than 10 minutes, it runs `uv cache prune --force`, and the Run log says so and names the holders. Otherwise (a real `uv` install or sync, any other process, a young `uvx`, or a failed lookup) the action is logged as `skipped` with the holders. After `uv_alert_after_runs` Runs in a row skipped this way, one notification names the holders; a successful prune resets the count (kept in `~/Library/Logs/claude-janitor/uv-skips.json`). A forced prune that fails also counts. If no live holder is found, the plain prune is retried once. The lock path is fixed at uv's default cache, so with `UV_CACHE_DIR` set elsewhere no holder is found and the prune is never forced. A uv install that takes the lock in the seconds between the lookup and the forced prune is not detected.
- `npm cache verify`: garbage-collects unreferenced content.
- pip cache files (`~/Library/Caches/pip`) older than `pip_max_age_days`, oldest first, each deleted through the Guard.

A command counts as one unit: if it takes the Run past the Per-run cap, the Run ends there. npm is counted by what its own cache folder lost. uv's cache can hold too many files to measure twice, so uv (and npm, if its folder can't be read) is counted by the change in free space while it ran, which other programs move too, and the Run log says so (`counted as the change in free space`). A command killed at its timeout still counts, since it may have freed space; a skipped one counts 0. A failing command or a refused path is logged and the Run carries on.

### Session scratch Bucket

Claude Code keeps two scratch folders per session under `/private/tmp/claude-<uid>/`: `<project-slug>/<session-uuid>/` (the slug is the session's cwd with `/` turned into `-`) and, since December 2026, `s/<number>/` for its scratchpad. The number is 12 digits made from the uuid: the first 8 bytes of its SHA-256, modulo 10^12. Only directories with such a name in such a place are candidates; the scratch root, `s`, the project-slug dirs and anything else are never deleted, and symlinked slugs or session entries are skipped.

How the number is made is read off real folders, not documented. So numbered folders are deleted only while at least one of them belongs to a live session, which shows that the numbers still say whose folder it is.

A session folder is deleted only if it is Idle by the In-use check (below) and nothing inside, the folder itself included, was modified in the last 48 hours (newest mtime in the tree, symlinks never followed).

If the process listing fails, nothing is deleted from this Bucket that Run. Idle folders go oldest first, and both checks run again, with a fresh process listing, right before each deletion, which goes through the Guard.

### Worktree targets Bucket

Cargo `target/` dirs under `~/code`, in git worktrees and plain checkouts alike. A candidate is a `target/` dir next to a `Cargo.toml`, found by walking `~/code` at most 4 levels deep (so `~/code/<repo>/.claude/worktrees/<name>` is covered), never following symlinks and never entering `.git`, `target` or `node_modules`. A `target/` the Guard would refuse (not ignored by git, tracked, holding a `.git`) is not a candidate.

A candidate is deleted when it is Idle by the In-use check (below) and either:

- nothing has built there for `target_max_age_days` (default 2); the last build is the newest mtime inside `target/`, the dir itself included. Reason: `no build for <n> d`;
- or the branch checked out there (read from the checkout's git `HEAD`) has a merged or closed pull request. Reason: `pr merged` / `pr closed`. The state comes from `gh pr list -R <owner/repo> --head <branch> --state all --json state,isCrossRepository` against the checkout's github.com `origin`; PRs from forks are ignored (`--head` matches the branch name only), any open PR for the branch makes it open, and a failed lookup, a detached HEAD, a non-GitHub remote or no PR counts as open. The age rule is checked first, so `gh` is asked only about `target/` dirs built in the last `target_max_age_days`.

Eligible dirs go oldest build first. Right before each deletion the eligibility and the In-use check run again, with a fresh process listing; the deletion goes through the Guard. Only `target/` is deleted: the janitor never removes a worktree, a branch or anything else in a checkout. If the process listing fails, nothing is deleted from this Bucket that Run.

`run --dry-run` lists the `target/` dirs a Run would delete (eligible and Idle), each with size and reason; kept ones are not listed. Like any dry run it plans no more than the Per-run cap and, below the Floor, stops once the projected free space reaches it.

### Model caches Bucket

Hugging Face hub revisions (`~/.cache/huggingface/hub`) and torch hub checkpoints (`~/.cache/torch/hub/checkpoints`) not read for `model_max_age_days` (default 30). Appended last in the default Bucket order.

- **Hugging Face**: each `models--*`, `datasets--*` and `spaces--*` repo folder keeps `snapshots/<rev>/`, whose files are symlinks into the repo's `blobs/`. A revision's last read is the newest date of its snapshot folder and of every file it resolves to. The rule is huggingface_hub's own, ported: a revision goes with only the blobs no other revision of the repo still references, counted again right before each deletion, plus the `refs/` naming it, its `trees/<rev>.json` and `.no_exist/<rev>`. A repo's last revision takes the whole repo folder with it. Other folders in the hub (`.locks` and the like) are never touched, and a repo blob that is itself a symlink out of the repo is removed as a link only; what it points at is the shared blob store's business (next item).
- **Shared blob store**: some tools (mlx-audio, through huggingface_hub with hf_xet) keep one content-addressed store for the whole hub, `hub/blobs/<xx>/<sha256>` with `.lock` and `.refs` sidecars, and a repo's `blobs/<hash>` is a symlink into it. A store blob is linked while any symlink anywhere under the hub resolves to it (directly or through a chain, counted by walking the hub). It goes, with its `.lock` and `.refs`, once nothing links to it and it is past `model_max_age_days`:
  - right after the revisions planned in the same Run that delete its last links. Reason: `last link goes with <repo>/snapshots/<rev>, not read for <n> d (atime)`;
  - or, when nothing links to it already (an orphan). Reason: `orphan, not read for <n> d (atime)`.

  The links are counted again with a fresh walk right before each deletion, so a revision that stayed keeps its store blobs. A store blob whose blob, `.lock` or `.refs` is in use (open in a process, a held lock) stays whole. One bigger than the whole Per-run cap stays too, and so does the revision that holds its last links: without them the model would be lost and nothing freed. If the hub can't be read whole, no store blob is deleted that Run. The `.refs` files are the store tool's own records and are never read to decide: a stale one doesn't keep a blob, and the `.refs` of a blob that stays is not rewritten.
- **torch**: each regular file in `hub/checkpoints/` is one checkpoint, deleted on its own. The cloned hub repos next to it (`hub/<owner>_<repo>_<branch>`) are not part of this Bucket.

Last read is the access time when the volume keeps it (the newest of atime and mtime), otherwise the modification time (a volume mounted `noatime`); each action's reason in the Run log says which, e.g. `not read for 41 d (atime)`. If the volume can't be asked, access times are used, the later and so safer date. Folders count by mtime only, since listing one moves its atime, and the janitor never reads a model file, so its own scan doesn't make a model look read.

A revision is kept while any part of it is in use by the In-use check: its snapshot folder and every file it resolves to, so a model file open in a process (even a blob it shares with a kept revision) keeps the revision. The check runs at plan time and again, with a fresh scan, right before each deletion; if the process listing fails, nothing is deleted from this Bucket that Run. Candidates go least recently read first, each deleted through the Guard. `run --dry-run` prints each revision, store blob and checkpoint it would delete with its size and reason.

### The In-use check

One check, shared by every Bucket, decides whether a path is **Idle**. A path is Idle only if all of these hold:

1. no live Claude session holds it or works in it. A session is live when its uuid appears in a running process's full command line (`ps -axww -o pid=,command=`): a live Claude Code session runs as `…/MacOS/claude … --resume=<uuid>` (or `--resume <uuid>`, `--session-id <uuid>`), and its `disclaimer` wrapper carries the same args; any occurrence of the uuid counts. The Claude app starts sessions with `--args-from-env`, without the uuid, so the file Claude Code keeps for each running process, `~/.claude/sessions/<pid>.json`, counts as part of that process's command line. The path is in use if it is, holds or sits inside one of that session's scratch folders, or if it holds or sits inside the folder the session works in (read from the folder's project slug, matching conservatively);
2. no process's working directory is inside it (sysinfo);
3. no cargo-queue slot holder or waiter builds in it or in a folder holding it. Holders are read from `~/.cache/cargo-queue/slot-<n>.lock.who` (`pid <pid> since <date> in <cwd>: cargo <args>`), counted only while that pid runs; waiters are the `perl …/cargo <args>` processes still running the queue script, with their working directory. A build's folders are its working directory plus any `--manifest-path` folder, `--target-dir` and `-C`;
4. no process has a file open under it (`lsof -nP +D <dir>`, or `lsof -nP -- <file>` for a single file; any lsof error or warning counts as "in use").

If any probe fails (the process listing, the cwd listing, an unreadable cargo-queue file, the session folders), the path counts as in use. Buckets run the check when they plan and again right before each deletion.

### The Guard

Every path deletion goes through the Guard, which refuses:

- anything under `~/Movies`, `~/Documents`, `~/Desktop`, `~/Downloads`, `~/Pictures`, `~/Music`, `~/Library/Mobile Documents` (iCloud), `~/.claude/projects` and the Hugging Face login and config files in its cache (`~/.cache/huggingface/token`, `stored_tokens`, `accelerate`), and any path that is or holds a place where one of those really lies: every link of a kept entry's symlink chain and its final target, and the same for each entry inside `accelerate` (a token that is a symlink to a file in the cache keeps that file). If one of them can't be resolved (other than not existing), every path is refused;
- anything outside the allowlisted roots `~/.cache/uv`, `~/.npm/_cacache`, `~/Library/Caches/pip`, `~/.cache/huggingface`, `~/.cache/torch`, `/private/tmp/claude-<uid>` and `~/code`, and those roots themselves;
- paths that leave their root through a symlink (parent directories are canonicalised first; removal never follows symlinks);
- any directory that contains `.git` at any depth, or that sits inside one that does, with one exception (ADR 0001).

The exception is the only thing `~/code` allows: a directory named `target`, not a symlink, that sits next to a `Cargo.toml` file, is ignored by the repo's own `.gitignore` files or `.git/info/exclude` (`git check-ignore`, with the user's global and system git config and excludes file turned off), has no file tracked by git under any letter case (`git ls-files`) and contains no `.git` at any depth. Its name on disk must be exactly `target`, so a tracked `Target/` on a case-insensitive volume can't pass. Git is asked from the crate's directory and never looks above `~/code` for a repository. Everything else under `~/code` (sources, `.git`, a worktree, files inside a `target/`, `~/code` itself) is refused, so the janitor can delete a build's `target/` but never a worktree.

A root that is, or resolves through a symlink to, `/`, the home dir or an ancestor of it, or a denylisted dir (or an ancestor of one) is dropped. The scratch root must be a real directory owned by the user. Removal goes through directory file descriptors opened with `O_NOFOLLOW`, so a directory swapped for a symlink mid-removal can't redirect it, and it never crosses into another filesystem. Bytes are counted as allocated blocks; a file with other hard links counts 0.

These lists are compiled in. The config can only narrow them.

### Config

`~/.config/claude-janitor/config.toml` (or `--config <path>`). A missing file means the defaults below. Unknown keys are an error.

```toml
floor_gb = 60                    # do nothing while at least this much is free
per_run_cap_gb = 20              # stop once a Run has freed this much
buckets = ["session-scratch", "package-caches", "worktree-targets", "model-caches"]   # enabled, in order
command_timeout_secs = 900       # per uv/npm command; on timeout it is killed and logged as failed
pip_max_age_days = 30            # pip cache files older than this are deleted
target_max_age_days = 2          # an open-PR target/ with no build for this many days is deleted
uv_alert_after_runs = 3          # notify once after this many Runs in a row skipped uv prune
model_max_age_days = 30          # Hugging Face revisions and torch checkpoints not read for this long are deleted

# Optional: narrow the compiled-in allowlist (intersection only; roots outside
# the built-in ones are ignored, and an empty list makes nothing deletable).
# allow_roots = ["~/Library/Caches/pip"]

# Optional: never delete under these, on top of the built-in denylist.
# extra_deny = ["~/.cache/uv/keep-me"]

[programs]                       # name (looked up in the folders `install` stored) or absolute path
uv = "uv"
npm = "npm"
```

GB means 10^9 bytes, as Finder counts.

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- ROADMAP -->
## Roadmap

- [x] Core runner: Floor, Per-run cap, Run log, `report`, and the Package caches Bucket
- [x] Hourly LaunchAgent (`install` / `uninstall`) and the freed-space notification
- [x] Session scratch, Worktree targets and Model caches Buckets, the shared In-use check and the Unreachable Floor notice (spec [#7][issue-7], all of its tickets merged)
- [x] CI ([#25][issue-25])
- [x] Claude Code setup: guarded `guard.rs`, `CLAUDE.md`, CI ([#6][issue-6])
- [ ] A shorter scan for the Unreachable Floor notice: in a large home folder it can take many minutes, and the next hourly Run can't start while it runs

See the [open issues][issues-url] for everything proposed (and known issues).

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- CONTRIBUTING -->
## Contributing

Contributions are welcome. Start with [`GLOSSARY.md`](GLOSSARY.md) for the words the code and docs use, and [`docs/adr/`](docs/adr/) for the decisions behind them. Changes to [`src/guard.rs`](src/guard.rs), through which every path deletion goes, get the closest review.

1. Find or open an issue for the change
2. Fork the project and create a branch for that one issue (`git checkout -b ticket/123-short-name`)
3. Check it with `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test`
4. Commit your changes and push the branch (`git push origin ticket/123-short-name`)
5. Open a pull request with `Closes #123` in the description

### Top contributors

<a href="https://github.com/edouard38000/claude-janitor/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=edouard38000/claude-janitor" alt="contrib.rocks image" />
</a>

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- LICENSE -->
## License

Distributed under the MIT License. See [`LICENSE`](LICENSE) for more information.

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- CONTACT -->
## Contact

Maintainer: [@edouard38000](https://github.com/edouard38000)

Questions, bugs and ideas: [the project's issues][issues-url].

Project Link: [https://github.com/edouard38000/claude-janitor](https://github.com/edouard38000/claude-janitor)

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- ACKNOWLEDGMENTS -->
## Acknowledgments

* [Best-README-Template](https://github.com/othneildrew/Best-README-Template), which this README follows
* [Shields.io](https://shields.io) and [contrib.rocks](https://contrib.rocks), for the badges and the contributors image
* [parallel-disk-usage](https://github.com/KSXGitHub/parallel-disk-usage), for the disk scan behind the Unreachable Floor notice
* [huggingface_hub](https://github.com/huggingface/huggingface_hub), whose cache-cleaning rule the Model caches Bucket ports

<p align="right">(<a href="#readme-top">back to top</a>)</p>



<!-- MARKDOWN LINKS & IMAGES -->
[contributors-shield]: https://img.shields.io/github/contributors/edouard38000/claude-janitor.svg?style=for-the-badge
[contributors-url]: https://github.com/edouard38000/claude-janitor/graphs/contributors
[stars-shield]: https://img.shields.io/github/stars/edouard38000/claude-janitor.svg?style=for-the-badge
[stars-url]: https://github.com/edouard38000/claude-janitor/stargazers
[issues-shield]: https://img.shields.io/github/issues/edouard38000/claude-janitor.svg?style=for-the-badge
[issues-url]: https://github.com/edouard38000/claude-janitor/issues
[license-shield]: https://img.shields.io/github/license/edouard38000/claude-janitor.svg?style=for-the-badge
[license-url]: LICENSE
[ci-shield]: https://img.shields.io/github/actions/workflow/status/edouard38000/claude-janitor/ci.yml?branch=main&style=for-the-badge&label=CI
[ci-url]: https://github.com/edouard38000/claude-janitor/actions/workflows/ci.yml
[issue-6]: https://github.com/edouard38000/claude-janitor/issues/6
[issue-7]: https://github.com/edouard38000/claude-janitor/issues/7
[issue-25]: https://github.com/edouard38000/claude-janitor/issues/25
[Rust-badge]: https://img.shields.io/badge/Rust-000000?style=for-the-badge&logo=rust&logoColor=white
[Rust-url]: https://www.rust-lang.org
[clap-badge]: https://img.shields.io/badge/clap-4A4A55?style=for-the-badge&logo=rust&logoColor=white
[clap-url]: https://github.com/clap-rs/clap
