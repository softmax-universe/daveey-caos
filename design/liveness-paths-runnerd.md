# runnerd's liveness paths

The audit behind [ENGINEERING.md, "Optional work stays off liveness
paths"](../ENGINEERING.md#optional-work-stays-off-liveness-paths), for the
Linux (`docker`) backend of `rust/crates/runnerd`: `main.rs`, `load.rs` and
`server_url.rs`. It describes the code at commit
`b55cf54ab14d71c40d7a1e22a8048e7c65f4e7c0`. The server's is in
[liveness-paths.md](liveness-paths.md).

**Out of scope:** `macos.rs`, the `--backend=macos` runner. `server_url.rs`
serves only that backend and is listed by itself at the end. What runnerd calls
in the `caos` crate (`caos::runner`) is named where it is on a path, but its own
optional work is not audited here.

## How to read it

- **Fails** and **Hangs** say whether that fault stays off the path. They are
  judged by reading the code. Only a named test has injected the fault.
- **delays**: the path waits for the fault and then goes on.
- **no**: the fault can fail or stop the path.
- **not verified**: reading did not settle it, and no test does.
- **Test** is what injects the fault; **none** means nothing does.

`main::function` is in `rust/crates/runnerd/src/main.rs`, and `load::function`
and `server_url::function` in the files of those names. The tests named are the
`tests` module of `main.rs`.

A short call to the engine goes through `main::bounded_output`, which kills the
client at its deadline: `main::CALL_LIMIT` (60 s), or `main::PULL_LIMIT`
(30 minutes) for `pull` and `create`. The deadline is on the client process. A
descendant of it that kept its output pipes open would still hold the call (not
verified whether an engine client leaves one).

## Log lines

Every line is an `eprintln!` or `eprint!`. These panic if stderr cannot be
written, and block while a write does not return. Nothing in runnerd catches the
panic. It ends the thread: for slot 0, which is the main thread, that is the
process; for another slot, `main::ACTIVE_SLOTS` is never counted down, so a
drain cannot finish. One blocked write holds the lock on stderr, so each other
thread stops at its next line.

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| Startup lines, before any slot polls. `stack/serve` waits for the one that says `slots, server` | `main::main`, `main::as_address`, `main::required_args`, `main::reap_leftovers` | **no**: the process ends | **no**: no job is polled for | none |
| The line for a failed poll, as when the server restarts | `main::slot_loop` | **no**: the slot ends | **no** | none |
| The line that names a claimed job, before the server is told it arrived | `main::run_container` | **no**: the slot ends and the job does not start. The server offers it again, to a runner that may have the same fault | **no**: the job does not start; offered again the same way | none |
| Lines between accepting a job and starting its container, while its lease is renewed | `main::image_grants`, `main::declared_grants`, `main::container_command`, `main::run_container` (the old-image line) | **no**: the job does not start and the slot ends. The renewal stops as the thread unwinds, so the server fails the job after its silence limit | **no**: the job does not start and its renewal goes on, so silence never fails a job of no instance | none |
| Relaying the container's log and naming the crash, **before the failure is posted** | `main::run_container`, `main::run_with_stdin` | **no**: the failure is not posted, so the server has only the silence to go on, and the log is lost. The container is not removed. After a job that succeeded, the slot still ends | **no**: the failure is not posted and the renewal goes on, so silence never fails a job of no instance. After a job that succeeded, the slot does not poll again | none |
| Lines after the report: it could not be posted, or the container could not be removed | `main::run_container`, `main::remove_container` | **no**: the slot ends | **no**: the slot does not poll again | none |
| The line for a container that could not be stopped, on the renewal thread | `main::stop_job_container` | **no**: the thread ends, so the stop is not tried again and the slot stays on the job's container | **no**: the same | none |
| Lines on the drain thread | `main::own_containers`, `main::tell_to_drain`, from `main::drain_containers` | **no**: the thread ends, so no container is told to drain, and a resident worker can keep the process from ending | **no**: the same | none |
| The `drained` line, under the `ACTIVE_SLOTS` lock | `main::slot_loop` | **no**: the process ends by a panic, not with status 0 | **no**: the process does not end | none |

## Startup

Before any slot polls.

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| Resolving the server's host to an address, once, as a shortcut for every later request | `main::as_address`, from `main::resolve_server_url` | a failed lookup: yes, the name is kept. An address that later goes stale: **no**, polls and workers keep using it until runnerd restarts | not verified: the lookup has no deadline of runnerd's own | none |
| Listing the containers a predecessor left | `main::own_containers`, from `main::reap_leftovers` | yes, logged | delays: up to 60 s | `cleanup_goes_on_when_the_engine_fails`, `cleanup_goes_on_when_the_engine_never_answers` |
| Removing them, one at a time | `main::reap_leftovers`, `main::remove_container` | yes, logged | delays: one removal that gets no answer ends the sweep after 60 s. Slow removals that do answer add up, with no bound on the whole | `a_crash_is_reported_when_removal_fails`, `a_crash_is_reported_when_removal_never_returns` |

## Polling

`main::slot_loop`, `main::poll`, `main::poll_job`.

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| First load sample: reads `/proc` on the polling thread, and every other slot waits for it | `load::machine`, `load::Meter::start` | yes: the poll says nothing about load | **no** | none |
| Later samples, on their own thread. The poll only reads the last one | `load::Meter::start` | yes: the poll says nothing, or the last value if the thread ended | yes: the last value is said | none |

## Launching a job

`main::run_container`: `caos::runner::accept_job`, the heartbeat
(`caos::runner::Heartbeat::of_job`), then `run`, or `create`, `cp` and `start`
for an image with an older `caos` (`main::run_with_our_runner`).

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| Asking the image for its grants, pulling it if it is not there. Needed only by an image that declares one | `main::image_grants`, `main::inspect_image` | yes, logged: the job runs with no grant | delays: up to 60 s for the `inspect`, or 30 minutes and more for a `pull` | `a_failed_inspect_is_retried_and_a_successful_one_memoized`, `an_inspect_that_never_returns_grants_nothing`, `a_pull_that_never_returns_grants_nothing` (none goes on to launch) |
| Reading this host's name, for the label the next startup sweep looks for | `main::owner_id`, from `main::container_command` | yes: `unknown` is used | not verified (a local file) | none |
| Removing the container of the first try, before the old-image fallback creates one of the same name | `main::remove_container`, from `main::run_container` | **no**: the name is still taken, so `create` fails and so does the job (the engine's refusal of a used name is not verified here) | delays: up to 60 s; then as for a failure | none |

`run` and `start --attach` last as long as the job and have no deadline.

## Lease renewal

`caos::runner::Heartbeat::of_job` renews on its own thread. runnerd's part is
what it calls to stop a job, `main::stop_job_container`. That stop is not
optional, and has a 60 s deadline. Its only optional work is the line under
[Log lines](#log-lines).

## Ending a job

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| Holding the container's whole log in memory until it exits, to relay it and to send its tail with a failure. A warm container serves many jobs, and nothing caps the buffer | `main::run_with_stdin` | not verified: whether it can grow enough to end the process | not applicable | none |
| Removing the container, after any failure report and before the next poll | `main::remove_container`, from `main::run_container` | yes, logged: the container is left behind | delays: the slot, up to 60 s | `a_crash_is_reported_when_removal_fails`, `a_crash_is_reported_when_removal_never_returns` |

`main::post_failure` is not optional. It is one attempt, with a 30 s timeout,
and is not retried.

## Draining

`SIGUSR1`: the slots stop polling and the process ends when none is busy.

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| Listing the running containers and signalling them, on their own thread, every 2 s | `main::drain_containers`, `main::own_containers`, `main::tell_to_drain` | yes: the next pass tries again | delays: up to 60 s for each call | `cleanup_goes_on_when_the_engine_fails`, `cleanup_goes_on_when_the_engine_never_answers` (the calls, not the loop) |

## In the container

`main::container_runner` reads the job from stdin and hands it to
`caos::runner::run`. Its only optional work is the line `main::main` writes when
that fails. A failed write still ends the process with a nonzero status; whether
the write can block there is not verified.

## `server_url.rs` (macOS backend only)

`main::main` calls `server_url::resolve` under `--backend=macos` alone. The URL
file, the key file and the `caos://` bridge are not optional.

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| The line that says which URL serves a ticket, before the runner starts | `server_url::resolve` | **no**: the process ends | **no**: the runner does not start | none |
