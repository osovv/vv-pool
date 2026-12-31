# vv-pool

Limit concurrent development commands across local checkouts. Let callers
share a live check when its inputs match, then read the complete output
without running it again.

```sh
vv-pool -- cargo build
vv-pool --dedupe -- cargo test
vv-pool status
```

For Linux and macOS. Install with a current stable Rust toolchain:

```sh
cargo install --locked --git https://github.com/osovv/vv-pool
```

One binary starts the coordinator on demand. No service setup is needed.
By default two runs can execute at once across projects under the same
user account. Additional runs wait in FIFO order. The limit covers
wrapped commands, not worker threads inside them. CI uses the same rules.

## Wrap the command once

In a project's `package.json`, for example:

```json
{
  "scripts": {
    "test:fast": "vv-pool --dedupe -- bun scripts/test-fast.ts",
    "build": "vv-pool -- bun scripts/build.ts"
  }
}
```

People, coding agents and hooks still call `bun run test:fast`. Install
`vv-pool` wherever the script runs. Wrap **leaf commands**: nested execution
fails immediately rather than waiting on its own slot.

Use batch commands only. Arguments after `--` go directly to the program,
not through another shell. The command gets the submitting working directory
and environment with `VV_POOL_ACTIVE=1`, null stdin and separate output pipes.
It won't see a TTY. Don't use it for prompts, stdin filters or background
services. Descendants must stay in the command's process group.

## Which checks can share?

Without `--dedupe`, every invocation gets its own run. Use this for builds
that must produce files in each checkout. With `--dedupe`, matching requests
can join a queued or running check. Late subscribers receive earlier output
and then live output, including failures. **Finished results are never
automatically reused.**

Opt in only if the checkout will remain available and stable, the command
has no required per-caller effects, and the project can vouch for equivalent
inputs. Consider ignored files, installed dependencies, toolchains and
external services. A passing run can't prove those inputs were equivalent.

Git is required for sharing. Linked worktrees use their common Git directory.
For independent clones, commit a `vv-pool.toml` at the repository root with
the same project ID. List environment variables that affect the check:

```toml
[project]
id = "example/app"

[dedupe]
env = ["NODE_ENV", "CI"]
```

The key also includes the HEAD commit, repository-relative working directory,
exact arguments, executable content, PATH (checkout-local entries relative
to the root), umask and optional `--key SALT`. A salt only separates runs;
it can't force a match. Missing and empty variables differ.

Dirty, untracked (unless ignored), sparse, hidden-index or submodule state,
Git environment overrides and uncertain probes fall back to standalone
execution. A changed execution checkout invalidates the shared result; a
changed subscriber checkout fails that subscriber. Validation compares
endpoints, **not an immutable snapshot**. A change followed by a revert can
go undetected. Supply immutable inputs externally if you require that guarantee.

## Inspect work from another shell

```sh
vv-pool status                 # running and waiting
vv-pool runs                   # includes history
vv-pool stats --json
vv-pool inspect ID
vv-pool logs ID --tail 50 --follow
vv-pool logs ID --stderr
vv-pool wait ID
vv-pool cancel ID
```

Use `--id-file PATH` before `--` to capture a run ID without polluting
stdout. Keep that file outside the checkout. `logs` replays raw bytes to
the original streams; `--stdout` or `--stderr` selects one. A pipe such
as `| tail -10` does not truncate the saved journal.

`status`, `runs`, `inspect` and `stats` accept `--json` (`version: 1`).
Lists have a `runs` array. Times use milliseconds, timestamps since Unix
epoch. `requests` counts subscriptions, `joined` counts additional requests,
and `avoided_runs` counts additional valid deliveries. `avoided_ms` estimates
avoided run time, not measured CPU time. Reports show the executable name
rather than potentially sensitive arguments.

Ctrl+C detaches a caller (130). A queued run with no callers is dropped.
A started shareable check continues even if everyone leaves; an ordinary
run stops when its owner leaves. `cancel` stops the run for everyone.
`wait` returns the recorded run code, not a validation of your current
checkout. Normal exit codes pass through, signals return 128 + signal.
Wrapper failures are nonzero; use diagnostics and `inspect` to distinguish
them from a command that used the same exit code.

## Storage and recovery

The default private directory is `~/.vv-pool`. Set `VV_POOL_HOME` to a
short absolute path on a local filesystem to isolate a pool. Use the same
pool only within one trusted user and execution environment. Neither the
socket nor the directory isolates mutually untrusted processes under the
same account. Logs can contain secrets. No logs are uploaded.

Optional `~/.vv-pool/config.toml` (defaults shown):

```toml
[pool]
concurrency = 2

[logs]
retention = "7d"
max_size = "2GiB"
max_run_size = "1GiB"
```

The coordinator reads settings at startup and exits when idle. Retention
accepts `m`, `h`, `d`; byte limits accept `B`, `KiB`, `MiB`, `GiB`. Use
positive integers. Completed journals expire by age or size, oldest first;
active readers delay removal. Run summaries outlive journals. Exceeding
the per-run limit stops the run with an incomplete result.

Each running command has a separate supervisor. If the coordinator dies,
the next connection reconciles surviving runs; lost queued requests fail
instead of being resubmitted. If a supervisor dies after recording launch
intent, the command may still be alive. `quarantined` capacity is withheld
until a verified reboot. Don't delete the pool directory to recover slots
while commands may be active.

[Positioning](docs/positioning.md) · [Principles](docs/principles.md) ·
[Verification](VERIFICATION.md) · [MIT license](LICENSE)
