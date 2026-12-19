# CAOS Runner.app release gate (MacBook Pro + Mac Mini)

Terminal gate for [design/macos-runner-ui.md](macos-runner-ui.md) Phase 4. It needs
the real machines and a person at the console, so it is a checklist rather than a
CI job. Record the result of each step in the PR that runs it.

## Preconditions (found by the 2026-12-19 pre-flight on `daveey-mini-1`)

- The Mini runs the **pre-Phase-4** bundle: no `Contents/Helpers/caos-runnerd`, and
  the LaunchAgent still passes `--backend=macos`. Deploying replaces the runner
  that executes CAOS jobs, so **never run the installer from a job running on the
  machine being deployed** (the job dies at `launchctl bootout`). Run it from an
  interactive shell, or from a job on a different host.
- Screen Recording is **not granted** on the Mini (`caos-ax status` reports
  `screen_capture_trusted:false`). Granting it needs a person at the console, then
  `Relaunch CAOS Runner`.
- `--remote mini` needs an ssh alias `mini`. None exists today; use the tailnet name
  (`daveey-mini-1`) or add the alias.
- `--role macbook` needs `macbook-hmac-key` and `iphone-paired-hmac-key`
  (0600, >= 32 bytes) in `~/Library/Application Support/caos-runnerd/` on the
  MacBook, plus `--iphone-paired-worker1-oid <40-hex>`.
- Signing uses the `Developer ID Application` identity from the login keychain;
  without it the script falls back to ad-hoc signing, which loses TCC grants on
  every rebuild. Confirm with `security find-identity -v -p codesigning`.

## Pre-flight (safe, no deploy)

```sh
cd apps/macos-runner && swift build -c release --product CAOSRunner && swift test
bash -n scripts/install-macos-runner-app.sh
swiftc -O tools/macos-ax/caos-ax.swift -o /tmp/caos-ax
```

## Deploy

```sh
# MacBook Pro, from a shell on the MacBook
scripts/install-macos-runner-app.sh --role macbook --iphone-paired-worker1-oid <oid>
# Mac Mini, from the MacBook (or from an interactive shell on the Mini, without --remote)
scripts/install-macos-runner-app.sh --role mini --remote <ssh-host-of-mini>
```

## Verification, per machine

| # | Check | How | Pass when |
|---|---|---|---|
| 1 | Signed bundle | `codesign --verify --deep --strict -vv "$HOME/Applications/CAOS Runner.app"`; `codesign -dv` | Identifier `com.softmax.caos.runner.macos`, Developer ID authority, all four helpers present |
| 2 | Daemon wiring | `launchctl print gui/$(id -u)/com.softmax.caos.runnerd` | program is `.../MacOS/CAOSRunner`, no `--backend=macos`, `KeepAlive.SuccessfulExit=false`; `pgrep -fl caos-runnerd` shows it as a child of `CAOSRunner` |
| 3 | Menu bar icon | `caos-ax tree` / screenshot of the menu bar | `CAOSRunnerStatus` item visible; menu shows status header, profile rows, Activity Monitor, Pause, Settings, Quit |
| 4 | Activity Monitor live IPC | open Activity Monitor (cmd-1) while a job runs | active slot appears with elapsed time and leaf command; completes into Recent Runs |
| 5 | Pause / Resume | Pause Accepting Jobs (cmd-P), submit a job, Resume | no job lands while paused; resumes immediately; state survives restart via `settings.json` |
| 6 | Permissions | Permissions tab | Accessibility and Screen Recording show Granted (`2 of 2`); after granting, `Relaunch CAOS Runner` restarts the daemon |
| 7 | `caos-ax screenshot` | `caos-ax screenshot --out /tmp/s.png` from a `gui`/`macbook` job | `{"ok":true}` and a non-empty PNG; with `allow_screen_capture=false` it returns `screen_capture_disabled_by_runner_settings` |
| 8 | Clean Quit | cmd-Q (drain & quit if jobs run) | `CAOSRunner` and `caos-runnerd` both gone within 15s; launchd does **not** respawn it (`SuccessfulExit=false`) |
| 9 | Spotlight relaunch | Spotlight -> "CAOS Runner" | launchd kickstarts the canonical process (full env); exactly one `CAOSRunner` and one `caos-runnerd`; a second launch only activates the existing window |
| 10 | Dark / light parity | General -> Theme: Light, Dark, System; flip the system appearance | every tab matches the Softmax tokens in both modes; no unreadable contrast; text scale Standard/Large/Largest reflows |

## Rollback

The installer keeps nothing of the previous bundle after a successful deploy
(`CAOS Runner.app.prev` is removed). To roll back, re-run the installer from the
previous `main` commit.

## Results

| Date | Machine | Checks passed | Notes |
|---|---|---|---|
| 2026-12-19 | `daveey-mini-1` (pre-flight only) | build, `swift test` (77/77), `caos-ax` build, `bash -n` | Not deployed: running from a job on the Mini; no Screen Recording grant; no `mini` ssh alias. MacBook Pro not reachable (not on the tailnet from this runner). |
