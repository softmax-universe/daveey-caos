#!/usr/bin/env bash
# The std crates' unit tests with plain cargo and no stack, for the GitHub
# `test` check (.github/workflows/test.yml). Run from anywhere:
#
#     bash tests/llm-step-unit/host.sh
#
# The layouts and checks are crates.sh, shared with the suite's worker.sh. This
# builds for the host target, not the musl one the suite uses.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"

# The layouts go outside the repository, so that cargo does not take them for
# members of rust/'s workspace. On a runner the path is the same every run, so
# the cached target directory is reused.
if [ -n "${RUNNER_TEMP:-}" ]; then
  work="$RUNNER_TEMP/std-crates"
  rm -rf "$work"
  mkdir -p "$work"
else
  work="$(mktemp -d)"
  trap 'rm -rf "$work"' EXIT
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$repo/rust/target/std-crates}"
# Outside the repository, so the toolchain file does not apply by itself.
cp "$repo/rust/rust-toolchain.toml" "$work/"

# DEEP-DEPS/ as the suite has it: each DEPS line is `<path> <name>`.
mkdir "$work/DEEP-DEPS"
while read -r path name; do
  case "$path" in "" | "#"*) continue ;; esac
  ln -s "$here/$path" "$work/DEEP-DEPS/$name"
done < "$here/DEPS"

cargo_test() {
  local result="$1-result" rc=0
  mkdir "$result"
  : > "$result/stderr"
  # Seeded with the workspace's lock, so that shared crates.io deps stay at the
  # versions the suite's bake vendors. Cargo rewrites it for this crate.
  cp "$repo/rust/Cargo.lock" "$1/"
  (cd "$1" && cargo test) 2>&1 | tee "$result/stdout" || rc=$?
  echo "$rc" > "$result/exit"
}

cd "$work"
. "$here/crates.sh"
