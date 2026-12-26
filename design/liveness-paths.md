# The server's liveness paths

The audit behind [ENGINEERING.md, "Optional work stays off liveness
paths"](../ENGINEERING.md#optional-work-stays-off-liveness-paths), for
`rust/crates/server` only. It describes the code at commit
`9ea53ecfb400688b469fbae9b6e081414bc653f7`.

## How to read it

- **Fails** and **Hangs** say whether that fault stays off the path. They are
  judged by reading the code. Only a named test has injected the fault.
- **delays**: the path waits for the fault and then goes on. A Redis call has a
  5 s timeout (`compute::REDIS_TIMEOUT`) on the connect, and on each write and
  read. That is not a deadline for the whole call, and name resolution is
  outside it (`compute::redis_connect`).
- **no**: the fault can fail or stop the path.
- **not verified**: neither reading nor a test settled it.
- **Test** is what injects the fault; **none** means nothing does.

The tests named here are in `rust/crates/server/src/redis_liveness_tests.rs`.
Their short names:

| Short | Test |
| --- | --- |
| T-fail | `redis_liveness_result_is_delivered_when_writes_fail` |
| T-trace | `redis_liveness_hung_trace_writes_do_not_delay_the_result` |
| T-cache | `redis_liveness_hung_cache_write_delays_the_result_by_one_timeout` |
| T-queue | `redis_liveness_full_trace_queue_does_not_block` |
| T-walk | `redis_liveness_failed_walk_memo_is_logged_and_the_walk_answers` |
| T-image | `redis_liveness_failed_image_memo_is_logged_and_the_image_converts` |
| T-session | `redis_liveness_hung_trace_read_does_not_delay_session_call` (a failing read: `redis_liveness_failed_trace_read_does_not_fail_session_call_or_phase`) |
| T-phase | `redis_liveness_hung_trace_read_does_not_delay_phase` (a failing read: the same test as T-session) |
| T-layer | `redis_liveness_failed_layer_memo_is_logged_and_the_layer_converts`, `redis_liveness_hung_layer_memo_delays_the_layer_by_three_timeouts` |
| T-expr | `redis_liveness_failed_expression_memo_is_logged_and_the_walk_answers`, `redis_liveness_hung_expression_memo_delays_the_walk_by_two_timeouts` |
| T-keys | `redis_liveness_failed_keys_in_use_write_is_logged_and_the_request_is_admitted`, `redis_liveness_hung_keys_in_use_write_delays_admission_by_one_timeout` |

T-queue records events directly. T-walk evaluates the root of a tree with no
`.caos-expr`, and T-image converts an image that is only a base, each with its
memo's reads and writes failing. T-session and T-phase call
`status::session_call` and `status::phase` directly. T-layer converts one layer
with `compute::ensure_layer`, T-expr evaluates the root of a tree whose
`.caos-expr` dispatches nothing, and T-keys admits a request whose reader key
holds an empty store, each with its Redis calls failing and then hanging. The
other three drive one `GET /run` with a native worker and no trace root. So
these tests do not reach the receipt's image lookup or tickets, and none hangs
the walk or image memo.

Other cards cover: f891a5e480d6435c91fe2d8cd83cc6b5 (Redis connect, trace
writes; done)
and 815220db36a248028fdc79c13e9711cd (registry and skopeo deadlines).

`module::function` below is in `rust/crates/server/src/module.rs`.

## Every path

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| Trace events. Queued to writer threads, dropped when the queue is full | `status::record`, `status::writer` | yes | yes | T-fail; T-trace, T-queue |
| Log lines. `eprintln!` panics if stderr cannot be written. The sweeper, pruner and trace writer threads and the `ticket-lease` renewer write their lines with `log_line!` (`main.rs`), which ignores the error; a line added on their paths must too. A request thread still uses `eprintln!` in places and then loses its job (`threads::Pool::work`) | every file | the four threads: yes. Request threads: **no** | **no**: the write blocks, in places under a lock | `runner::tests::the_sweeper_survives_an_unwritable_stderr`, `tests::the_pruner_survives_an_unwritable_stderr` (in `main.rs`), `status::trace_writer_tests::a_trace_writer_survives_an_unwritable_stderr`, and the renewer's under Lease renewal (all failing, Linux). Hang: none |

## Admitting a request

Every request that asks for work and names a reader key.

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| Recording the keys in use, for `/metrics` | `secrets::Context::admit` | yes, logged | delays | T-keys |

## Job dispatch

`GET /run`, promise sub-runs, `POST /sub-run`, and the runner's
`POST /runner/poll`.

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| `requested`, `started` events | `compute::run_dispatch`, `compute::run_dispatch_inner` | yes | yes | T-fail; T-trace |
| `child` events, recorded before the run they name | `compute::resolve_promise`, `compute::ServerEvalHost::dispatch`, `compute::start_bundle` | yes | yes | none |
| Work request counter, in memory | `compute::run_work_request_receipt` | yes (atomic) | yes | none |
| Result cache reads, one before and one after claiming the flight | `compute::run_prepared_request`, `compute::claim_flight_after_miss` | yes, logged | delays, twice | none |
| Image and layer memo reads | `compute::convert_git_image`, `compute::ensure_layer` | yes, logged | delays, twice each, the second under a per-key lock. Callers that miss on one key take turns under it | T-image (image, failing). Layer: T-layer, one caller |
| Image and layer memo writes | the same two | yes, logged | delays, under the lock | T-image (image, failing). Layer: T-layer |
| Removing the layer's temporary directory | `compute::build_layer_tar` | yes, logged | not verified | none |
| Pool accounting, queue-time histogram and usage counts, in memory, under the rendezvous lock | `runner::poll`, `runner::claim` | not verified | not verified | none |

The registry requests and `skopeo copy` are not optional. They have deadlines
on the commit above (815220db, `compute::registry_deadline_tests`).

## Result delivery

`POST /runner/result`, then the thread that waits for the job, up to the answer.

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| `ended`, `continuation`, `out-trace` events | `compute::run_dispatch`, `compute::resolve_promise`, `runner::result` to `compute::run_dispatch_inner` | yes | yes | `ended`: T-fail, T-trace. The others: none |
| Result cache write, while the flight is held | `compute::run_dispatch_inner` | yes, logged | delays, waiters too | T-fail; T-cache |
| The receipt's image lookup, after the result, for non-native git images | `compute::run_with`, `compute::receipt_image` | yes, logged | delays | none |
| Pool accounting, run-time histogram and usage counts, in memory, under the rendezvous lock | `runner::result` | not verified | not verified | none |

`compute::pin_result` is not optional: a run succeeds only once its result is
pinned. Its reflog line (`ref_files::append_reflog`) is history, and a failure
to write it fails the move (not verified whether `git update-ref`, tried next,
fails too).

## Lease renewal

`POST /runner/lease`, the sweeper thread (`runner::spawn_sweeper`), and the
ticket owner's lease (`compute::hold_lease`, renewed by the `ticket-lease`
thread).

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| Scans under the same lock as renewal, for `/metrics`, `/usage` and `/runner/pools` | `runner::metrics`, `runner::usage`, `runner::pools` | yes: a poisoned lock is taken anyway (`runner::lock`) | not verified (in memory) | none |
| Evicting idle owners, for a waiting job or for being idle too long. It runs on the thread that also expires lapsed leases | `runner::evict_idle_owners` and `runner::evict_long_idle_owners`, from `runner::sweeper_tick` | yes: a panic is caught, and the next pass runs | **no** (in memory) | `runner::tests::a_panicking_eviction_step_does_not_end_lease_expiry` (panic). Hang: none |
| Log line when the ticket lease cannot be written | `compute::renew_lease` | yes: the write's error is ignored | **no**: the write blocks renewal | `compute::ticket_lease_tests::ticket_lease_survives_an_unwritable_stderr` (failing, Linux). Hang: none |

That log line is the only optional work on the ticket lease. The renewer is
started once (the `HELD` `OnceLock`) and never restarted: if its thread ended,
peer servers would treat this server's pending tickets as `Gone` once the lease
expired.

## Tickets

`/start`, `/wait`, `/result`, `/eval/<verb>` and MCP tool calls.

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| `requested`, `started`, `name`, `ended` events; a bundle's `child` | `compute::start_work`, `compute::start_bundle` | yes | yes | none (the same queue as above) |
| Storing the session's trace root, for an MCP call | `compute::session_trace_root`, from `mcp::record_call` | yes, logged | not verified | none |
| Opening the session's trace: a read, once per session and server process, on the root's writer thread | `status::session_call`, from `compute::start_work` and `mcp::record_call` | yes, logged | yes | T-session |

## A job's own trace calls

The job's worker waits for the answer to `POST /trace/child` and
`POST /trace/phase`.

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| `child` edge | `runner::trace_child` | yes | yes | none |
| Phase: reads records to close the last phase, on the parent's writer thread | `status::phase` | yes, logged | yes | T-phase |

## Evaluation

`/eval`, `/submit`, `/start` with a bundle, and `eval` continuations.

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| Walk memo read and write | `compute::evaluate` | yes, logged | delays | T-walk (failing) |
| Per-expression memo read and write | `eval_cache::get`, `eval_cache::put` | yes, logged | delays, for each expression on the walk that is not in this process's memory (`eval_cache::get` looks there first) | T-expr |
| `child` event for each run the walk dispatches | `compute::ServerEvalHost::dispatch` | yes | yes | none |
| Evaluation time histogram, in memory | `compute::evaluate` | yes (atomics) | yes | none |
| Grant record write | `secrets::record_grant` | yes, logged | delays | none |
| Session trace of a top-level walk | `compute::evaluate` | yes | yes (`status::session_call`) | T-session (`session_call` alone) |
| Locator tree memo ref | `locator::resolve_root` | yes, logged | delays: up to 10 s, then git is stopped | `locator::tests::a_failed_tree_memo_write_still_resolves`, `a_hung_tree_memo_write_still_resolves` |
| Approved tool memo ref | `grant_history::tool_tree_endpoint` | yes, logged | delays: up to 10 s, then git is stopped | `grant_history::tests::a_failed_approval_memo_write_still_answers`, `a_hung_approval_memo_write_still_answers` |
| Removing fetch staging | `locator::Staging` (drop) | yes, logged | not verified | none |

The deadline on the approved tool memo covers its ref write only. The
`git hash-object` that writes the `absent` marker and the `git rev-parse` that
reads the memo have none.

`secrets::records`, which reads the grant records back, is not optional. A
failed read there is a 503 and is not remembered. A record that does not parse
is logged and skipped, so it grants nothing.

## Git transfers and secrets pushes

`git::serve`, `/git/import`, `/git/push`, `/secrets/push`.

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| Read and write counters | `git::serve` | yes (atomics) | yes | none |
| Removing import staging | `import::Incoming` (drop) | yes, logged | not verified | none |
| Removing the ignore-check directory, after the check. A leftover from an earlier check is removed before it, and that failure still refuses the push | `push::ignored_files` | yes, logged | not verified | `push::tests::a_failed_scratch_removal_still_answers` (fails only) |
| Pruning replaced secrets, under the push lock | `secret_store::prune`, from `secret_store::push_endpoint` | yes, logged | delays: up to 60 s, then the prune is killed | `secret_store::tests::a_prune_that_hangs_or_fails_does_not_block_pushes` |

## Objects and refs

`/object`, `/objects`, `/read`, `/ref` and the `ref` waits (`refs::wait_for_change`).
The only optional work found is removing temporary files (`loose::write_temp`,
`loose::write_durable`, `loose::write_batch`; failures ignored, hang not
verified, no test) and the reflog (`ref_files::append_reflog`), whose failure
fails a ref move.

## Background and startup

| Optional work | Where | Fails | Hangs | Test |
| --- | --- | --- | --- | --- |
| Pruning old request and result refs, on its own thread. It takes ref locks that pushes and pins also take | `main::spawn_request_ref_pruner` | yes: it fails no request; see below | delays: up to 300 s, then git is stopped and a later sweep retries | `tests::a_sweep_that_git_refuses_is_an_error_not_a_prune` (fails), `tests::a_sweep_whose_git_hangs_is_stopped_and_the_next_one_prunes` (hangs), both in `main.rs` |
| Removing a crash's temporary objects, before the server listens | `loose::sweep_temporaries` | yes, not logged | **no** | none (success only) |
| `/metrics`' count of keys, from Redis | `secrets::metrics` | yes, logged | delays the scrape | none |

The git calls with a deadline above are sent SIGTERM at it, on which git
removes its lock files. A git that SIGTERM does not end is killed a second
later and can leave them: `<ref>.lock`, which refuses every later write of that
ref, and for a deletion `packed-refs.lock`, which refuses every later ref
deletion, until someone removes them. The pruner then deletes nothing: no request fails, but refs pile up, and
`main::spawn_request_ref_pruner`'s comment records suite runs slowing as they
did.
