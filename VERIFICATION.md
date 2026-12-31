# Verifying vv-pool

Use stable Rust with Cargo, rustfmt and Clippy, Git, a POSIX shell and
standard Unix utilities on Linux or macOS. From the repository root:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --no-fail-fast -- --test-threads=2
cargo build --locked --release
```

CI runs those gates on both platforms. Reproduce a failure with the named
test binary, e.g. `cargo test --locked --test scheduling -- --nocapture`.
Check both platform jobs before treating process handling as portable.

## Choose the boundary

| Question | Check | Independent observation |
|---|---|---|
| Can a newcomer discover the CLI offline? | `--test help` | Compare short and full help, both lookup routes, side effects and child argument forwarding |
| Does admission enforce the cap without losing work? | `--test scheduling` | External child markers, peak overlap and start order |
| Can these callers share? | `--test identity` | Real commits, worktrees, clones and mutations; compare process counts and each exit |
| Can a later caller skip execution? | `--test cache` | Compare physical starts, replayed bytes and IDs across expiry, forced runs, failures and live joins |
| Does output outlive a reader? | `--test logs` | Compare binary stdout and stderr separately, including replay after exit |
| Who owns cancellation? | `--test lifecycle` | Interrupt a caller and check the remaining clients and descendants |
| Is recovery safe? | `--test recovery` | Kill a fixture process, then check admission and physical starts |
| Which callers share a pool? | `--test paths` | Vary XDG profiles across worktrees; compare physical starts, child environments and explicit isolation |
| Are settings, state and logs separate? | `--test contracts` | Use conflicting XDG settings; remove cached output and verify the exit code survives |

Use the built CLI and real storage for interactions. Test algorithmic cases
such as journal framing directly. Keep each fixture in a fresh private
`VV_POOL_HOME` outside its Git checkout. For default discovery tests only,
clear the inherited environment and supply a disposable absolute `HOME`
before invoking the binary. Changing XDG variables alone is not isolation.
Use barriers with deadlines to
establish overlap. Observe starts independently of the scheduler's own
counters. Check the nearest case that must **not** share. Don't infer
general race freedom from one schedule or snapshot isolation from clean
endpoints.

## Exercise a release binary

Run in a subshell so the disposable home cannot leak into subsequent work:

```sh
(
  set -eu
  pool="$PWD/target/release/vv-pool"
  box=$(mktemp -d)
  export VV_POOL_HOME="$box/pool"
  trap 'rm -rf "$box"' EXIT
  "$pool" --version
  "$pool" --id-file "$box/id" -- sh -c 'echo first; echo second >&2; exit 7' || test "$?" = 7
  id=$(cat "$box/id")
  "$pool" inspect "$id" --json
  test "$("$pool" logs "$id" --stdout)" = first
  test "$("$pool" logs "$id" --stderr 2>&1)" = second
  "$pool" -- true
  "$pool" runs --json
)
```

Expect a `failed` run with code 7, two distinct streams and a second run
with `succeeded` and code 0. If an operation is delayed, inspect `status`
and `logs ID --follow` in the same disposable home instead of submitting
again. Cancel only runs you created. Record the revision, OS, command and
sanitized observation with a change, not raw logs or environment dumps.
