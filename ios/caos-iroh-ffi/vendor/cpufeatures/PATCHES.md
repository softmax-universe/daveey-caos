# Local patches to cpufeatures 0.2.17

Vendored from crates.io (`cpufeatures` 0.2.17, MIT OR Apache-2.0; licenses kept
in this directory) and wired in with `[patch.crates-io]` in `../../Cargo.toml`.
Only `tests/`, `CHANGELOG.md`, `Cargo.lock` and `.cargo_vcs_info.json` were
dropped. `Cargo.toml` is the published, normalized one, unchanged.

## `src/aarch64.rs`: `sysctlbyname` no longer asserts (iOS)

Upstream's Apple `sysctlbyname` helper does `assert_eq!(rc, 0)` and
`assert_eq!(size, 4)`. `check!("dit")` calls it with `hw.optional.arm.FEAT_DIT`,
and `check!("sha3")` with `hw.optional.armv8_2_sha*`. Those `hw.optional.*` nodes
are not present on every iOS / iOS Simulator OS release the app supports, and on
a missing node `sysctlbyname` returns `-1` (`ENOENT`). The assert then aborts the
whole process from inside the first `ring` / `sha2` / `curve25519` feature probe
— i.e. at the first iroh connection, on a device or simulator that is otherwise
fine.

The patch returns `false` ("feature absent") when the call fails or does not
return 4 bytes, which is the correct reading of an OS that does not know the
feature; callers then take the portable code path.

It also spells the name pointer `*const libc::c_char` instead of `*const i8`, so
the call type-checks on every Apple target libc knows (`c_char` is `i8` on all of
them today; the alias is just the honest type).

Drop this directory and the `[patch.crates-io]` entry once upstream stops
asserting.
