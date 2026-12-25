# apple

Builds macOS apps on Linux workers: Swift sources are compiled against an SDK imported
from a Mac, with no Mac and no Xcode in the build. Taken from
[caos-apple](https://github.com/softmax-universe/caos-apple) at `c9c6bcc`, moved to
Swift 6.3.2 and the macOS 26.5 SDK.

From another repository, name the rule by locator. As the `.caos-expr` of a directory:

```text
run --base:@@=github:softmax-universe/daveey-caos?rev=<sha>&dir=apple/rules/mac-app --src:@=Sources/MyApp --name=MyApp
```

It builds only on a server that the SDK was imported into ([`sdks/`](sdks/README.md)).

| path | |
|---|---|
| [`rules/mac-app`](rules/mac-app/README.md) | Builds one app bundle from a directory of Swift sources, and lists what it cannot do yet. |
| [`images/swift`](images/swift/flake.nix) | The image it runs on: the swift.org Linux toolchain with upstream lld. |
| [`sdks/`](sdks/README.md) | Apple's SDKs, by hash only, and how to import one. |
| [`demos/hello-swiftui-mac`](demos/hello-swiftui-mac/README.md) | A SwiftUI app built with the rule, and how to get it onto a Mac. |

`flake.lock` here pins nixpkgs for these images only; the rest of the repository uses the
one at the root.
