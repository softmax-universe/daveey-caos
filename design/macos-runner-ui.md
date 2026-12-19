# CAOS Runner for macOS — Native Menu Bar App, Activity Monitor & Settings UI Plan

## 1. User Requirements & Non-Negotiable Constraints

1. **Menu Bar App with Quit & Open**: `CAOS Runner.app` (`LSUIElement = true`) lives in the macOS menu bar with a dynamic status icon, quick status summary, **Activity Monitor…**, **Settings… (`⌘,`)**, Pause/Resume, and a clean **Quit CAOS Runner (`⌘Q`)** that genuinely stops the runner (does not get immediately respawned by `launchd`).
2. **Activity Monitor**: Pickable from the menu bar to inspect what is actively running right now (per-profile slots, live job metadata, elapsed time, child process command, stop/cancel control) plus recent completed job history and log tails.
3. **Settings & Capability Controls (Softmax.app Parity)**: Visual language, layout, typography, colors, grouped forms, and permission-management ergonomics modeled directly on `Softmax.app` (`softmax-universe/coglet` `apps/softmax-mac`, `SoftmaxDesignTokens`, `Menu.swift`, `Windows.swift`, `PermissionsSettings.swift`) and sibling `daveey-caos-runner-ios`:
   - **Screen Recording** capability added alongside **Accessibility**, **Automation (AppleEvents)**, and **Full Disk Access** (optional), plus **Developer Tools** readiness.
   - Clear separation between **macOS TCC Permissions** (read-only live OS status + one-click `Enable…` / `Grant Missing Permissions` / `Relaunch CAOS Runner`) and **Runner Controls / Profile & Capability Opt-Ins** (pausing/resuming profiles and toggling `caos-ax` actions).
4. **Identifier & Repo Invariants**:
   - All Apple reverse-DNS identifiers use `com.softmax.caos.*` (`com.softmax.caos.runner.macos`, `com.softmax.caos.runnerd`) — **never** `com.athena.*`.
   - Target repository: `softmax-universe/daveey-caos` (`/Users/daveey/code/daveey-caos`, `origin/main @ da5d445c`) — never `caos-prime`.
   - Zero `rust/Cargo.toml` / `rust/Cargo.lock` changes (preserves `cargo build --locked` and Crane's Nix `cargoArtifacts` cache).
   - `runnerd --backend=macos` must continue to work standalone from CLI/tests without requiring the SwiftUI app.

---

## 2. Architecture: Single Signed App Bundle + Supervised `caos-runnerd`

### 2.1 Process & TCC Ownership Model

macOS TCC (Accessibility, Screen Recording, Automation/AppleEvents, Full Disk Access) binds grants to the **responsible app bundle** (`CFBundleIdentifier = com.softmax.caos.runner.macos`).

Currently on `origin/main`, `CAOS Runner.app/Contents/MacOS/CAOSRunner` is the raw Rust `runnerd` binary. To add a native macOS UI without splitting TCC identity or adding Objective-C/Swift FFI into Rust:

```
~/Applications/CAOS Runner.app   (CFBundleIdentifier: com.softmax.caos.runner.macos)
├── Contents/Info.plist          (LSUIElement=true, CFBundleIconFile=AppIcon, NSAppleEventsUsageDescription)
├── Contents/MacOS/
│   └── CAOSRunner               (Signed SwiftUI + AppKit Menu Bar App)
├── Contents/Helpers/
│   ├── caos-runnerd             (Signed Rust `runnerd` binary, spawned as child of CAOSRunner)
│   ├── caos                     (Signed Rust `caos` CLI)
│   ├── caos-worker-runner       (Signed Rust `worker-runner`)
│   └── caos-ax                  (Signed Swift AX + Screen Recording helper)
└── Contents/Resources/
    └── AppIcon.icns             (Compiled via `iconutil` in install-macos-runner-app.sh; menu bar uses SF Symbols / bundled template PDFs)
```

- **Responsible-Process Inheritance**: `CAOSRunner` (SwiftUI/AppKit) runs in the `Aqua` GUI session (`gui/<uid>`) and spawns `Contents/Helpers/caos-runnerd --backend=macos` directly as its child process. Every `caos-runnerd` worker job (`caos-ax`, `/usr/sbin/screencapture`, `osascript`, `xcodebuild`) inherits `CAOS Runner.app`'s TCC grants automatically.
- **Sibling Helper Resolution**: Because `caos-runnerd`, `caos`, and `caos-worker-runner` all live together inside `Contents/Helpers/`, `macos.rs`'s existing `current_exe().parent()` sibling lookup finds `caos` and `caos-worker-runner` cleanly.
- **Inside-Out Signing**: `scripts/install-macos-runner-app.sh` signs `caos-runnerd`, `caos`, `caos-worker-runner`, and `caos-ax` (`com.softmax.caos.runner.macos.<helper>`) before signing `CAOS Runner.app`.
- **Zero `Cargo.lock` Churn**: The Rust side uses only existing stdlib + `serde_json` + raw `extern "C"` syscalls (`flock` alongside existing `pipe`/`fcntl`/`sigaction` in `macos.rs:1417-1428`, no `libc` crate). The SwiftUI app lives in `apps/macos-runner/` as a standalone SwiftPM package (`Package.swift`, macOS 13+) compiled via `swift build -c release` during `scripts/install-macos-runner-app.sh`.

### 2.2 Ironclad Process Lifecycle, `launchd` Ownership & Clean `Quit`

1. **Single Canonical Launcher (`launchd`) & Direct-Launch Forwarding**:
   - `scripts/install-macos-runner-app.sh` sets `ProgramArguments` to `[f"{app_dest}/Contents/MacOS/CAOSRunner"]` (removing `--backend=macos`, which `CAOSRunner` passes to `Contents/Helpers/caos-runnerd`) and changes `KeepAlive` to:
     ```xml
     <key>KeepAlive</key>
     <dict>
       <key>SuccessfulExit</key>
       <false/>
     </dict>
     ```
   - **Single-instance & Spotlight/Finder launch (deadlock-free)**: `CAOSRunner` probes `~/Library/Application Support/caos-runnerd/app.lock` with non-blocking `flock(LOCK_EX | LOCK_NB)`:
     - If another `CAOSRunner` already holds `app.lock`, the new instance posts `DistributedNotificationCenter` notification `com.softmax.caos.runner.activate` (bringing the running app's main window to front) and exits `0`.
     - If `app.lock` was acquired AND `CAOSRunner` was launched directly (e.g. Finder/Spotlight/`open` after `Quit`) without `CAOS_HOST_PROFILES` in its inherited env, AND `launchctl print gui/<uid>/com.softmax.caos.runnerd` succeeds: it **unlocks and closes `app.lock` first**, then invokes `launchctl kickstart gui/<uid>/com.softmax.caos.runnerd` (so `launchd` owns the canonical process, supplies full `EnvironmentVariables`, and `launchctl bootout` on redeploy always stops it cleanly), and exits `0`.
     - Only if the LaunchAgent is not loaded (e.g. local dev run) does it retain `app.lock` and fall back to loading base `EnvironmentVariables` from `~/Library/LaunchAgents/com.softmax.caos.runnerd.plist`.
2. **Zero Orphan `caos-runnerd` Guarantee (3-Layer Defense)**:
   - **Signal Forwarding in `CAOSRunner`**: At startup, `CAOSRunner` calls `signal(SIGTERM, SIG_IGN)` / `signal(SIGINT, SIG_IGN)` and installs `DispatchSource.makeSignalSource` handlers that run the exact same graceful shutdown path as **Quit (`⌘Q`)**: send `SIGTERM` to `caos-runnerd`, wait up to `12s` (within `launchd`'s `ExitTimeOut: 15`) for active slots to drain/requeue, then exit `0`. This guarantees every `launchctl bootout` deploy drains cleanly.
   - **Parent-Death Pipe via `stdin` (`CAOS_MACOS_PARENT_FD=0`)**: Because macOS `Foundation.Process` uses `POSIX_SPAWN_CLOEXEC_DEFAULT` (which closes arbitrary FDs > 2), `CAOSRunner` creates a `Pipe()`, attaches its read end to `process.standardInput`, keeps the write end open in `CAOSRunner`, and sets `CAOS_MACOS_PARENT_FD=0` in `caos-runnerd`'s environment (`caos-runnerd` never reads `stdin`). Inside `macos.rs`, `caos-runnerd` immediately sets `FD_CLOEXEC` on FD `0` (so worker children never inherit it) and spawns a lightweight watcher thread blocking on `read(0)`. If `CAOSRunner` crashes or is `SIGKILL`ed, the kernel closes the write end, `read(0)` returns `0` (EOF), and `caos-runnerd` sets `SHUTTING_DOWN = true` and writes to `WAKE_WRITE_FD` (`macos.rs:1430-1443`) to kill/requeue and exit immediately.
   - **Unconditional Daemon Lockfile (`runnerd.lock`)**: `macos.rs` unconditionally acquires an exclusive non-blocking `flock` on `<cache_root>/../runnerd.lock` (derived from canonicalized `cache_root`, e.g. `~/Library/Caches/caos-runnerd/runnerd.lock`) before binding `control.sock` or polling — preventing duplicate daemons on shared `slot-*` caches even if someone runs standalone `runnerd --backend=macos` while `CAOS Runner.app` is running.
3. **Clean `Quit`, `Relaunch`, and `Launch at Login`**:
   - **Quit (`⌘Q`)**: Drains `caos-runnerd` (`SIGTERM`, up to `12s`) and exits `0`. Because `KeepAlive` is `{ SuccessfulExit: false }`, `CAOSRunner` stays quit until reopened. Crashes (non-zero exit) auto-restart after `ThrottleInterval: 5`.
   - **Relaunch after TCC grant**: Drains `caos-runnerd` cleanly and releases `app.lock`. If `gui/<uid>/com.softmax.caos.runnerd` is loaded in `launchd`, invokes `launchctl kickstart -k gui/<uid>/com.softmax.caos.runnerd` directly (synchronous Mach IPC to `launchd` — no sleeping shell child that `launchd` would `SIGKILL` on exit, and bypasses `ThrottleInterval: 5`). Only when the LaunchAgent is not loaded (standalone dev run) does it launch `open -n -a "$HOME/Applications/CAOS Runner.app"` and exit `0`.
   - **Launch at Login toggle**: Only reads/writes `RunAtLoad` in `~/Library/LaunchAgents/com.softmax.caos.runnerd.plist` (never calls `launchctl disable`, which would break future `launchctl bootstrap` redeploys). `install-macos-runner-app.sh` preserves the existing `RunAtLoad` boolean from `plist_path` on redeploy (same pattern as `CAOS_MACOS_PREFLIGHT_CMD_GUI` at `install-macos-runner-app.sh:274`).

### 2.3 Single Source of Truth for Configuration

- **Fleet Topology (`install-macos-runner-app.sh` → `com.softmax.caos.runnerd.plist`)**: Declaratively owns `CAOS_HOST_PROFILES` (profiles, slot counts, `preserve_home`), `CAOS_SERVER_URL`, `CAOS_RUNNER_TOKEN_FILE`, HMAC key paths, preflight commands, and `CAOS_MACOS_JOB_TIMEOUT_SECS`. Displayed **read-only** in the UI (no parallel mutable topology store, no `"Apply & Restart Daemon"` drift).
- **User Preferences & Runtime Toggles (`~/Library/Application Support/caos-runnerd/settings.json`, `0600`)**: Stores only user-owned toggles that never conflict with fleet deploys:
  - `paused_profiles: [String]` and `global_paused: Bool`
  - `allow_screen_capture: Bool` (default `true`) and `allow_ax_actions: Bool` (default `true`)
  - `keep_awake_while_running: Bool` (default `true`, uses `IOPMAssertion` `PreventUserIdleSystemSleep` while `active_slots.count > 0`)
  - `auto_pause_on_battery: Bool` (default `false`, MacBook only)
  - `show_slot_count_in_menubar: Bool` (default `true`)
  - `appearance: "System" | "Light" | "Dark"`, `text_scale: 1.0 | 1.3 | 1.6`

### 2.4 Local Control & Telemetry IPC (`control.sock`)

`CAOSRunner` passes `CAOS_MACOS_CONTROL_SOCKET=~/Library/Application Support/caos-runnerd/control.sock` and `CAOS_MACOS_PAUSED_PROFILES=<comma-separated>` (and `CAOS_MACOS_START_PAUSED=1` if `global_paused`) to its child `caos-runnerd`. Passing initial pause state at spawn eliminates any startup race before the socket connects while keeping `CAOS_HOST_PROFILES` non-empty.

- **Security**: Bound inside `~/Library/Application Support/caos-runnerd/` (`0700`) with `chmod 0600` after acquiring `<cache_root>/../runnerd.lock`.
- **Wire Protocol**: Newline-delimited JSON request/response over Unix domain socket (`std::os::unix::net`, zero new Cargo dependencies).
- **Commands**:
  1. `{"cmd": "snapshot"}` → Returns JSON:
     - `pid`, `started_at_unix`, `server_url`, `server_connected`, `last_poll_error`, `global_paused`, `draining`
     - `profiles[]`: `{ name, configured_slots, paused, preserve_home, hmac_required, preflight_state ("ok"|"failing"|"none"), preflight_last_checked_unix, preflight_summary }`
     - `active_slots[]`: `{ slot_id, profile, arg_tree, nonce, worker_pgid, started_at_unix, phase ("auth"|"fetch"|"running"|"uploading"), cancel_requested }`
     - `recent_runs[]` (in-memory ring buffer, last `100` jobs): `{ slot_id, profile, arg_tree, nonce, started_at_unix, duration_ms, exit_code, outcome ("ok"|"failed"|"timed_out"|"cancelled"|"auth_rejected"), log_tail }`
     - `storage`: `{ cache_bytes, free_disk_bytes, evict_threshold_bytes, purge_threshold_bytes }`
  2. `{"cmd": "set_pause", "profile": null | "<name>", "paused": true | false}` →
     - Updates pause state under `registry.state` and notifies the pause `Condvar` (so resume is instantaneous).
     - `slot_loop` checks `is_paused(&profile.name)` before `poll_profile()` (parking on the `Condvar` while paused).
     - **Zero 60s long-poll leak without killing slot threads**: `register_or_requeue()` returns a 3-state enum `RegisterOutcome::{ Registered, RequeueShutdown, RequeuePaused }`. Both requeue variants call `post_requeue()` + `finish_early_requeue()`, but `RequeuePaused` returns `true` from `execute_job()` (so `slot_loop` continues and parks on the pause `Condvar`, preserving full slot capacity on resume) while only `RequeueShutdown` returns `false` (exiting `slot_loop`).
  3. `{"cmd": "cancel_slot", "slot_id": <u32>}` →
     - Only sets `slot.cancel_requested = true` under `registry.state` (and sends non-blocking `SIGTERM` to `pgid` if already spawned; never sleeps on the IPC thread).
     - `execute_job()` / `spawn_and_wait_child()` checks `cancel_requested` pre-spawn (cancelling during `auth`/`fetch`), post-`set_pgid`, and inside its existing 100ms wait loop (`macos.rs:2287-2301`), escalating `SIGTERM` → `SIGKILL` after `2s`.
     - **Clean server settlement**: On both pre-spawn and post-spawn `cancel_slot` exits, `execute_job()` calls `post_macos_failure(config, job, "cancelled by user", &masked)` (never `post_requeue`, which would re-dispatch the cancelled job, and never silently dropping the `Phase::Inflight` nonce), records `"cancelled"` in `recent_runs`, and then calls `registry.remove_slot(slot_id)`.
  4. `{"cmd": "clear_cache"}` → Acquires `cache_gc_lock` (preserving strict lock order `cache_gc_lock -> state` in `macos.rs:1680`) and purges idle slot caches safely.
- **Live Process Detail (Swift-side)**: Only while the Activity Monitor window is visible, `CAOSRunner` enriches active slots (`worker_pgid > 1`) every `1s` via `ps -o pid=,pcpu=,rss=,command= -g <pgid>` to show the live leaf command (e.g. `xcodebuild test`, `swift test`, `caos-ax`) and CPU/RSS.

---

## 3. Capabilities & Screen Recording (`caos-ax` + TCC)

### 3.1 Screen Recording Addition (`tools/macos-ax/caos-ax.swift`)

- Add `caos-ax screenshot --out <path.png> [--display <id> | --window-id <wid> | --app <bundle-id>] [--prompt]`:
  - Checks `settings.json` (`allow_screen_capture`, read via `getpwuid(getuid())->pw_dir`, never `$HOME` or env vars). If `false`, exits with `{"ok":false,"error":"screen_capture_disabled_by_runner_settings"}`.
  - Checks `CGPreflightScreenCaptureAccess()`. If `false`: with `--prompt`, calls `CGRequestScreenCaptureAccess()`; returns `{"ok":false,"error":"screen_recording_permission_required"}`.
  - Target resolution:
    - `--app <bundle-id>` resolves to `kCGWindowNumber` via existing `CGWindowListCopyWindowInfo` helper (`caos-ax.swift:323-346`) → `/usr/sbin/screencapture -x -l <window_id> <out>`.
    - `--display <cg_display_id>` resolves against `CGGetActiveDisplayList` (matching the `CGDirectDisplayID` values returned by `caos-ax status` in `activeScreensJSON()`) to its `CGDisplayBounds` rectangle → `/usr/sbin/screencapture -x -R <x>,<y>,<w>,<h> <out>` (avoiding any mismatch with `-D`'s 1-based display index).
    - Default (no target) → `/usr/sbin/screencapture -x <out>`.
  - Works natively across macOS 13–27 without deprecated `CGWindowListCreateImage` (compile error on macOS 15+ SDK) or extra `ScreenCaptureKit` framework boilerplate, and inherits `CAOS Runner.app`'s TCC Screen Recording grant.
- Policy gate for `caos-ax` mutating actions: `press`, `move-window`, and `open-url` check `allow_ax_actions` in `settings.json` (read via `getpwuid(getuid())->pw_dir`, defaulting to `true` when `settings.json` is absent so standalone CLI usage is unaffected). Read-only `status`, `windows`, and `tree` remain available whenever Accessibility is granted.

### 3.2 macOS Capabilities & Permissions Matrix

| Capability | macOS TCC Check / Prompt | Counts in Core Summary? | Required For |
|---|---|---|---|
| **Accessibility** | `AXIsProcessTrusted()` / `AXIsProcessTrustedWithOptions` + `Privacy_Accessibility` | **Yes** (1 of 2) | `caos-ax` tree inspection, `press`, `move-window`, `open-url` (`gui`, `macbook`) |
| **Screen Recording** | `CGPreflightScreenCaptureAccess()` / `CGRequestScreenCaptureAccess()` + `Privacy_ScreenCapture` | **Yes** (2 of 2) | `caos-ax screenshot`, `/usr/sbin/screencapture`, visual QA (`gui`, `macbook`) |
| **Automation (AppleEvents)** | No global preflight API; shows `Per-app · System Settings` + opens `Privacy_Automation` | No (informational) | `osascript` driving Chrome, Safari, Simulator, Xcode, System Events |
| **Full Disk Access** *(Optional)* | Non-prompting `access("~/Library/Application Support/com.apple.TCC/TCC.db", R_OK)` + `Privacy_AllFiles` | No (optional) | Optional `macbook`/`gui` jobs reading TCC-protected app data |
| **Developer Tools** *(Readiness)* | Checks `xcodebuild -version` + `xcrun devicectl --version` | No (readiness row) | `xcode`, `iphone-paired` builds & iPhone deployment |

> **Security Boundary Honesty**: The Permissions tab explicitly notes that macOS TCC grants apply at the `CAOS Runner.app` bundle level. The `caos-ax` capability switches gate `caos-ax` directly, while arbitrary shell commands on `preserve_home` profiles inherit bundle TCC grants; **pausing a profile (`gui` / `macbook`)** is the hard gate that stops interactive jobs from landing on the Mac.

---

## 4. UI Design (Softmax.app Visual Language)

### 4.1 Design System Tokens (Parity with `coglet/apps/softmax-mac`)

Mirror `SoftmaxDesignTokens` so `CAOS Runner` and `Softmax` share one cohesive first-party macOS visual language:

- **Dark Mode**: Background `#11131C`, Card Surface `#1A1D2B`, Border `#424862` (`1px`, `2px` in Increased Contrast), Ink `#F0F1FA`, Muted `#B6BDD5`, Accent `#B5A4FF`, Danger `#FFA4AC`.
- **Light Mode**: Background `#F7F8FC`, Card Surface `#FFFFFF`, Border `#D3D7E5`, Ink `#191C2B`, Muted `#535B73`, Accent `#4F46E5`, Danger `#A12C35`.
- **Geometry & Typography**: SF Pro (`14pt` body, `11pt` caption, `20pt` title, `monospaced` for SHAs, PIDs, durations, URLs), `10pt` grouped card radius, `6pt` control radius, `180pt` left sidebar with `Filter /` search and `Keyboard shortcuts ?` footer, `.formStyle(.grouped)`, `System / Light / Dark` theme + `Standard / Large / Largest` text scale.

### 4.2 Menu Bar Icon & Dropdown (`NSMenu`)

- **Status Item** (`NSStatusItem`, `autosaveName = "CAOSRunnerStatus"`): Monochrome template icon with dynamic state indicator:
  - **Idle / Ready**: standard template icon
  - **Running (`N > 0`)**: active template glyph + optional compact slot counter (`2/7`, configurable in General)
  - **Paused**: pause-badged glyph
  - **Disconnected / Error / Core Permission Missing**: warning badge (only triggered by missing Accessibility or Screen Recording when `gui`/`macbook` profiles are configured and unpaused)
- **Menu Layout** (following `SoftmaxStatusMenu` in `Menu.swift`):
  ```
  ● Running · 2 of 7 slots active            (disabled status header)
  [!] Permissions Needed…                    (shown only when Accessibility or Screen Recording is missing for enabled GUI profiles)
  ─────────────────────────────────────────
  xcode          2 / 6 running               (disabled compact profile summary rows)
  gui            idle
  macbook        idle
  iphone-paired  unplugged
  ─────────────────────────────────────────
  Activity Monitor…                      ⌘1
  Pause Accepting Jobs                   ⌘P  (toggles to "Resume Accepting Jobs")
  ─────────────────────────────────────────
  Settings…                              ⌘,
  Open Logs Folder
  About CAOS Runner
  ─────────────────────────────────────────
  Quit CAOS Runner                       ⌘Q
  ```
  - If jobs are actively running when the user clicks **Quit CAOS Runner**, show a concise confirmation alert: **"N jobs are currently running"** with **`Drain & Quit`** (graceful requeue/drain up to 12s) and **`Cancel`**.

### 4.3 Main Window Layout (Single Sidebar Window, `minWidth: 780, minHeight: 560`)

```
┌──────────────────┬─────────────────────────────────────────────────────────────┐
│ [Filter       /] │  Activity Monitor                       [Pause All] [↻]     │
│                  ├─────────────────────────────────────────────────────────────┤
│ ◉ Activity       │  ┌───────────┐ ┌───────────┐ ┌───────────┐ ┌─────────────┐  │
│ ⚙ Profiles       │  │ Connected │ │ 2 / 7     │ │ 42 runs   │ │ 2.2 GB cache│  │
│ 🛡 Permissions • │  │ :19090    │ │ Active    │ │ 0 failed  │ │ 57 GB free  │  │
│ ⊞ General        │  └───────────┘ └───────────┘ └───────────┘ └─────────────┘  │
│ 🌐 Connection    │                                                             │
│                  │  Active Jobs                                                │
│                  │  ┌───────────────────────────────────────────────────────┐  │
│                  │  │ [xcode · slot 0]  xcodebuild test   01:24  420 MB [■] │  │
│                  │  │   arg_tree ef4b7230 · nonce 0759e396                  │  │
│                  │  ├───────────────────────────────────────────────────────┤  │
│                  │  │ [xcode · slot 2]  swift build       00:18  190 MB [■] │  │
│                  │  │   arg_tree 476953ff · nonce b8492bcf                  │  │
│                  │  └───────────────────────────────────────────────────────┘  │
│                  │  Idle Slots: xcode (4), gui (1)                             │
│                  │                                                             │
│                  │  Recent Runs (Session)            [All ▾] [Search SHA…]     │
│                  │  ┌───────────────────────────────────────────────────────┐  │
│                  │  │ ● OK     xcode   ef4b7230   14.2s   2m ago        [›] │  │
│                  │  │ ● OK     gui     6782bb16    1.1s   8m ago        [›] │  │
│                  │  │ ● FAIL   xcode   39f6cb1b   41.8s  12m ago  rc=65 [›] │  │
│                  │  └───────────────────────────────────────────────────────┘  │
│ [Shortcuts    ?] │                                                             │
└──────────────────┴─────────────────────────────────────────────────────────────┘
```

#### Sidebar Tabs

1. **Activity (`⌘1`) — Live Activity Monitor**
   - **KPI Strip**: Connection pill (`Connected` / `Reconnecting`), Active/Total slots, Session run count + failure count, Cache/Free disk.
   - **Active Jobs**: Live per-slot cards showing profile badge, slot ID, live leaf command (`ps -g <pgid>`), elapsed timer (`mm:ss`), RSS memory, short `arg_tree`/`nonce`, and a per-slot **Stop (`■`)** button (triggers `cancel_slot`). Idle slots collapse to a single summary line.
   - **Recent Runs**: Last 100 runs with profile filter, outcome pill (`OK`, `Failed`, `Timed Out`, `Cancelled`, `Auth Rejected`), duration, exit code, and expandable detail drawer showing full `arg_tree`/`nonce`, log tail, and `Copy SHA`.
2. **Profiles & Pools (`⌘2`)**
   - One grouped card per configured profile (`xcode`, `gui`, `macbook`, `iphone-paired`):
     - **Accept Jobs** toggle (live `set_pause` over `control.sock`, persisted in `settings.json`).
     - Read-only configured slot count (`6 slots`), job timeout (`30m`), isolation badge (`Isolated HOME` vs `Preserve HOME`), and auth badge (`HMAC Signed`).
     - Live preflight badge (`Passing`, `Unplugged`, `Failing`) + last check timestamp/summary.
   - **Power & Sleep** section: `Keep Mac awake while jobs are running` (`IOPMAssertion`), `Auto-pause on battery` (shown on MacBook only).
3. **Permissions (`⌘3`)** — Mirroring `Softmax.app`'s `PermissionsSettings.swift`
   - Top summary row: **`X of 2 core permissions granted`** + prominent **`Grant Missing Permissions`** button (when Accessibility or Screen Recording is missing; orange dot on sidebar tab).
   - **macOS Permissions** section:
     - **Accessibility** (`• Granted` / `• Not Granted` + `Enable…`)
     - **Screen Recording** (`• Granted` / `• Not Granted` + `Enable…`)
     - **Automation (AppleEvents)** (`Per-app` + `Open Settings…`)
     - **Full Disk Access** *(Optional)* (`• Granted` / `• Not Granted` + `Open Settings…`)
     - Footer: Relaunch note + **`Already turned it on? Relaunch CAOS Runner`** button.
   - **Capability Controls (`caos-ax`)** section:
     - `Allow desktop screenshots (caos-ax screenshot)` toggle
     - `Allow UI actions (caos-ax press / move-window / open-url)` toggle
     - Security boundary footnote explaining bundle-level TCC inheritance on `preserve_home` profiles.
4. **General (`⌘4`)** — Mirroring `Softmax.app`'s `General` tab
   - **Startup**: `Launch at login` toggle (updates `RunAtLoad` in plist), `Show active slot count in menu bar` toggle.
   - **Appearance**: `Theme` (`System | Light | Dark`), `Text size` (`Standard | Large | Largest`).
   - **Storage**: Cache usage, free disk, automatic eviction thresholds (`15 GB` / `8 GB`), **`Clear Idle Caches`** button, **`Open Logs Folder`** button.
5. **Connection (`⌘5`)**
   - Server URL / Transport (`caos://…` via `CAOS_SERVER_URL_FILE` / Iroh, or `http://…` fallback — never assumes legacy `com.softmax.caos.tunnel`), runner token status (`0600` configured), `caos-runnerd` PID + uptime, control socket status, **`Restart Runner Daemon`** button (drains & respawns child `caos-runnerd` without quitting the UI), **`Copy Diagnostics`** button.

---

## 5. Implementation & Rollout Plan (`softmax-universe/daveey-caos`)

1. **Phase 1 — Rust `runnerd` Control Socket, Pause, Cancel & Parent-Death Safety (`rust/crates/runnerd/src/macos.rs`)** *(implemented; tests in `macos.rs` and `tests/macos_control.rs`)*:
   - Add unconditional `<cache_root>/../runnerd.lock` (`extern "C" fn flock`, zero `Cargo.lock` changes) and `CAOS_MACOS_PARENT_FD=0` (`FD_CLOEXEC` + EOF watcher thread feeding `SHUTTING_DOWN` + `WAKE_WRITE_FD`).
   - Extend `SlotRegistry` with per-slot metadata (`profile`, `arg_tree`, `nonce`, `started_at`, `phase`, `cancel_requested`), per-profile + global pause state (`CAOS_MACOS_PAUSED_PROFILES`, `CAOS_MACOS_START_PAUSED`, `Condvar` wait, and 3-state `RegisterOutcome::{ Registered, RequeueShutdown, RequeuePaused }` so `RequeuePaused` keeps `slot_loop` alive), `preflight_status`, and a 100-entry `recent_runs` ring buffer.
   - Add `CAOS_MACOS_CONTROL_SOCKET` Unix domain socket server (`std::os::unix::net`, `0600`) implementing `snapshot`, `set_pause`, `cancel_slot` (settling server via `post_macos_failure`), and `clear_cache`.
   - Unit + integration tests in `macos.rs` covering parent-death EOF shutdown, `runnerd.lock`, pause + in-flight `RequeuePaused` without losing slot threads, pre-spawn & in-loop `cancel_slot` with `post_macos_failure`, ring buffer cap, and cache clear lock ordering.
2. **Phase 2 — `caos-ax` Screen Recording & `settings.json` Policy Gates (`tools/macos-ax/caos-ax.swift`)** *(implemented)*:
   - Add `caos-ax screenshot --out <path> [--display <cg_display_id> | --window-id <wid> | --app <bundle-id>] [--prompt]` using `CGPreflightScreenCaptureAccess()`, `CGDisplayBounds` (`-R`), and `/usr/sbin/screencapture -x`.
   - Read `~/Library/Application Support/caos-runnerd/settings.json` via `getpwuid(getuid())->pw_dir` to enforce `allow_screen_capture` and `allow_ax_actions` (`press`, `move-window`, `open-url`).
3. **Phase 3 — Native SwiftUI Menu Bar App (`apps/macos-runner/`)** *(implemented; see `apps/macos-runner/README.md`)*:
   - Create SwiftPM package `apps/macos-runner/Package.swift` (targets: `CAOSRunnerCore` with pure unit-testable state/IPC/settings/plist logic, `CAOSRunnerApp` SwiftUI + AppKit executable, `CAOSRunnerTests` XCTests).
   - Implement `DesignTokens`, `RunnerSupervisor` (child `caos-runnerd` + `stdin` parent-death pipe + `SIGTERM`/`SIGINT` `DispatchSource` + `control.sock` client + deadlock-free `app.lock`), `PermissionsMonitor`, `StatusBarMenu`, and the 5 sidebar tabs (`Activity`, `Profiles`, `Permissions`, `General`, `Connection`).
   - Verify with `swift test`.
4. **Phase 4 — Bundle Packaging & Deployment (`scripts/install-macos-runner-app.sh`)**:
   - Compile `apps/macos-runner` (`swift build -c release`) into `Contents/MacOS/CAOSRunner`, install Rust `runnerd` at `Contents/Helpers/caos-runnerd`, compile `AppIcon.icns` via `iconutil`, and sign all helpers (`caos-runnerd`, `caos`, `caos-worker-runner`, `caos-ax`) + app bundle inside-out with `Developer ID Application`.
   - Update `com.softmax.caos.runnerd.plist`: remove `--backend=macos` from `ProgramArguments`, set `KeepAlive: { "SuccessfulExit": false }`, and preserve existing `RunAtLoad` on redeploy.
   - Deploy to **MacBook Pro** (`--role macbook`) and **Mac Mini** (`--role mini --remote mini`); verify menu bar icon, Activity Monitor live tracking, Pause/Resume, Screen Recording + Accessibility grants, clean Quit, and Spotlight relaunch.
