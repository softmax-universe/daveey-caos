# hello-swiftui-mac

A SwiftUI app for macOS, built on Linux in caos by
[`rules/mac-app`](../../rules/mac-app/README.md) and run on a Mac.

This directory's `.caos-expr` runs the rule on `HelloSwiftUI/`, so evaluating
the directory is the build:

```text
eval-path(path="sources/<repo>/<layer>/apple/demos/hello-swiftui-mac")   ->  tree {HelloSwiftUI.app}
```

It is also the smallest example of using the rule. Inside this repository
the rule is named through `DEPS`. Another repository names it by locator
(the top-level [README](../../README.md)).

## Getting the app onto a Mac

With caos' `sendme-export`, given the hash `eval-path` printed, passed both
as the object and as its affinity (which names the process that serves it):

```text
run(path="caos-std/sendme-export", arguments={"object": "<hash>", "affinity": "<hash>", "name": "build"})
```

It returns a `sendme receive <ticket>` command at once and keeps serving for
10 minutes. A tree is sent as `build.tar`, because sendme does not carry file
modes and the app's executable would lose its x bit. On the Mac:

```bash
nix run github:NixOS/nixpkgs/dc5d91f840324650bac8c379428c7037a416959a#sendme -- receive <ticket>
```

```bash
tar xf build.tar && open build/HelloSwiftUI.app
```

That `nixpkgs` rev gives sendme 0.36.0, the version caos' tools have today;
both tools print theirs, and the two ends must agree.

The binary is ad-hoc signed by the linker, which is enough to run it on your
own Mac. Files written by sendme are not quarantined, so Gatekeeper does not
step in.
