#!/usr/bin/env bash
# Runs cwd'd into a client repo with this test tree at ./test and $CAOS_CLI
# set, INSIDE the dev stack — the suite's per-test job
# (dev/cli-test stages the repo, then runs this).
#
# The unit tests of the Rust crates under std/, not only llm-step's.
# tests/unit-test runs `cargo test` over rust/, and these are not in that
# workspace: rustc (or cargo, for std/llm-test-tool) builds each one with its
# path dependencies beside its source. So nothing else runs their #[cfg(test)]
# modules. This does, by laying each tree out the way its build does and handing
# it to the cargo worker, which builds `--offline` on the baked crates.io deps
# (std/cargo, rust/crates/bake-anchor).
#
# A std crate that gets its first test is added here and in DEPS.
set -euo pipefail

fail() { echo "FAIL: $*" >&2; exit 1; }
commit() { git add -A && git -c user.email=test@caos -c user.name=caos commit -qm "$1"; }

# Target musl: the one target the deps bake carries (see tests/cargo-self).
tgt="$(uname -m)-unknown-linux-musl"

# Copy the crate at DEEP-DEPS/<mount> to <dir>. Copied out of the mounts
# (DEEP-DEPS is staged from read-only content), and only what cargo reads: a
# deepened mount also carries DEEP-DEPS/ and the caos metadata, which cargo has
# no use for.
put() {
  mkdir -p "$2"
  cp DEEP-DEPS/"$1"/Cargo.toml "$2/"
  cp -rL DEEP-DEPS/"$1"/src "$2/src"
}

# `cargo test` of the crate laid out in ./<crate>; the output is left in
# ./<crate>-result.
run_tests() {
  local crate="$1" result="$1-result" passed=0 n
  chmod -R u+w "$crate"
  commit "$crate with its path dependencies"

  echo "== cargo test of std/$crate ==" >&2
  "$CAOS_CLI" run "$result" --base:@=DEEP-DEPS/cargo \
    --tree:@="$crate" --cmd=test "--target=$tgt"

  # A cargo job REPORTS rather than fails: a broken build or a failing test
  # comes back as a value with a nonzero `exit`, so the run succeeding says
  # nothing.
  if [ "$(cat "$result/exit")" != "0" ]; then
    echo "---- stderr ----" >&2; tail -c 4000 "$result/stderr" >&2 || true
    echo "---- stdout ----" >&2; tail -c 4000 "$result/stdout" >&2 || true
    fail "cargo test of std/$crate exited $(cat "$result/exit")"
  fi

  # An exit of 0 with no tests would pass too (a wrong layout can leave cargo
  # with nothing to run), so check that tests RAN. Summed, because cargo prints
  # one result line per target (llm-client has its doc-tests' too).
  while read -r _ _ _ n _; do
    passed=$((passed + n))
  done < <(grep -E '^test result: ok\. [0-9]+ passed' "$result/stdout")
  if [ "$passed" -eq 0 ]; then
    fail "no passing tests in std/$crate: $(tail -c 2000 "$result/stdout")"
  fi
  echo "  ok: std/$crate: $passed passed" >&2
}

# Fail unless the named test of <crate> ran and passed.
must_pass() {
  grep -qF "test $2 ... ok" "$1-result/stdout" || fail "$2 did not run and pass"
}

# Each layout is the one in the crate's Cargo.toml: its own Cargo.toml and src/
# at the root, each path dependency in a directory of its own name beside them.
# session-protocol reaches git-locator as `../git-locator`, which is the same
# directory from here.
put llm-step llm-step
for dep in session-protocol git-locator worker-common; do
  put "$dep" "llm-step/$dep"
done
run_tests llm-step
# Some of the tests that motivated this entry.
for name in \
  tools::tests::copy_and_move_refuse_what_cannot_work_before_touching_the_tree \
  tools::tests::remove_refuses_the_protocol_directory_and_bad_paths \
  tools::tests::the_direct_tools_are_declared_with_the_arguments_the_worker_reads; do
  must_pass llm-step "$name"
done

# The model worker llm-step runs for every round. Its tests are the ones of the
# max_tokens continuation, which was the step's until the model became a worker
# of its own.
put model-http model-http
for dep in llm-client worker-common; do
  put "$dep" "model-http/$dep"
done
run_tests model-http
must_pass model-http tests::a_capped_reply_is_continued_with_a_prefill_and_returned_whole

put run-and-update-ref run-and-update-ref
for dep in session-protocol git-locator worker-common; do
  put "$dep" "run-and-update-ref/$dep"
done
run_tests run-and-update-ref

put files files
put worker-common files/worker-common
run_tests files

put llm-call llm-call
for dep in llm-client worker-common; do
  put "$dep" "llm-call/$dep"
done
run_tests llm-call

# A library, laid out as the one member of a workspace so that no src/lib.rs
# lands at the root. The cargo worker copies a tree over its baked workspace
# root without pruning it, and a src/lib.rs left there gives a later job in the
# same container a lib target its tree does not have.
put llm-client llm-client/llm-client
printf '[workspace]\nmembers = ["llm-client"]\nresolver = "2"\n' > llm-client/Cargo.toml
run_tests llm-client

# Built by cargo, not rustc, so its Cargo.toml names its path dependencies under
# DEEP-DEPS/.
put llm-test-tool llm-test-tool
for dep in session-protocol git-locator; do
  put "$dep" "llm-test-tool/DEEP-DEPS/$dep"
done
run_tests llm-test-tool
