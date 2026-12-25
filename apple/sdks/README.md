# sdks

Apple's SDKs, one directory per SDK. Each evaluates to a tree holding one
entry, `sdk.tar.xz`, which is the SDK directory packed on a Mac. Rules take that
tree as their `sdk` argument.

**Apple's license forbids redistributing an SDK**, so none is ever committed. It
also forbids using or hosting one on computers that are not Apple's (section 2.7 of
the [Xcode and Apple SDKs Agreement](https://www.apple.com/legal/sla/docs/xcode.pdf)),
so decide that before importing one.
An entry here holds only the SDK's caos hash, which resolves only on a caos
server the tarball was imported into. Only the very same tarball gives the same
hash. Packing the SDK again gives another one, so on another server put the hash
you got into the entry.

| entry | SDK | from | Swift |
|---|---|---|---|
| `macosx-26.5` | MacOSX26.5.sdk | Command Line Tools | Apple Swift 6.3.2 |

An SDK's `.swiftinterface` files can only be read by the Swift that built
them. So the toolchain in [`images/swift`](../images/swift/flake.nix) must
match the SDK's Swift: the `swift-compiler-version` line in the SDK's
`usr/lib/swift/Swift.swiftmodule/arm64e-apple-macos.swiftinterface`.

## Importing an SDK

1. On the Mac, pack it:

   ```bash
   SDK=/Library/Developer/CommandLineTools/SDKs/MacOSX26.5.sdk; tar -C "$(dirname "$SDK")" --options xz:threads=0 -cJf ~/MacOSX.sdk.tar.xz "$(basename "$SDK")"
   ```

2. Send it:

   ```bash
   nix run github:NixOS/nixpkgs/dc5d91f840324650bac8c379428c7037a416959a#sendme -- send ~/MacOSX.sdk.tar.xz
   ```

3. In caos, run `caos-std/sendme-import` with the ticket. It returns the
   tarball's hash.
4. Make a directory here whose `.caos-expr` is
   `graft --sdk.tar.xz:hash=<that hash>`, like `macosx-26.5`, and a rule that
   uses it (`rules/mac-app/README.md`).
