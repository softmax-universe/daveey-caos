import AppKit
import CAOSRunnerCore
import Foundation
import IOKit.pwr_mgt
import SwiftUI

/// Single observable model behind the menu bar and every window tab.
@MainActor
final class AppModel: ObservableObject {
    @Published private(set) var snapshot: RunnerSnapshot?
    @Published private(set) var controlError: String?
    @Published var settings: RunnerSettings
    @Published var liveProcesses: [UInt32: LeafProcess] = [:]
    @Published var selectedTab: SidebarTab = .activity
    @Published var now = Date()
    @Published private(set) var launchAtLogin: Bool
    @Published private(set) var daemonState: RunnerSupervisor.State = .stopped

    let paths: RunnerPaths
    let permissions: PermissionsMonitor
    private let store: SettingsStore
    private let client: ControlClient
    private let plist: LaunchAgentPlist
    private(set) var supervisor: RunnerSupervisor!
    private var daemonEnvironment: [String: String] = [:]
    private let autoPauseMarker: AutoPauseMarker
    private var consecutiveControlFailures = 0
    /// After this many failed polls with the daemon process still alive, the last
    /// snapshot is dropped rather than shown as if it were current.
    private static let staleSnapshotFailureLimit = 5

    private var pollTimer: Timer?
    private var psTimer: Timer?
    private var tickTimer: Timer?
    private var usbWatcher: USBDeviceWatcher?
    private var usbRecheckTasks: [Task<Void, Never>] = []
    private var sleepAssertion: IOPMAssertionID = 0
    var activityWindowVisible = false { didSet { updateTimers() } }

    init(paths: RunnerPaths = .current(), permissions: PermissionsMonitor? = nil) {
        self.paths = paths
        self.store = SettingsStore(paths: paths)
        self.client = ControlClient(socketPath: paths.controlSocket.path)
        self.plist = LaunchAgentPlist(url: paths.launchAgentPlist)
        self.settings = SettingsStore(paths: paths).load()
        self.launchAtLogin = LaunchAgentPlist(url: paths.launchAgentPlist).runAtLoad()
        self.permissions = permissions ?? PermissionsMonitor()
        self.autoPauseMarker = AutoPauseMarker(paths: paths)
        self.supervisor = RunnerSupervisor(
            paths: paths,
            onStateChange: { [weak self] state in
                Task { @MainActor in self?.daemonState = state }
            },
            onGaveUp: { [weak self] failures in
                Task { @MainActor in self?.daemonGaveUp(failures: failures) }
            })
    }

    /// The daemon kept crashing and the supervisor stopped respawning it. The
    /// delegate exits non-zero so launchd's `KeepAlive { SuccessfulExit: false }`
    /// restarts the whole app (and with it a fresh daemon); when run standalone,
    /// the error is at least visible in the UI first.
    var onDaemonGaveUp: ((Int) -> Void)?

    private func daemonGaveUp(failures: Int) {
        controlError = "caos-runnerd crashed \(failures) times in a row"
        onDaemonGaveUp?(failures)
    }

    // MARK: lifecycle

    func startDaemon(environment: [String: String]) {
        daemonEnvironment = environment
        if !supervisor.start(settings: settings, environment: environment) {
            controlError = "caos-runnerd was not found inside the app bundle"
        }
        permissions.start()
        startPolling()
        startUSBWatcher()
    }

    func restartDaemon() {
        let env = daemonEnvironment
        let current = settings
        let supervisor = self.supervisor!  // RunnerSupervisor is @unchecked Sendable (queue-serialized).
        // Drain can take up to 12s; never block the main thread on it.
        Task.detached { supervisor.restart(settings: current, environment: env) }
    }

    /// Graceful shutdown shared by Quit, SIGTERM and SIGINT. Drains the daemon on
    /// a background thread (up to 12s, then SIGKILL) so the main thread, and with
    /// it the Quit alert and menu, stays responsive; `completion` runs on the main
    /// actor once the daemon is gone.
    func shutdownDaemon(completion: @escaping @MainActor @Sendable () -> Void) {
        pollTimer?.invalidate()
        stopUSBWatcher()
        releasePowerAssertion()
        let supervisor = self.supervisor!
        DispatchQueue.global(qos: .userInitiated).async {
            supervisor.drainAndStop()
            Task { @MainActor in completion() }
        }
    }

    // MARK: polling

    private func startPolling() {
        pollTimer?.invalidate()
        pollTimer = Timer.scheduledTimer(withTimeInterval: 1.0, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.refresh() }
        }
        tickTimer = Timer.scheduledTimer(withTimeInterval: 1.0, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.now = Date() }
        }
        refresh()
    }

    private func startUSBWatcher() {
        stopUSBWatcher()
        let watcher = USBDeviceWatcher { [weak self] in
            Task { @MainActor in self?.handleUSBDeviceChange() }
        }
        usbWatcher = watcher
        watcher.start()
    }

    private func stopUSBWatcher() {
        for task in usbRecheckTasks { task.cancel() }
        usbRecheckTasks.removeAll()
        usbWatcher?.stop()
        usbWatcher = nil
    }

    /// Apple USB attach/detach fired: wake `caos-runnerd`'s preflight retry
    /// after a brief settle delay (so `usbmuxd` / CoreDevice finishes
    /// enumerating the iPhone), with one follow-up if still failing.
    private func handleUSBDeviceChange() {
        for task in usbRecheckTasks { task.cancel() }
        usbRecheckTasks.removeAll()
        let first = Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 1_200_000_000)
            guard !Task.isCancelled else { return }
            self?.recheckPreflight()
        }
        let followUp = Task { @MainActor [weak self] in
            try? await Task.sleep(nanoseconds: 3_500_000_000)
            guard !Task.isCancelled, let self else { return }
            if self.snapshot?.profiles.contains(where: { $0.preflightState == .failing }) == true {
                self.recheckPreflight()
            }
        }
        usbRecheckTasks = [first, followUp]
    }

    func recheckPreflight() {
        let client = self.client
        Task.detached {
            _ = try? client.recheckPreflight()
            try? await Task.sleep(nanoseconds: 600_000_000)
            await MainActor.run { [weak self] in self?.refresh() }
        }
    }

    private func updateTimers() {
        psTimer?.invalidate()
        psTimer = nil
        guard activityWindowVisible else { liveProcesses = [:]; return }
        psTimer = Timer.scheduledTimer(withTimeInterval: 1.0, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.refreshProcesses() }
        }
        refreshProcesses()
    }

    func refresh() {
        let client = self.client
        Task { [weak self] in
            // Blocking socket I/O runs off the main actor; only the result hops back.
            let result = await Task.detached { Result { try client.snapshot() } }.value
            self?.apply(result)
        }
    }

    private func apply(_ result: Result<RunnerSnapshot, Error>) {
        switch result {
        case let .success(snapshot):
            self.snapshot = snapshot
            controlError = nil
            consecutiveControlFailures = 0
        case let .failure(error):
            controlError = AppModel.describe(error)
            consecutiveControlFailures += 1
            // Drop the snapshot when the daemon is gone, or when it is alive but
            // wedged (socket failing repeatedly) so stale data is not shown as live.
            if daemonState == .stopped
                || consecutiveControlFailures >= AppModel.staleSnapshotFailureLimit
            { snapshot = nil }
        }
        updatePowerAssertion()
        applyAutoPause()
    }

    private func refreshProcesses() {
        let slots = snapshot?.activeSlots ?? []
        Task { [weak self] in
            let found = await Task.detached { () -> [UInt32: LeafProcess] in
                var found: [UInt32: LeafProcess] = [:]
                for slot in slots {
                    guard let pgid = slot.workerPgid, pgid > 1 else { continue }
                    if let leaf = LeafProcess.leaf(of: AppModel.psOutput(pgid: pgid)) { found[slot.slotID] = leaf }
                }
                return found
            }.value
            self?.liveProcesses = found
        }
    }

    nonisolated static func psOutput(pgid: Int32) -> String {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/bin/ps")
        p.arguments = ["-o", "pid=,pcpu=,rss=,command=", "-g", String(pgid)]
        let pipe = Pipe()
        p.standardOutput = pipe
        p.standardError = FileHandle.nullDevice
        do { try p.run() } catch { return "" }
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        p.waitUntilExit()
        return String(decoding: data, as: UTF8.self)
    }

    nonisolated static func describe(_ error: Error) -> String {
        switch error as? ControlClientError {
        case .connectFailed: return "Control socket not available"
        case .timedOut: return "Control socket timed out"
        case let .daemonError(message): return message
        case .some(let e): return "Control error: \(e)"
        case .none: return error.localizedDescription
        }
    }

    // MARK: derived state

    var needsPermissionAttention: Bool {
        permissions.status.needsAttention(profiles: snapshot?.profiles ?? [], settings: settings)
    }

    var status: RunnerStatus {
        StatusSummary.status(
            snapshot: snapshot, settings: settings, permissionsNeedAttention: needsPermissionAttention)
    }

    var allPaused: Bool { snapshot?.globalPaused ?? settings.globalPaused }

    // MARK: commands

    private func persist() {
        do { try store.save(settings) } catch { controlError = "Could not save settings: \(error)" }
    }

    /// Mutates + persists settings; used by every toggle in the UI.
    func update(_ change: (inout RunnerSettings) -> Void) {
        change(&settings)
        persist()
    }

    /// Runs a blocking control-socket command off the main actor, surfaces any
    /// error, then refreshes the snapshot.
    private func command(_ work: @escaping @Sendable (ControlClient) throws -> Void) {
        let client = self.client
        Task { [weak self] in
            let result = await Task.detached { Result { try work(client) } }.value
            if case let .failure(error) = result { self?.controlError = AppModel.describe(error) }
            self?.refresh()
        }
    }

    func setPaused(profile: String?, paused: Bool) {
        update { s in
            if let profile { s.setPaused(profile: profile, paused: paused) } else { s.globalPaused = paused }
        }
        command { try $0.setPause(profile: profile, paused: paused) }
    }

    func toggleGlobalPause() { setPaused(profile: nil, paused: !allPaused) }

    func cancel(slot: UInt32) {
        command { try $0.cancelSlot(slot) }
    }

    func clearCaches() {
        command { try $0.clearCache() }
    }

    func setLaunchAtLogin(_ enabled: Bool) {
        do {
            try plist.setRunAtLoad(enabled)
            launchAtLogin = plist.runAtLoad()
        } catch {
            controlError = "Launch at login unavailable: LaunchAgent plist not found"
            launchAtLogin = plist.runAtLoad()
        }
    }

    var launchAgentInstalled: Bool { plist.exists }

    // MARK: power

    private func updatePowerAssertion() {
        let shouldHold = settings.keepAwakeWhileRunning && (snapshot?.activeCount ?? 0) > 0
        if shouldHold, sleepAssertion == 0 {
            var id: IOPMAssertionID = 0
            let reason = "CAOS Runner is executing jobs" as CFString
            if IOPMAssertionCreateWithName(
                kIOPMAssertionTypePreventUserIdleSystemSleep as CFString,
                IOPMAssertionLevel(kIOPMAssertionLevelOn), reason, &id) == kIOReturnSuccess
            { sleepAssertion = id }
        } else if !shouldHold {
            releasePowerAssertion()
        }
    }

    private func releasePowerAssertion() {
        guard sleepAssertion != 0 else { return }
        IOPMAssertionRelease(sleepAssertion)
        sleepAssertion = 0
    }

    // MARK: battery auto-pause

    /// Pauses everything while on battery (when enabled) and resumes only a pause
    /// *we* own. Ownership is the on-disk `AutoPauseMarker`, never `settings.json`:
    /// the auto-pause is sent over the control socket only, so a crash or reboot
    /// while auto-paused leaves the user's real settings untouched, and the next
    /// launch (which sees the marker) still resumes when AC returns. A manual
    /// pause is never undone.
    private func applyAutoPause() {
        // `pmset` is a subprocess: sample it at most every 15s, never on the main thread.
        let nowDate = Date()
        let needsSample = settings.autoPauseOnBattery
        guard !needsSample || nowDate.timeIntervalSince(lastBatteryCheck) >= 15 else { return }
        lastBatteryCheck = nowDate
        guard needsSample else {
            handleBattery(onBattery: false)  // feature off: release a pause we may still own
            return
        }
        Task { [weak self] in
            let onBattery = await Task.detached { PowerSource.isOnBattery() }.value
            self?.handleBattery(onBattery: onBattery)
        }
    }

    private var lastBatteryCheck = Date.distantPast

    private func handleBattery(onBattery: Bool) {
        // Only act on a live daemon snapshot: the daemon's own pause state is the truth.
        guard let snapshot else { return }
        let action = AutoPausePolicy.decide(
            enabled: settings.autoPauseOnBattery, onBattery: onBattery,
            manuallyPaused: settings.globalPaused, daemonPaused: snapshot.globalPaused,
            markerSet: autoPauseMarker.isSet)
        switch action {
        case .none:
            break
        case .pause:
            autoPauseMarker.set()
            command { try $0.setPause(profile: nil, paused: true) }
        case .resume:
            autoPauseMarker.clear()
            command { try $0.setPause(profile: nil, paused: false) }
        case .forget:
            autoPauseMarker.clear()
        }
    }

    // MARK: diagnostics

    func diagnostics() -> String {
        var lines = ["CAOS Runner diagnostics"]
        lines.append("bundle: \(RunnerIdentifiers.bundleID)")
        lines.append("daemon: \(daemonState)")
        lines.append("control socket: \(paths.controlSocket.path)")
        if let snapshot {
            lines.append("pid: \(snapshot.pid.map(String.init) ?? "-")")
            lines.append("server: \(snapshot.serverURL ?? "-") connected=\(snapshot.serverConnected)")
            lines.append("last poll error: \(snapshot.lastPollError ?? "-")")
            lines.append("slots: \(snapshot.activeCount)/\(snapshot.totalSlots) active")
            lines.append("paused: \(snapshot.globalPaused) draining: \(snapshot.draining)")
        }
        lines.append("permissions: \(permissions.status.summary)")
        if let controlError { lines.append("control error: \(controlError)") }
        return lines.joined(separator: "\n")
    }
}

enum PowerSource {
    static func isOnBattery() -> Bool {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/pmset")
        p.arguments = ["-g", "batt"]
        let pipe = Pipe()
        p.standardOutput = pipe
        p.standardError = FileHandle.nullDevice
        do { try p.run() } catch { return false }
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        p.waitUntilExit()
        return String(decoding: data, as: UTF8.self).contains("Battery Power")
    }
}
