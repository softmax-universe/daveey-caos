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

With a ticket, `CAOS_SERVER_KEY_FILE=<path>` in the installer's environment makes
the runner keep its iroh key there, for a server that lets in only the machines it
knows (`design/iroh-transport.md`, "Known clients"). `caos-iroh id --key-file
<path>` prints the id for the server's list.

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

## TCC / Automation Prompts & Future MDM PPPC Plan

### Why Automation (`kTCCServiceAppleEvents`) still prompts once per target app

Developer ID signing (`com.softmax.caos.runner.macos`, Team ID `Z7589R323Y`) preserves
TCC grants across rebuilds via Apple's designated requirement, so you will **not** be
re-prompted for an app you already approved. However, macOS scopes Automation
(`kTCCServiceAppleEvents`) per `(source app, target app)` pair—there is no global
"allow all Automation" toggle without MDM. Every *new* target app automated by a child
process of `CAOS Runner.app` (e.g. Chrome, Safari, Simulator, Xcode, System Events, or
incidental hooks like `~/.codex/config.toml`'s `notify` hook calling
`SkyComputerUseClient` -> `Codex Computer Use.app` inside `:preserve_home` jobs)
triggers a one-time prompt.

### Pre-approving Automation / Accessibility / FDA via MDM PPPC (Deferred)

Apple rejects locally installed `.mobileconfig` files for TCC (`com.apple.TCC.configuration-profile-policy`);
a PPPC profile **must** be delivered by an MDM server that the Mac is enrolled in
(User-Approved MDM is sufficient, no wipe required).

When ready to eliminate one-time prompts across MacBook Pro + Mac Minis:

1. **Hosting choice:**
   - **Recommended for personal fleet (MacBook + Mac Minis):** Self-host **NanoMDM**
     (single Go binary + SQLite, ~15 MB RAM) on `hermes-hub` over Tailscale HTTPS
     (`https://hermes-hub.tail0f4a29.ts.net/mdm`, managed in `daveey-hermes-ops`).
     Apple APNs never connects inbound to the MDM URL—only `mdmclient` on each Mac
     does—so no public exposure or Cloudflare Access bypass is needed.
   - **Do NOT collocate on `nexus-dns-bridge`:** That host is a stateless, replaceable
     `t4g.nano` ASG; MDM state (APNs private key + device enrollment/push tokens) must
     live on persistent storage.
   - **Alternative for whole-team fleet later:** Dedicated small EC2 box with persistent
     EBS + Secrets Manager, or a hosted free tier such as Mosyle (up to 30 devices).
2. **One-time APNs MDM Push Certificate (~3 min, annual renewal):**
   - Generate a vendor-signed CSR via `mdmcert.download` (or an Apple MDM Vendor cert),
     upload it to `https://identity.apple.com/pushcert` with an Apple ID, and download
     the `.pem` push cert.
3. **One-time Mac enrollment (~15s/Mac):**
   - Install the enrollment `.mobileconfig` and approve in **System Settings -> General -> Device Management**.
4. **Push a PPPC profile** anchoring `com.softmax.caos.runner.macos` with:
   ```text
   anchor apple generic and identifier "com.softmax.caos.runner.macos" and certificate leaf[subject.OU] = Z7589R323Y
   ```
   - Can silently grant **Automation (`AppleEvents`)** for an explicit list of target
     bundle IDs + code requirements (macOS does not support a `"*"` wildcard target),
     plus **Accessibility** and **Full Disk Access**.
   - **Screen Recording** still cannot be silently granted even via MDM (Apple restricts
     MDM to `AllowStandardUserToSetSystemService`).

### Reducing stray Automation prompts without MDM

- Background `codex` / `vet` runs inside `:preserve_home` jobs inherit `~/.codex/config.toml`
  (including desktop `notify` hooks such as `SkyComputerUseClient` -> `Codex Computer Use`).
  Suppressing `notify` (e.g. `-c notify=[]`) in headless runner/vet invocations avoids
  triggering unrelated Automation prompts.
