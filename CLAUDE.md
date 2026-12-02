# claude-janitor

Public since 2026-11-30. CI (fmt, clippy, test) on GitHub-hosted runners. No review loop yet: review-loop is private, so a public repo can't call it (edouard38000/review-loop#51). Rust first.

## Safety rules

The tool deletes files every hour. Read these before touching deletion code; the README and the source are the truth, not this list.

- **The Guard:** every path deletion goes through it. Rules in the README's "The Guard" and ADR 0001 (the `target/` exception); code in `src/guard.rs` (`DENYLIST`, `HOME_ALLOW_ROOTS`, `O_NOFOLLOW` removal). `.claude/guarded-paths` makes edits to it ask first. The uv and npm cache commands run outside it (`src/package_caches.rs`): never `uv cache clean`, and `--force` only as the README's "Package caches Bucket" says.
- **Config can only narrow** the Guard: `Guard::narrowed` in `src/guard.rs`; README "Config".
- **Liveness:** for path deletions, if a probe fails (ps, sysinfo, lsof, cargo-queue files), the path counts as in use and nothing is deleted. README "The In-use check"; `src/in_use.rs`.
- **Exit codes of `run`:** README "What a Run does" (last line); `real_main` in `src/main.rs`.

## Agent skills

### Issue tracker

Issues and specs live as GitHub issues on edouard38000/claude-janitor, via `gh`. See `docs/agents/issue-tracker.md`.

### Triage labels

Default five labels: needs-triage, needs-info, ready-for-agent, ready-for-human, wontfix. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: one `GLOSSARY.md` and `docs/adr/` at the repo root. See `docs/agents/domain.md`.
