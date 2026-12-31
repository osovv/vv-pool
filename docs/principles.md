# Decisions and trade-offs

## Share capacity across application profiles

The pool belongs to the user, not the application that starts it. Callers
with the same local home share one limit and history. Changing an XDG
profile must not create more slots or change the coordinator's settings.
Keep that profile intact for the command itself. If it affects a check,
include it in the check's identity, not the pool's identity.

## Prefer an extra run to a false pass

The project opts in to sharing. If the checkout is dirty or a probe is
inconclusive, use an ordinary slot. If a previously eligible checkout
changes, report a stale result rather than validating different code.
Endpoint checks cannot detect a change that was reverted between probes.
Don't describe them as snapshot isolation.

## Separate a request from a run

A **request** belongs to a caller. A **run** is one attempt to execute a
command. Ten requests can consume one slot. The first caller has no special
right to cancel a shared run. A client timeout stops that client waiting;
explicit run cancellation affects everyone. Drop unwanted queued work,
but let a started shareable check finish even with no subscribers.

## Preserve the command boundary

Keep the original argument boundaries, working directory, environment and
output streams. Put operator information in separate commands rather than
mixing progress messages with machine-readable child output. If a feature
needs terminal input, don't approximate it with a shared pipe: it falls
outside the batch contract.

## Prefer known ownership to fast recovery

A disconnected socket does not prove a command stopped. A free lock after
a supervisor crash does not prove its descendants exited. Reconcile
durable intent before reusing capacity. When ownership is uncertain,
explain the lost capacity instead of blindly resubmitting work or signaling
a recycled process ID.

## Separate log retention from permission to reuse a result

Readers must be able to fall behind without slowing down the command.
Keep output local, separate incomplete records from successful ones and
respect retention limits. A retained log alone never authorizes skipping
a later check. Both the producer and consumer must opt into caching.
The most recent attempt wins, not the most recent success. Count avoided work from
delivered outcomes, not from everyone who briefly subscribed.

## Keep participation local and explicit

The project decides which commands participate and which inputs matter.
The machine owner sets the shared limit. Neither a checkout nor a particular
caller gets an implicit bypass. Prefer a single binary and automatic
coordination to a service the user must install or operate separately.
