# Working on vv-pool

Read [positioning](docs/positioning.md) for product scope and
[principles](docs/principles.md) for trade-offs. Use the
[verification guide](VERIFICATION.md) for checks and isolated live runs.
Keep examples and diagnostics in English and free of private paths,
credentials, real command output and machine-specific assumptions.

For changes to admission or process handling, trace one physical run with
two callers. Check what happens if either client, the coordinator or the
supervisor dies. Don't infer process ownership from a saved PID.

For identity changes, test a pair that should share and a nearly identical
pair that must not. For output changes, check both streams, a late reader
and early disconnection. For CLI changes, keep the documented JSON and
exit conventions in sync with the implementation and tests.

Do not use the developer's default pool for experiments. Set a temporary
`VV_POOL_HOME` or, for discovery tests, a temporary `HOME`. XDG settings
do not isolate a pool. Never cancel a run that the test did not create.
