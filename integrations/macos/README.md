# Native macOS CAOS Runner (`CAOS Runner.app`)

Signed Apple Silicon `.app` bundle (`~/Applications/CAOS Runner.app`,
`CFBundleIdentifier = com.softmax.caos.runner.macos`) and LaunchAgent installer
for running `CAOSRunner` (which supervises `caos-runnerd --backend=macos`) directly inside the logged-in user's
`Aqua` GUI session — without an intermediate `/bin/bash` wrapper — so macOS TCC
(`Accessibility`, `Automation`, `Screen Recording`) permanently remembers grants
across rebuilds via Apple's Developer ID designated requirement.

## Identifier Prefix Rule (`com.softmax.caos.*`)

All Apple bundle identifiers, codesign identifiers, Keychain service names,
OSLog subsystems, and `launchd` LaunchAgent labels for CAOS runners and helpers
must use the `com.softmax.caos.*` reverse-DNS prefix (e.g.
`com.softmax.caos.runner.macos`, `com.softmax.caos.runner.ios`,
`com.softmax.caos.runnerd`) — **never** `com.athena.*`.

`scripts/install-macos-runner-app.sh` is the single source of truth for
generating `~/Library/LaunchAgents/com.softmax.caos.runnerd.plist` locally or on
a remote Mac over SSH (`--remote <ssh-host>`), and automatically removes the
legacy `com.athena.caos-runnerd` LaunchAgent.

## Reaching the server (no tunnel LaunchAgent)

There is **no separate tunnel process**: neither `com.softmax.caos.tunnel` nor the
legacy `com.athena.caos-tunnel` is installed, and the installer stops and deletes
both if it finds them. `CAOSRunner` reaches the server itself:

- `--server-url http://host:port` — plain HTTP(S), used as is.
- `--server-url caos://<ticket>` — an iroh ticket from a server started with
  `CAOS_STACK_RUNNER_TICKETS=yes` (its `server` endpoint is `--runner-only`, so
  the ticket cannot reach `/mcp` or `/secrets/push`). `CAOSRunner` starts a
  loopback bridge in-process and hands workers `http://127.0.0.1:<port>`; the
  runner token is added to bridged requests as `Authorization: Bearer`.
- `--server-url-file <path>` (`CAOS_SERVER_URL_FILE`) — the URL, or ticket, is the
  first line of that file, and `CAOSRunner` waits up to 60s for it to appear. It
  wins over `--server-url`.

`caos-iroh listen <caos://ticket> --url-file <path>` does the same bridging as a
standalone process, for a program that is not `CAOSRunner`.

## Profiles

- **Mac Mini (`--role mini`):**
  `host://darwin-arm64/xcode=6,host://darwin-arm64/gui=1:preserve_home`
  (6 unified warm-cached Xcode/Simulator/SwiftPM slots + 1 serialized Aqua GUI slot)
- **MacBook Pro (`--role macbook`):**
  `host://darwin-arm64/iphone-paired=1:preserve_home,host://darwin-arm64/macbook=1:preserve_home`
  with per-profile HMAC-SHA256 + single-use replay protection
  (`CAOS_MACOS_HMAC_KEY_FILE_MACBOOK`, `CAOS_MACOS_HMAC_KEY_FILE_IPHONE_PAIRED`,
  `CAOS_MACOS_WORKER1_OID_IPHONE_PAIRED`) and
  `CAOS_MACOS_PREFLIGHT_CMD_IPHONE_PAIRED` gating paired-device polls (wired USB
  or established CoreDevice `connected` tunnel, with 15s failed-preflight backoff).

## Bundle Contents & Helpers

- `Contents/MacOS/CAOSRunner` (SwiftUI + AppKit menu bar app from `apps/macos-runner`;
  the LaunchAgent's only program, supervises `caos-runnerd`)
- `Contents/Helpers/caos-runnerd` (`runnerd --backend=macos`, spawned by `CAOSRunner`,
  reads `0600` `CAOS_RUNNER_TOKEN_FILE`, `com.softmax.caos.runner.macos.caos-runnerd`)
- `Contents/Resources/AppIcon.icns` (compiled with `iconutil` at install time)
- `Contents/Helpers/caos` (`caos runner`, `com.softmax.caos.runner.macos.caos`)
- `Contents/Helpers/caos-worker-runner` (`worker-runner`, `com.softmax.caos.runner.macos.caos-worker-runner`)
- `Contents/Helpers/caos-ax` (native Swift Accessibility & browser helper CLI,
  `com.softmax.caos.runner.macos.caos-ax` — automatically first on child `PATH`)

## Installation

```sh
# Build & sign once on MacBook Pro and deploy remotely to Mac Mini:
./scripts/install-macos-runner-app.sh --role mini --remote mini

# Or install locally on MacBook Pro (preserves existing worker1 OID & iPhone UDID):
./scripts/install-macos-runner-app.sh --role macbook
```

Grant **Accessibility**, **Automation**, and **Screen Recording** once to
**`CAOS Runner`** in System Settings -> Privacy & Security (`caos-ax status --prompt`
surfaces the native Accessibility prompt).
