#!/usr/bin/env bash
# Runs cwd'd into a client repo with this test tree at ./test and $CAOS_CLI
# set, INSIDE the dev stack — the suite's per-test job
# (dev/cli-test stages the repo, then runs this).
#
# The unit tests of the Rust crates under std/, not only llm-step's.
# tests/unit-test runs `cargo test` over rust/, and these are not in that
# workspace: rustc (or cargo, for std/llm-test-tool) builds each one with its
# path dependencies beside its source. So it does not run their #[cfg(test)]
# modules. This does, by laying each tree out the way its build does (crates.sh)
# and handing it to the cargo worker, which builds `--offline` on the baked
# crates.io deps (std/cargo, rust/crates/bake-anchor). host.sh runs the same
# layouts without a stack.
set -euo pipefail

commit() { git add -A && git -c user.email=test@caos -c user.name=caos commit -qm "$1"; }

# Target musl: the one target the deps bake carries (see tests/cargo-self).
tgt="$(uname -m)-unknown-linux-musl"

cargo_test() {
  chmod -R u+w "$1"
  commit "$1 with its path dependencies"
  "$CAOS_CLI" run "$1-result" --base:@=DEEP-DEPS/cargo \
    --tree:@="$1" --cmd=test "--target=$tgt"
}

. test/crates.sh
