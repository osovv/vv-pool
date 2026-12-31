# CLI reference

By default two runs can execute at once across projects under the same
user account. Additional runs wait in FIFO order. The limit covers
wrapped commands, not worker threads inside them. CI uses the same rules.

## Wrap the command once

Install `vv-pool` wherever the [project script](../README.md) runs.
Wrap **leaf commands**: nested execution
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
and then live output, including failures. `--dedupe` alone never reuses a
finished result.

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

## Reuse a completed check

```sh
vv-pool --dedupe --cache 30m -- bun scripts/test-fast.ts
```

`--cache` requires `--dedupe` and a positive integer followed by `s`, `m`,
`h` or `d`. Use it only when the project can vouch for the inputs throughout
that interval. For example, an ignored `.env` file and an external database
can change without changing the Git key. Include a relevant version in
`--key` or leave caching off.

The coordinator prefers matching queued or running work. Otherwise, a hit
replays the original stdout, stderr and success code without taking a slot.
The original run ID and completion time stay the same. The shorter of the
original and requesting TTLs applies, measured from completion. Reading
the result never renews it. Retention and eviction can shorten its lifetime.
Missing or malformed journals are misses; journal framing checks assume
trusted local storage, not tamper-proof content.

Only the newest attempt for the same key is eligible. The request that
creates it sets its cache policy; joining it doesn't extend or enable
caching. A newer failed, cancelled, stale or live-only check supersedes
the previous success, even if an older check finishes later.

### Override a project script

| Prefix the project command | Direct flag | Effect |
|---|---|---|
| `VV_POOL_FORCE=1` | `--force` | Queue a new attempt, even if another is running |
| `VV_POOL_NO_CACHE=1` | `--no-cache` | Skip completed results but still join live work |
| `VV_POOL_VERBOSE=1` | `--verbose` | Print `new`, `joined` or `cache-hit` and the run ID to stderr |

```sh
VV_POOL_FORCE=1 VV_POOL_VERBOSE=1 bun run test:fast
```

Force takes precedence. Neither bypass skips the concurrency limit. A new
successful attempt refreshes the cache if the script specifies `--cache`.
These three variables are consumed by the wrapper, not passed to the child
or included in its identity. Diagnostics aren't recorded in the journal.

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
epoch. `requests` counts subscriptions and `joined` counts additional
requests, including cache reads. `cache_hits` counts successful cached
deliveries. `avoided_runs` counts each hit plus live deliveries beyond
the first, without counting a hit twice. `avoided_ms` estimates
avoided run time, not measured CPU time. Reports show the executable name
rather than potentially sensitive arguments.

Ctrl+C detaches a caller (130). A queued run with no callers is dropped.
A started shareable check continues even if everyone leaves; an ordinary
run stops when its owner leaves. `cancel` stops the run for everyone.
`wait` returns the recorded run code, not a validation of your current
checkout. Normal exit codes pass through, signals return 128 + signal.
Wrapper failures are nonzero; use diagnostics and `inspect` to distinguish
them from a command that used the same exit code.

## Which pool am I using?

Run `vv-pool paths` in each terminal, or `vv-pool paths --json` for a
version 1 object with `mode`, `config`, `data`, `cache` and `socket`.
This prints the selected locations without creating directories, reading
settings or contacting a coordinator. `paths` returns 125 rather than
printing an ambiguous non-UTF-8 path. Use `status` to see active work.

By default, one trusted user with the same absolute `HOME` on one machine
shares a pool. Application-specific `XDG_*` variables do not select it.

| Contents | Default location |
|---|---|
| Configuration | `$HOME/.config/vv-pool/config.toml` |
| History, locks and coordinator socket | `$HOME/.local/share/vv-pool` |
| Removable output journals | `$HOME/.cache/vv-pool` |

Commands keep the submitting environment's XDG values. A shared check
executes only once, in one caller's environment. If the check reads
profile-specific data, declare e.g. `dedupe.env = ["XDG_DATA_HOME"]`
in `vv-pool.toml`. Different values then prevent sharing a result without
splitting the queue.

To isolate a pool, set `VV_POOL_HOME` to a different private absolute
directory on a local filesystem. This takes precedence over `HOME` and
keeps `config.toml`, history, the socket and per-run journals under that
directory. A missing `HOME` requires an override. Empty or relative values
for the selected root fail instead of falling back to another pool.

Use the same pool only within one trusted execution environment. Neither the
socket nor the directory isolates mutually untrusted processes under the
same account. Logs can contain secrets. No logs are uploaded.

## Storage and recovery

Optional `~/.config/vv-pool/config.toml` (defaults shown):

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
until vv-pool can verify a reboot. If either boot identity is unavailable,
the slot remains quarantined. Don't delete pool state while commands may
be active. In particular, never infer that a command stopped from a missing
socket or a client timeout.
