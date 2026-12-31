//! Long-form help for `--help` and `help NAME`. Keep `-h` scannable.
pub const ROOT: &str = r#"Examples:
  vv-pool -- cargo build
  vv-pool --dedupe --cache 30m -- git diff --check HEAD
  # For a project script that already wraps its check with vv-pool:
  VV_POOL_FORCE=1 VV_POOL_VERBOSE=1 bun run test:fast

  # Capture the ID without parsing console output:
  id_file=$(mktemp)
  vv-pool --id-file "$id_file" -- printf 'hello\n'
  vv-pool logs "$(cat "$id_file")"
  rm "$id_file"

Running commands:
  The coordinator starts automatically. Two runs can execute at once by
  default across projects for this user; other runs wait in FIFO order.
  Wrap noninteractive leaf commands only. Stdin reads EOF, stdout and stderr
  are separate pipes, and there is no TTY. Nested runs fail.

Sharing and caching (both off by default):
  Use --dedupe only for checks with stable inputs and no required local
  effects. Builds that write files in each checkout need separate runs.
  Matching queued or running checks share output from the start and the
  same result, including failures. Dirty or uncertain Git state runs alone.
  Matching uses the project, HEAD commit, relative directory, exact argv,
  executable content, PATH, umask, declared environment and optional --key.
  Git checks compare endpoints, not snapshots. A detected change can make
  a result stale. Ignored files and external services are your responsibility.

  --cache replays a success without a slot only if the latest attempt for
  this key opted in. The shorter of the original and requesting TTLs applies
  from completion, capped by log retention. Reads never renew it. An evicted
  log or a newer failed attempt prevents reuse.
  --force overrides --no-cache. Neither bypasses the pool. A fresh success
  can refresh the cache with either flag if --cache is set.

  Set VV_POOL_FORCE, VV_POOL_NO_CACHE or VV_POOL_VERBOSE to 1 to enable
  the corresponding flag through a script. These controls are not passed
  to the child or included in the key.

Configuration:
  In vv-pool.toml at the Git root, set project.id = "example/app" to match
  independent clones and dedupe.env = ["CI"] to track relevant variables.
  Linked worktrees share project identity automatically.

  $HOME/.config/vv-pool/config.toml
    [pool]
    concurrency = 2
    [logs]
    retention = "7d"
    max_size = "2GiB"
    max_run_size = "1GiB"
  Settings load at coordinator startup. History: ~/.local/share/vv-pool.
  Logs: ~/.cache/vv-pool. One HOME shares one pool across XDG profiles.
  VV_POOL_HOME overrides all three with one private absolute directory.
  Use vv-pool paths to check which locations a caller will use.
  Logs stay local and may contain secrets. Exceeding max_run_size stops
  the command and marks the result incomplete (125).

Exit and cancellation:
  The child exit code passes through; a signal returns 128 + signal number.
  Usage errors return 2. Pool errors typically return 125; launch failures
  return 127 (not found) or 126 (other). Use inspect to distinguish causes.
  Ctrl+C detaches this caller (130). A queued run with no callers is dropped.
  A started shareable check continues; a standalone run stops with its owner.
  Use vv-pool cancel ID to stop a run for everyone.

See also: vv-pool help NAME for examples and exit behavior of each command."#;

pub const PATHS: &str = r#"Compare these paths across terminals to check which pool each uses.
The same user and HOME share one local pool regardless of XDG settings.
VV_POOL_HOME selects a separate pool with config.toml, data and logs under
one root. In override mode, journals live inside individual run directories.

Examples:
  vv-pool paths
  vv-pool paths --json
  VV_POOL_HOME="$HOME/test-pool" vv-pool paths

Exit: 0 prints the resolved locations, not a check that they exist or that
a coordinator is running. Missing or invalid roots return 125. This report
requires an absolute UTF-8 path in VV_POOL_HOME or, when unset, HOME.
See also: status for active work, runs for history."#;

pub const STATUS: &str = r#"Each row is one run, not one caller. REQUESTS counts subscriptions, not
currently connected clients. WAIT_MS and DURATION_MS are in milliseconds.
A quarantined slot is withheld because process termination is uncertain.
Use inspect for details. Completed runs appear in runs instead.

Examples:
  vv-pool status
  vv-pool status --json
  # Copy an ID from status into your shell variable:
  id=0123456789abcdef
  vv-pool inspect "$id"
  vv-pool logs "$id" --follow
  vv-pool wait "$id"

Exit: 0 if the report was printed, even when the pool is empty.
See also: runs, inspect, logs, wait, cancel."#;

pub const RUNS: &str = r#"Lists active and past runs, oldest first. A shared or cached request keeps
the original run ID. Summaries can outlive their logs. Times are in ms.

Examples:
  vv-pool runs
  vv-pool runs --json
  vv-pool inspect 0123456789abcdef

Exit: 0 if the report was printed, even if a listed command failed.
See also: status for active work, logs for output, stats for totals."#;

pub const STATS: &str = r#"Totals cover the run history of this pool. A request is one invocation;
a run is one scheduled attempt. Joined requests include cache reads.
cache_hits counts successful cached deliveries. avoided_runs counts hits
plus additional live deliveries. avoided_ms estimates work avoided, not
CPU time or elapsed time saved. peak_concurrency counts overlapping runs.

Examples:
  vv-pool stats
  vv-pool stats --json

Exit: 0 if the report was printed, regardless of command failures.
See also: runs for individual attempts, inspect for a single run."#;

pub const INSPECT: &str = r#"Shows one run's status, timing, deliveries and journal size. Timestamps
are Unix milliseconds. The code is the recorded result, not a check of
your current checkout. A stale result cannot confirm the requested state.

Examples:
  vv-pool runs
  vv-pool inspect 0123456789abcdef
  vv-pool inspect 0123456789abcdef --json

Exit: 0 for a readable report, 125 for an unknown ID.
See also: logs for output, wait to return the recorded exit code."#;

pub const LOGS: &str = r#"By default, replay all available bytes to their original stdout and stderr,
then exit. Select at most one stream. --tail counts lines across the selected
streams before following new output. Ctrl+C stops this reader, not the run.

Examples:
  vv-pool runs
  vv-pool logs 0123456789abcdef --tail 50 --follow
  vv-pool logs 0123456789abcdef --stderr 2> errors.log
  vv-pool logs 0123456789abcdef --stdout > output.log

Exit: 0 on successful replay, not the command's exit code. An unknown ID
or missing recorded output returns 125. Logs may expire before summaries.
See also: inspect for status, wait for the command's exit code."#;

pub const WAIT: &str = r#"Waits without replaying output or starting a command. Returns immediately
for a finished run. This reports the original outcome; it does not validate
your checkout. Ctrl+C stops waiting without cancelling the run.

Examples:
  vv-pool status
  vv-pool wait 0123456789abcdef
  echo "$?"

Exit: the recorded code (128 + signal number for a signalled child),
130 on Ctrl+C, 125 for an unknown ID. Use inspect to distinguish causes.
See also: logs --follow for progress, cancel to stop the run."#;

pub const CANCEL: &str = r#"Affects every caller. Queued work is removed; running work receives SIGTERM
as a process group, then SIGKILL if needed. To leave a shared check running,
press Ctrl+C in your client instead.

Examples:
  vv-pool status
  vv-pool cancel 0123456789abcdef
  vv-pool wait 0123456789abcdef

Exit: 0 means the cancellation request was accepted, not that cleanup has
finished. Unknown or finished runs return 125. There is no single exit
code for a cancelled command.
See also: wait for completion, inspect for the outcome, logs for output."#;

pub const HELP: &str = r#"Without a name, show the full command overview. No pool is started.

Examples:
  vv-pool help
  vv-pool help logs
  vv-pool logs --help

Exit: 0 for help, 2 for an unknown command.
See also: vv-pool -h for the short overview."#;
