# rules/mac-app

Build one macOS app bundle (arm64) from a directory of Swift sources, on a
Linux caos worker, with no Xcode and no Mac in the build. The result is a
tree holding `<name>.app`.

```text
run --base:@@=github:softmax-universe/daveey-caos?rev=<sha>&dir=apple/rules/mac-app --src:@=Sources/MyApp --name=MyApp
```

| argument | |
|---|---|
| `src` | A tree of `.swift` files, searched recursively. The entry point must be an `@main` type: the sources are parsed as a library, so top-level code in `main.swift` does not compile. |
| `name` | The app's name: its module, its executable and `<name>.app`. A Swift identifier. |
| `bundle-id` | Optional. `CFBundleIdentifier`, default `dev.caos.<name>`. |
| `min-macos` | Optional. The deployment target, default `15.0`. |
| `version` | Optional. `CFBundleShortVersionString` and `CFBundleVersion`, default `1.0`. |
| `info-plist` | Optional. A whole `Info.plist` used in place of the generated one. It must name the executable `<name>`. |
| `resources` | Optional. A tree copied into `Contents/Resources`. Copied as is: asset catalogs and storyboards are not compiled. |

The SDK is bound: `sdks/macosx-26.5`, through `DEPS`. A curried argument
cannot be bound again, so another SDK is another rule. That is a directory
with this rule's `.caos-expr`, `sdk` pointed at another `sdks/` entry, and
`worker1` at this `build.sh` (both through `DEPS`).

A compile or link error fails the run, with the compiler's first errors as
the failure. A failed run is never cached, so fixing the source and running
again is all it takes.

## How the build works

`build.sh` runs on [`images/swift`](../../images/swift/flake.nix), which
holds the swift.org Linux toolchain with upstream lld as its Mach-O linker.

- **SDK.** The SDK arrives as one `.tar.xz` blob and is unpacked in the
  worker. Fetching an unpacked SDK from caos file by file (tens of thousands
  of files) exhausts the worker's ports.
- **Resource dir.** The Linux toolchain's `lib/swift` carries Linux builds of
  system modules (`dispatch`, `os`, `Block`, `CoreFoundation`, ...) whose
  module maps clash with the SDK's ("redefinition of module 'Dispatch'").
  `build.sh` makes a resource dir of symlinks without them.
- **Compile and link.** One `swiftc` call: `-target
  arm64-apple-macosx<min-macos>`, `-O`, `-parse-as-library`, and
  `-use-ld=lld`, which makes clang pick the image's `ld64.lld`. The linker
  signs the binary ad hoc.
- **Time.** About 70 seconds, a minute of which is the compiler reading the
  SDK's interfaces into an empty module cache. An unchanged build is a cache hit.
- **Bundle.** `build.sh` writes `Contents/MacOS/<name>`, `Info.plist` and
  `PkgInfo` itself.

The linker warns `directory not found for option -L.../macosx`, for a
runtime directory only a Darwin toolchain has. It is harmless and filtered
from the log.

## Not yet

- Swift packages (`Package.swift`) and dependencies: the sources are one
  module.
- Asset catalogs, storyboards and other resources that Xcode compiles.
- Launching or testing the app.
- Signing with a real identity, notarization, and x86_64 or universal builds.
