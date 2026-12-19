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
  up to 12s (on a background thread, so the UI stays responsive), exit 0 (which
  `KeepAlive { SuccessfulExit: false }` does not respawn).
- If the daemon exits on its own it is respawned with exponential backoff
  (`RestartPolicy`, 1s doubling to 30s; a run of 60s+ resets the streak). After 8
  quick crashes in a row the app exits non-zero so launchd's `KeepAlive` restarts
  it.
- Battery auto-pause is sent over the control socket only and tracked by an
  `auto-paused.marker` file, never by `settings.json`, so a crash or reboot while
  auto-paused neither loses ownership (we still resume on AC) nor turns it into
  a manual pause.
- It polls `control.sock` (`snapshot`, `set_pause`, `cancel_slot`,
  `clear_cache`) once a second. Fleet topology stays read-only (it lives in the
  LaunchAgent plist); user toggles persist in `settings.json` (mode 0600).

## Packaging

`scripts/install-macos-runner-app.sh` runs `swift build -c release` here, installs
the result as `CAOS Runner.app/Contents/MacOS/CAOSRunner`, puts the Rust `runnerd`
at `Contents/Helpers/caos-runnerd`, compiles `AppIcon.icns` with `iconutil`, signs
every helper and then the bundle inside-out, and writes the LaunchAgent plist
(`ProgramArguments` = the app only, `KeepAlive = {SuccessfulExit: false}`,
existing `RunAtLoad` preserved on redeploy).

## Development overrides

`CAOS_RUNNERD_PATH` points the app at a `caos-runnerd` outside the bundle
(`Contents/Helpers/`) for `swift run` checkouts and tests.

## Not in this package yet

- The `runnerd` side of `control.sock`, `CAOS_MACOS_PARENT_FD` and `runnerd.lock`
  (Phase 1). Until it lands the app shows "Control socket not available" and an
  empty Activity tab, and `runnerd --backend=macos` keeps working standalone.
