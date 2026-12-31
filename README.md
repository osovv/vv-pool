# vv-pool

When several terminals or coding agents run checks at once, **vv-pool**
limits how many run on your machine. By default, two commands run and
the rest wait. Identical checks can share one live run.

## Install

Linux or macOS, with a current stable Rust toolchain:

```sh
cargo install --locked --git https://github.com/osovv/vv-pool
```

The coordinator starts automatically. Try `vv-pool -- cargo build`.
Callers with the same `HOME` share one pool even with different XDG
profiles. Check `vv-pool paths` or set `VV_POOL_HOME` for a separate pool.

Use `vv-pool -h` for a summary, `vv-pool --help` for examples and
settings, or `vv-pool help logs` for a specific command.

## Wrap a project command

```json
{
  "scripts": {
    "test:fast": "vv-pool --dedupe --cache 30m -- bun scripts/test-fast.ts",
    "build": "vv-pool -- bun scripts/build.ts"
  }
}
```

Everyone still runs `bun run test:fast`. If a matching check is already
running in a clean Git worktree, the next caller gets its output from the
beginning and follows it live. `--cache 30m` also lets later callers reuse
a successful result for up to 30 minutes. Omit it for live sharing only.

```sh
VV_POOL_FORCE=1 bun run test:fast    # run again, even if another check is live
VV_POOL_VERBOSE=1 bun run test:fast  # show new, joined or cache-hit and the run ID
```

Use `--dedupe` only for checks with [equivalent, stable inputs](docs/cli.md#which-checks-can-share).
Leave it off for builds that need to write files in each checkout.
Use noninteractive commands only.

## Find a run or recover its output

```sh
vv-pool status
vv-pool runs
vv-pool logs ID --tail 50 --follow
```

[CLI and configuration](docs/cli.md) · [Positioning](docs/positioning.md) ·
[Principles](docs/principles.md) · [Verification](VERIFICATION.md) · [MIT](LICENSE)
