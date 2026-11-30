# Build targets and model caches are Buckets; the Guard bends once for `target/`

On 2026-11-25 Cargo `target/` dirs and Hugging Face/torch model caches were kept out of scope. By 2026-11-30 the Mac was down to 6 GB free while every hourly Run freed 0 GB, because nearly all regenerable space sat in those two places (~21 GB of `target/`, ~18 GB of models). So both became Buckets, behind a shared In-use check that also counts builds queued in cargo-queue, after a manual cleanup that day deleted `target/` under three queued builds.

The Guard still refuses anything inside a git working tree, with one exception: a directory named `target` that sits next to a `Cargo.toml`, is ignored by git and contains no `.git`. A `target/` is never committed and is rebuilt by cargo (and sccache), while everything else in a worktree may be someone's uncommitted work. The janitor deletes `target/` only; it never removes a worktree.

## Considered Options

- Keep them out and clean by hand: that is what left the Mac at 6 GB.
- Remove whole merged worktrees: frees little beyond `target/` and can lose uncommitted work.
- Call `hf cache rm` / cargo-clean-all: neither knows about worktrees, PRs, cargo-queue or live sessions, and `hf` would run through uv and take the uv cache lock.
