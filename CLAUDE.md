# claude-janitor

Public since 2026-11-30. CI (fmt, clippy, test) on GitHub-hosted runners. No review loop yet: review-loop is private, so a public repo can't call it (edouard38000/review-loop#51). Rust first.

## Agent skills

### Issue tracker

Issues and specs live as GitHub issues on edouard38000/claude-janitor, via `gh`. See `docs/agents/issue-tracker.md`.

### Triage labels

Default five labels: needs-triage, needs-info, ready-for-agent, ready-for-human, wontfix. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: one `GLOSSARY.md` and `docs/adr/` at the repo root. See `docs/agents/domain.md`.
