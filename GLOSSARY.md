# claude-janitor

An always-on background job that frees disk space on Edouard's Mac by deleting files that can be regenerated, and says plainly what it cannot free.

## Language

**Run**:
One pass of the janitor: measure free space, clean **Buckets** in order until the **Floor** or the **Per-run cap** is reached, then log what happened.
_Avoid_: job, sweep, pass

**Floor**:
The free space the janitor tries to keep; a **Run** above it does nothing.
_Avoid_: threshold, minimum

**Per-run cap**:
The most a single **Run** may free before it stops.
_Avoid_: limit, budget

**Bucket**:
One kind of regenerable file the janitor may delete, with its own rules for what is eligible.
_Avoid_: category, cleaner, target

**Guard**:
The single gate every deletion passes through; it refuses anything outside the allowed roots or inside the never-touch list.
_Avoid_: safety check, filter

**In-use check**:
The test, shared by every **Bucket**, that a path is not needed right now: no open files, no process working inside it, no build holding or waiting for it, no live Claude session in it. If the test itself fails, the path counts as in use.
_Avoid_: liveness rule, busy check

**Idle**:
Said of a path that passes the **In-use check**.
_Avoid_: unused, free, dead

**Unreachable Floor**:
The state where a **Run** ends below the **Floor** with nothing left it is allowed to clean; the space is held by files outside every **Bucket**, or by items bigger than the **Per-run cap**.
_Avoid_: stuck, full
