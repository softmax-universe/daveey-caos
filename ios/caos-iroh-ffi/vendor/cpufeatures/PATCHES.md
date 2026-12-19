# Local patches to cpufeatures 0.3.2

Vendored from crates.io (`cpufeatures` 0.3.2, MIT OR Apache-2.0; licenses kept in
this directory) and wired in with `[patch.crates-io]` in `../../Cargo.toml`. Only
`tests/`, `CHANGELOG.md`, `Cargo.lock` and `.cargo_vcs_info.json` were dropped;
`Cargo.toml` is the published, normalized one, unchanged. Reproduce the diff with
`curl -L https://crates.io/api/v1/crates/cpufeatures/0.3.2/download | tar xz` and
`diff -ru cpufeatures-0.3.2 vendor/cpufeatures`.

## Why vendor at all

`cpufeatures` is what `aes`, `sha2`, `blake3`, `curve25519-dalek`, `polyval` and
`chacha20` call (through iroh/noq) to pick hardware crypto paths, so on iOS it
runs at the first connection, from inside crypto, where a panic aborts the app
with no Swift frame to blame. On Apple targets every probe goes through one
function, `aarch64::sysctlbyname`, reading `hw.optional.*` nodes that do not all
exist on every iOS / simulator OS release.

0.2.17 (older iroh lockfiles) `assert_eq!`ed that the sysctl succeeded and
returned 4 bytes, which is an abort on a missing node. 0.3.x already reads a
failure as "feature absent". This crate's lock resolves 0.3.2, so the vendored
copy changes behaviour in no way that matters today; it is kept so that:

* the source the iOS binary's CPU probing runs is pinned in-tree and reviewable,
  not whatever a future `cargo update` resolves (the 0.2 -> 0.3 history shows the
  helper's panic behaviour is not stable across releases), and
* the one place that may still panic (the NUL-termination assert, a bug in the
  crate's own macros) is documented here.

`build-xcframework.sh` fails if the vendored copy is not the one in the graph.

## `src/aarch64.rs`

* `sysctlbyname`: documented as CAOS-patched (a missing node, failing call or
  wrong-sized answer is `false`, never a panic). Behaviour is upstream 0.3.2's.
* `name.as_ptr().cast::<i8>()` becomes `.cast::<libc::c_char>()`, so the call
  type-checks on any Apple target libc describes (`c_char` is `i8` on all of them
  today; the alias is the honest type).

Drop this directory and the `[patch.crates-io]` entry if you stop caring about
pinning the source.
