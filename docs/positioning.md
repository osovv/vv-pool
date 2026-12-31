# Where vv-pool fits

A developer runs a type check. A code reviewer in another worktree starts
the same check. A local hook starts a build. Each invocation makes sense on
its own, but together they can slow the workstation down enough to cause
timeouts. Retrying failed checks adds to the load.

**vv-pool lets independent callers share a machine without coordinating with
each other.** The project author wraps the expensive command once. A person,
a coding agent and a local CI job can keep using the same project script.
The machine owner chooses how much work can run at once.

## What the caller gets

- **A place in line.** A build waits for capacity, then writes artifacts to
  the caller's own directory. A limit counts top-level runs, not CPU cores
  or worker threads inside a build.
- **One live check for equivalent requests.** When two clean checkouts
  request the same shareable check, both can read its output from the
  beginning and receive its result.
- **Optional reuse after completion.** A reviewer arriving a minute later
  can reuse a recent success if the project explicitly allows it. A caller
  can force a fresh run without editing the project.
- **A record of what ran.** If the terminal kept only the last ten lines,
  the caller can retrieve the earlier output without repeating the work.

## When to use something else

A shell lock is enough for a single exclusive operation. Use a build system
when the desired result is a restored artifact or a proof about a complete
set of inputs. Use OS resource controls for hard memory or CPU limits. Use
a job scheduler to distribute work across hosts.

vv-pool covers one trusted user's local batch commands. It does not intercept
other processes, infer which commands are safe to share, or require access
to an agent's conversations. A shared result only replaces another run
when the project can vouch for the inputs and doesn't need local effects.
