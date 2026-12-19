# CAOS Runner (macOS menu bar app)

Native SwiftUI + AppKit menu bar app that supervises `caos-runnerd` and gives
it an Activity Monitor and Settings UI. Design:
[`design/macos-runner-ui.md`](../../design/macos-runner-ui.md) (Phase 3).

Standalone SwiftPM package (macOS 13+, no third-party dependencies). It does
not touch `rust/Cargo.toml` / `rust/Cargo.lock`.

| target | what |
|---|---|
| `CAOSRunnerCore` | Pure, unit-tested logic: `SoftmaxDesignTokens`, `RunnerSettings` + `SettingsStore`, snapshot models, `ControlClient` (`control.sock`), `AppLock`, `LaunchPlan`, `LaunchAgentPlist`, `DaemonEnvironment`, permissions model, presentation helpers. |
| `CAOSRunnerApp` | The `CAOSRunner` executable: `AppDelegate` (launch policy, quit/relaunch), `RunnerSupervisor` (child daemon, stdin parent-death pipe, signal forwarding, `launchctl`), `PermissionsMonitor`, `StatusBarMenu` (`NSStatusItem` + `NSMenu`), and the Activity / Profiles / Permissions / General / Connection tabs. |
| `CAOSRunnerTests` | XCTests for `CAOSRunnerCore`, including a real Unix-socket round trip and real `flock` contention. |

```sh
cd apps/macos-runner
swift test                 # unit tests
swift build -c release     # produces .build/release/CAOSRunner
```

## How it runs

- `CAOSRunner` probes `~/Library/Application Support/caos-runnerd/app.lock`
  with a non-blocking `flock`. If another instance holds it, it posts the
  `com.softmax.caos.runner.activate` distributed notification and exits 0. If
  it was launched directly (no `CAOS_HOST_PROFILES`) while the LaunchAgent is
  loaded, it releases the lock, runs `launchctl kickstart`, and exits 0 so
  launchd owns the canonical process.
- It spawns `Contents/Helpers/caos-runnerd --backend=macos` with the read end
  of a pipe as the child's **stdin** and `CAOS_MACOS_PARENT_FD=0`, so if the app
  dies the daemon sees EOF and shuts down (no orphans).
- SIGTERM / SIGINT run the same graceful path as Quit: SIGTERM the daemon, wait
  up to 12s, exit 0 (which `KeepAlive { SuccessfulExit: false }` does not
  respawn).
- It polls `control.sock` (`snapshot`, `set_pause`, `cancel_slot`,
  `clear_cache`) once a second. Fleet topology stays read-only (it lives in the
  LaunchAgent plist); user toggles persist in `settings.json` (mode 0600).

## Development overrides

`CAOS_RUNNERD_PATH` points the app at a `caos-runnerd` outside the bundle
(`Contents/Helpers/`) for `swift run` checkouts and tests.

## Not in this package yet

- `scripts/install-macos-runner-app.sh` bundling/signing (Phase 4).
- The `runnerd` side of `control.sock`, `CAOS_MACOS_PARENT_FD` and `runnerd.lock`
  (Phase 1). Until it lands the app shows "Control socket not available" and an
  empty Activity tab, and `runnerd --backend=macos` keeps working standalone.
