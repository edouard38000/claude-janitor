# claude-janitor

Personal tool: an always-on, capped background job that frees disk space taken by regenerable files Claude sessions leave behind on Edouard's Mac. Spec and tickets live in this repo's issues.

## Usage

```bash
cargo install --path .          # installs ~/.cargo/bin/claude-janitor
claude-janitor run --dry-run    # log what a Run would do, delete nothing
claude-janitor run              # one Run (also the default with no subcommand)
claude-janitor report           # the last 10 Runs, one line each
claude-janitor report -n 50     # the last 50
claude-janitor report --json    # the raw Run log lines (JSON Lines)
```

A Run:

1. takes a non-blocking lock (`~/Library/Logs/claude-janitor/run.lock`); if another Run holds it, logs a `skipped: overlapping` Run and exits 0;
2. measures free space on the home volume (statvfs, space available to the user; purgeable space is not counted);
3. at or above the Floor does nothing; below it, works through the enabled Buckets in order and stops once free space reaches the Floor or the Run has freed the Per-run cap;
4. appends one JSON line to `~/Library/Logs/claude-janitor/runs.jsonl` (rotated to `runs.jsonl.1` at 5 MB) with free space before/after, bytes freed in total and per Bucket, and every action with its path or command, bytes and outcome (`freed`, `dry-run`, `skipped`, `failed`, `refused`).

`run` exits 0 unless the config is invalid, the Run log can't be written or the disk probe fails.

### Package caches Bucket

In this order:

- `uv cache prune`: never `--force`, never `uv cache clean`. If uv says the cache is in use by another uv process, the command is stopped and the action logged as `skipped`.
- `npm cache verify`: garbage-collects unreferenced content.
- pip cache files (`~/Library/Caches/pip`) older than `pip_max_age_days`, oldest first, each deleted through the Guard.

A command counts as one unit: it is measured by the change in free space whatever its outcome (a command killed at its timeout may still have freed space), and if it takes the Run past the Per-run cap the Run ends there. A pip file that would take the Run past the cap is not deleted, and the Run ends. A failing command or a refused path is logged and the Run carries on.

### The Guard

Every path deletion goes through the Guard, which refuses:

- anything under `~/Movies`, `~/Documents`, `~/Desktop`, `~/Downloads`, `~/Pictures`, `~/Music`, `~/Library/Mobile Documents` (iCloud) and `~/.claude/projects`;
- anything outside the allowlisted roots `~/.cache/uv`, `~/.npm/_cacache`, `~/Library/Caches/pip` and `/private/tmp/claude-<uid>`, and those roots themselves;
- paths that leave their root through a symlink (parent directories are canonicalised first; removal never follows symlinks);
- any directory that contains `.git` at any depth, or that sits inside one that does.

A root that is, or resolves through a symlink to, `/`, the home dir or an ancestor of it, or a denylisted dir (or an ancestor of one) is dropped. The scratch root must be a real directory owned by the user. Removal goes through directory file descriptors opened with `O_NOFOLLOW`, so a directory swapped for a symlink mid-removal can't redirect it, and it never crosses into another filesystem. Bytes are counted as allocated blocks; a file with other hard links counts 0.

These lists are compiled in. The config can only narrow them.

## Config

`~/.config/claude-janitor/config.toml` (or `--config <path>`). A missing file means the defaults below. Unknown keys are an error.

```toml
floor_gb = 60                    # do nothing while at least this much is free
per_run_cap_gb = 20              # stop once a Run has freed this much
buckets = ["package-caches", "session-scratch"]   # enabled, in order
command_timeout_secs = 900       # per uv/npm command; on timeout it is killed and logged as failed
pip_max_age_days = 30            # pip cache files older than this are deleted

# Optional: narrow the compiled-in allowlist (intersection only; roots outside
# the built-in ones are ignored, and an empty list makes nothing deletable).
# allow_roots = ["~/Library/Caches/pip"]

# Optional: never delete under these, on top of the built-in denylist.
# extra_deny = ["~/.cache/uv/keep-me"]

[programs]                       # name or absolute path (launchd's PATH is minimal)
uv = "uv"
npm = "npm"
```

GB means 10^9 bytes, as Finder counts. `session-scratch` is accepted but not implemented yet (ticket #3).
