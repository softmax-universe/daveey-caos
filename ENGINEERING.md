# Engineering rules

Normative: every change meets these rules. [SPEC.md](SPEC.md) says how caos
works and [AGENTS.md](AGENTS.md) how to work on it. MUST and MUST NOT are
requirements. A rule that nothing checks is listed under [Gaps](#gaps).

## Enforcement layers

Strongest first:

1. **Closed types (Rust, Go, Swift)** make a wrong state fail to compile. In
   Rust and Swift, use an `enum` and match it without a catch-all arm, so an
   unhandled case fails to compile too. Go does not get compile-time
   exhaustiveness: use a named type or a sealed interface, and fail loudly in
   `default`, which catches a missing case only at run time.
2. **Automated tests** fail on a wrong behavior. Suite tests are entries under
   `tests/`, run with `caos-std/caos-test`.
3. **Prose**: this file, `AGENTS.md`, `design/`, comments and review.

Put a rule in the strongest layer that can hold it. A review correction that
comes up twice SHOULD become a type or a test.

## Ownership boundaries

Each decision has one owner. Others give it facts or ask it; they MUST NOT keep
a second copy of its policy.

| Owner | Owns |
| --- | --- |
| `rust/crates/server` | hosting evaluation, secret grants, job dispatch, the result cache |
| `rust/crates/caos-eval` | the `.caos-expr` grammar and the evaluation walk |
| `rust/crates/runnerd` | launching worker containers |
| `rust/crates/caos` | the client library that workers and hosts share: objects, currying, transports, forming requests |
| `rust/crates/caos-cli` | host-side session coordination and session policy |
| `rust/crates/session-protocol` | session records and the rules for reconciling them |
| `std/<tool>` | one tool's behavior and help; the git tools reach GitHub through `std/github` |
| `tests/`, `dev/` | verification and the dev stack; production code does not depend on them, except as below |

The one exception: `std/caos-test` and `std/caos-build` route to the stack
daemon in `dev/test-stack`. Clients MUST NOT evaluate `.caos-expr` themselves
(SPEC.md, "Submitting work").

A change that moves a decision to another owner MUST remove it from the old one.

## Change kinds

Say which kind each change is in its PR. Split a change that is more than one.

| Kind | Meaning | Must carry |
| --- | --- | --- |
| `refactor` | no observable behavior changes | what was removed or moved, and where each behavior it supplied lives now; the existing tests pass without weakened assertions |
| `behavior change` | observable behavior is added, altered or removed | the old and new behavior, why, and a test of the new one |
| `bug fix` | behavior is brought back to what was intended | a test that fails without the fix and passes with it |
| `non-production` | only docs, tests, build or CI change; what caos does stays the same | what changed and how it was checked |

A missing test or an awkward implementation does not show that a behavior is
unwanted. A refactor that needs a behavior to go is a `behavior change`.

## Outcomes are closed types

An operation that can end in more than one way that its caller must treat
differently MUST return a closed type with one variant for each. Success,
failure, cancellation and conflict MUST NOT be folded into a `bool`, a
`None`/`nil`, an empty value or a timeout. `MergeOutcome` and `ToolResult` in
`rust/crates/session-protocol` are examples.

This does not ask for recovery code: an unexpected error still dies (SPEC.md,
"Principles of reliability"), except in optional work as described next.

## Optional work stays off liveness paths

A liveness path is one that other work waits on, such as dispatching a job,
renewing a lease or delivering a result. Optional work, such as traces,
metrics, cache writes and cleanup, MUST NOT be able to fail it or stall it. This
narrows dying on unexpected errors: an unexpected failure in optional work is
logged with its details and ends that work, not the process or the path.

Where optional work attaches to such a path, a test MUST inject both faults,
the work failing and the work never returning, and show that the path still
makes progress. Catching errors does not cover a hang. Do not meet this rule by
deleting diagnostics that people rely on.

## Gaps

Nothing enforces these today. Reviewers check them by hand.

- **CI.** `release.yml` runs the suite only in `softmax-universe/caos`.
  `test.yml` runs on every pull request but covers only what needs no stack
  ([AGENTS.md](AGENTS.md#before-committing) lists it). In any other copy of this
  repository, run `caos-std/caos-test` with `only` as
  [AGENTS.md](AGENTS.md#running-the-tests) says, and report in the PR what ran
  and what did not.
- **Outcome types.** No check finds an operation that folds outcomes into a
  `bool`, `None`/`nil`, empty value or timeout.
- **Catch-all arms.** In the `session-protocol`, `caos-eval`, `caos-world`,
  `git-locator`, `caos`, `caos-cli`, `caos-iroh`, `runnerd`, `server` and
  `worker-*` crates, Clippy rejects a catch-all arm only where the matched value
  is itself an enum other than `Option` or `Result`. It does not check enums
  inside a tuple, `Option` or other wrapper, or `matches!`. The lints are set in
  the library and binary roots and `caos-iroh`'s `tests/transport.rs`, so other
  integration tests are unchecked. So are the other Rust crates and Swift's
  `default`.
- **Go and Swift.** `tests/go-vet` runs `go vet` over `std/go/prelude` and the
  Go workers under `std/`; `test.yml` also vets the Go modules under `prod/`,
  `integrations/delta/connector` and the single-file Go scripts (not
  `tests/go-build/multi`). Neither the suite nor CI runs the Swift tests in
  `apps/macos-runner`.
- **Ownership and change kinds.** No check covers the ownership rules or a PR's
  declared kind.
- **Fault injection.** [design/liveness-paths.md](design/liveness-paths.md)
  lists the liveness paths of `rust/crates/server` and audits the optional work
  on them. [design/liveness-paths-runnerd.md](design/liveness-paths-runnerd.md)
  does the same for the Linux backend of `rust/crates/runnerd` (not
  `macos.rs`). Most of that work has no test that injects either fault, nothing
  checks that the lists are current, and other code is not listed.
