import AppKit
import CAOSRunnerCore
import Foundation

/// Supervises the child `caos-runnerd` process (design section 2.2).
///
/// The process mechanics (parent-death pipe as the child's stdin, SIGTERM then
/// SIGKILL escalation) live in `CAOSRunnerCore.DaemonProcess` so they are unit
/// tested. This class adds the app-level policy: locating the helper binary,
/// building the environment, and respawning after a crash with backoff.
///
/// All mutable state is serialized on `queue`, hence `@unchecked Sendable`.
final class RunnerSupervisor: @unchecked Sendable {
    typealias State = DaemonProcess.State

    static let drainTimeout: TimeInterval = 12

    private let paths: RunnerPaths
    private let policy: RestartPolicy
    private let queue = DispatchQueue(label: "com.softmax.caos.runner.supervisor")
    private let onStateChange: (@Sendable (State) -> Void)?
    private let onGaveUp: (@Sendable (Int) -> Void)?
    private var daemon: DaemonProcess!
    private var failureStreak = 0
    private var restartOnExit = true
    private var pendingRespawn: DispatchWorkItem?
    private var lastSettings = RunnerSettings()
    private var lastEnvironment: [String: String] = [:]

    init(
        paths: RunnerPaths,
        policy: RestartPolicy = RestartPolicy(),
        onStateChange: (@Sendable (State) -> Void)? = nil,
        onGaveUp: (@Sendable (Int) -> Void)? = nil
    ) {
        self.paths = paths
        self.policy = policy
        self.onStateChange = onStateChange
        self.onGaveUp = onGaveUp
        self.daemon = DaemonProcess(
            onState: { state in
                DispatchQueue.main.async { onStateChange?(state) }
            },
            onExit: { [weak self] kind in
                guard let owner = self else { return }
                owner.queue.async { owner.handleExit(kind) }
            })
    }

    var state: State { daemon.state }
    var pid: Int32? { daemon.pid }

    /// `Contents/Helpers/caos-runnerd` next to `Contents/MacOS/CAOSRunner`, with a
    /// sibling fallback so a plain `swift run` dev checkout can find a daemon too.
    static func daemonURL() -> URL? {
        let fm = FileManager.default
        let exe = URL(fileURLWithPath: CommandLine.arguments[0]).resolvingSymlinksInPath()
        let helpers = exe.deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("Helpers/caos-runnerd")
        if fm.isExecutableFile(atPath: helpers.path) { return helpers }
        let sibling = exe.deletingLastPathComponent().appendingPathComponent("caos-runnerd")
        if fm.isExecutableFile(atPath: sibling.path) { return sibling }
        if let override = ProcessInfo.processInfo.environment["CAOS_RUNNERD_PATH"],
            fm.isExecutableFile(atPath: override)
        { return URL(fileURLWithPath: override) }
        return nil
    }

    // MARK: start / stop

    @discardableResult
    func start(settings: RunnerSettings, environment: [String: String]) -> Bool {
        queue.sync {
            restartOnExit = true
            lastSettings = settings
            lastEnvironment = environment
            return spawn()
        }
    }

    /// Must run on `queue`.
    private func spawn() -> Bool {
        guard let url = RunnerSupervisor.daemonURL() else { return false }
        // Reload settings.json on every spawn (including crash-respawns) so
        // manual global/profile pause changes persisted after app launch
        // always survive daemon restarts.
        let currentSettings = FileManager.default.fileExists(atPath: paths.settingsFile.path)
            ? SettingsStore(paths: paths).load()
            : lastSettings
        lastSettings = currentSettings
        let config = DaemonProcess.Config(
            executable: url,
            arguments: DaemonEnvironment.arguments,
            environment: DaemonEnvironment.build(
                base: lastEnvironment, plistEnvironment: [:], settings: currentSettings,
                controlSocketPath: paths.controlSocket.path,
                autoPaused: AutoPauseMarker(paths: paths).isSet),
            logFile: paths.logsDirectory.appendingPathComponent("runnerd.log"))
        return daemon.start(config)
    }

    /// Must run on `queue`.
    private func handleExit(_ kind: DaemonProcess.ExitKind) {
        guard case let .unexpected(_, uptime) = kind, restartOnExit else { return }
        switch policy.decide(previousFailures: failureStreak, uptime: uptime) {
        case let .respawn(delay, failures):
            failureStreak = failures
            let item = DispatchWorkItem { [weak self] in
                guard let self, self.restartOnExit else { return }
                _ = self.spawn()
            }
            pendingRespawn = item
            queue.asyncAfter(deadline: .now() + delay, execute: item)
        case let .giveUp(failures):
            restartOnExit = false
            onGaveUp?(failures)
        }
    }

    /// Stops respawning, SIGTERMs the daemon, waits up to `timeout` for active
    /// slots to drain/requeue, then SIGKILLs. Blocks the calling thread: never
    /// call it from the main thread.
    func drainAndStop(timeout: TimeInterval = RunnerSupervisor.drainTimeout) {
        queue.sync {
            restartOnExit = false
            pendingRespawn?.cancel()
            pendingRespawn = nil
        }
        daemon.drainAndStop(timeout: timeout)
    }

    /// Drain + respawn the daemon without quitting the UI (Connection tab).
    /// Blocks the calling thread for the drain.
    func restart(settings: RunnerSettings, environment: [String: String]) {
        drainAndStop()
        queue.sync { failureStreak = 0 }
        start(settings: settings, environment: environment)
    }
}

/// SIGTERM/SIGINT forwarding: both run the same graceful shutdown as Quit, so
/// every `launchctl bootout` redeploy drains cleanly (design section 2.2.2).
/// The handler fires on the main queue and must itself move any blocking drain
/// off the main thread.
final class SignalForwarder {
    private var sources: [DispatchSourceSignal] = []

    init(handler: @escaping () -> Void) {
        for sig in [SIGTERM, SIGINT] {
            signal(sig, SIG_IGN)
            let source = DispatchSource.makeSignalSource(signal: sig, queue: .main)
            source.setEventHandler(handler: handler)
            source.resume()
            sources.append(source)
        }
    }
}

/// Thin wrappers around `launchctl` and `open` used by launch / relaunch flows.
enum Launchd {
    private static func run(_ executable: String, _ args: [String]) -> (status: Int32, output: String) {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: executable)
        proc.arguments = args
        let pipe = Pipe()
        proc.standardOutput = pipe
        proc.standardError = pipe
        do { try proc.run() } catch { return (127, "\(error)") }
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        proc.waitUntilExit()
        return (proc.terminationStatus, String(decoding: data, as: UTF8.self))
    }

    static func isLoaded() -> Bool {
        run("/bin/launchctl", LaunchctlCommand.print(uid: getuid())).status == 0
    }

    @discardableResult
    static func kickstart(killExisting: Bool) -> Bool {
        run("/bin/launchctl", LaunchctlCommand.kickstart(uid: getuid(), killExisting: killExisting)).status == 0
    }

    static func openNewInstance(appPath: String) {
        _ = run("/usr/bin/open", ["-n", "-a", appPath])
    }
}
