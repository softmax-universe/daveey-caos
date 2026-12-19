# caos-iroh-ffi

C FFI over [iroh](https://github.com/n0-computer/iroh) for the CAOS iOS app, and
the script that packages it as `CAOSIroh.xcframework`.

Standalone crate: it is **not** a member of `rust/Cargo.toml` (`[workspace]` in
its own manifest), so neither lock moves when the other does. The Linux
workspace pins iroh 1.2 for static-musl binaries; this one pins **iroh 1.4.1**
exactly (`=1.4.1`) for iOS.

| | |
|---|---|
| iroh | `=1.4.1`, `default-features = false`, `tls-ring` (no aws-lc-rs C build to cross-compile) |
| relay TLS | `iroh-relay` `platform-verifier`: the OS trust store (Security.framework), as `caos-iroh` does, so a TLS-intercepting proxy works |
| libc | `=0.2.183` |
| cpufeatures | **vendored** `vendor/cpufeatures` (0.3.2), see `vendor/cpufeatures/PATCHES.md` |
| wire protocol | dumbpipe's: ALPN `DUMBPIPEV0`, `hello`, then HTTP/1.1 on a stream. Same as `rust/crates/caos-iroh` |

## Why cpufeatures is vendored

On iOS the first iroh connection runs `cpufeatures` probes of `hw.optional.*`
sysctls from inside crypto, and not every iOS / simulator release has every node
(e.g. `hw.optional.arm.FEAT_DIT`). The 0.2 line `assert!`ed on a missing node,
which aborts the app; 0.3.x (resolved here) treats it as "feature absent". The
vendored copy pins that source in-tree with the contract documented and one
type fix (see `vendor/cpufeatures/PATCHES.md`, which is explicit that the
behavioural delta from upstream 0.3.2 is nil today). Cargo's `[patch.crates-io]`
applies it to every dependent (aes, sha2, blake3, curve25519-dalek, ...), and
`build-xcframework.sh` fails if it is not the copy in the graph.

## API (`include/caos_iroh.h`)

```c
CaosIrohClient *caos_iroh_client_connect(url, timeout_ms, cancel, &status, &error);
int             caos_iroh_request(client, method, path, header_names, header_values,
                                  header_count, body, body_len, timeout_ms, cancel,
                                  &response, &error);
```

**Cancellation is per request.** `CaosIrohCancelToken` is made with
`caos_iroh_cancel_token_new()`, handed to exactly one `caos_iroh_request`, and
cancelled from any thread. That aborts only that request's stream; the other
streams multiplexed on the same iroh connection (a long `GET /run` beside a
status poll) are untouched. Tie one token to one Swift `Task`:

```swift
let token = caos_iroh_cancel_token_new()
defer { caos_iroh_cancel_token_free(token) }
try await withTaskCancellationHandler {
    try await Task.detached { /* caos_iroh_request(..., token, ...) */ }.value
} onCancel: {
    caos_iroh_cancel_token_cancel(token)
}
```

Every fallible call returns a `CAOS_IROH_*` code and reports a message through
`error_out` (free with `caos_iroh_string_free`). No panic crosses the FFI
boundary.

## Build

```sh
ios/caos-iroh-ffi/build-xcframework.sh --test   # needs macOS + Xcode + rustup
```

Produces `build/CAOSIroh.xcframework` with **three slices** in two library
entries:

| library identifier | architectures |
|---|---|
| `ios-arm64` | arm64 (device, `aarch64-apple-ios`) |
| `ios-arm64_x86_64-simulator` | arm64 (`aarch64-apple-ios-sim`) + x86_64 (`x86_64-apple-ios`), lipo'd |

Minimum iOS defaults to 16.0 (`IPHONEOS_DEPLOYMENT_TARGET`). The release profile
uses **no LTO**: with LTO the staticlib holds LLVM bitcode that Xcode's older
LLVM cannot read (`nm`/`ld` fail with "Unknown attribute kind"). The archives
are large (device ~50 MB); the app's link step dead-strips them.

`cargo test --release` (host) runs the unit tests plus a loopback test that
stands up a relay-less iroh listener and proves a cancelled token aborts its own
request while the same client keeps serving others.
