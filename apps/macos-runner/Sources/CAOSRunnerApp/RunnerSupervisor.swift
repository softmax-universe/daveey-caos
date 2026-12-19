import AppKit
import CAOSRunnerCore
import Foundation

/// Owns the child `caos-runnerd` process (design section 2.2).
///
/// Parent-death safety: macOS `Process` closes every fd above 2 in the child, so
/// the pipe's read end is attached as the child's *stdin* and
/// `CAOS_MACOS_PARENT_FD=0` tells the daemon to watch it. We keep the write end
/// open for our whole lifetime; if we crash or are SIGKILLed the kernel closes
/// it, the daemon's `read(0)` returns EOF, and it shuts itself down.
final class RunnerSupervisor {
    enum State: Equatable {
        case stopped
        case running(pid: Int32)
        case draining
    }

    static let drainTimeout: TimeInterval = 12

    private let paths: RunnerPaths
    private let queue = DispatchQueue(label: "com.softmax.caos.runner.supervisor")
    private var process: Process?
    private var parentDeathPipe: Pipe?
    private(set) var state: State = .stopped
    private var restartOnExit = false
    private var onStateChange: ((State) -> Void)?

    init(paths: RunnerPaths, onStateChange: ((State) -> Void)? = nil) {
        self.paths = paths
        self.onStateChange = onStateChange
    }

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
        var started = false
        queue.sync {
            guard process == nil else { started = true; return }
            guard let url = RunnerSupervisor.daemonURL() else { return }

            let pipe = Pipe()
            let child = Process()
            child.executableURL = url
            child.arguments = DaemonEnvironment.arguments
            child.environment = DaemonEnvironment.build(
                base: environment, plistEnvironment: [:], settings: settings,
                controlSocketPath: paths.controlSocket.path)
            child.standardInput = pipe.fileHandleForReading
            try? FileManager.default.createDirectory(
                at: paths.logsDirectory, withIntermediateDirectories: true)
            let log = paths.logsDirectory.appendingPathComponent("runnerd.log")
            if !FileManager.default.fileExists(atPath: log.path) {
                FileManager.default.createFile(atPath: log.path, contents: nil, attributes: [.posixPermissions: 0o600])
            }
            if let handle = try? FileHandle(forWritingTo: log) {
                handle.seekToEndOfFile()
                child.standardOutput = handle
                child.standardError = handle
            }
            child.terminationHandler = { [weak self] proc in
                self?.queue.async { self?.childExited(proc) }
            }
            do {
                try child.run()
            } catch {
                return
            }
            // The child owns its copy of the read end; closing ours means EOF is
            // delivered exactly when *our* write end goes away.
            try? pipe.fileHandleForReading.close()
            process = child
            parentDeathPipe = pipe
            setState(.running(pid: child.processIdentifier))
            started = true
        }
        return started
    }

    private func childExited(_ proc: Process) {
        guard process === proc else { return }
        process = nil
        try? parentDeathPipe?.fileHandleForWriting.close()
        parentDeathPipe = nil
        setState(.stopped)
    }

    private func setState(_ new: State) {
        state = new
        let callback = onStateChange
        DispatchQueue.main.async { callback?(new) }
    }

    /// SIGTERM, wait up to `timeout` for active slots to drain/requeue, then
    /// SIGKILL as a last resort. Returns once the child is gone.
    func drainAndStop(timeout: TimeInterval = RunnerSupervisor.drainTimeout) {
        var child: Process?
        queue.sync {
            child = process
            if child != nil { setState(.draining) }
        }
        guard let child else { return }
        kill(child.processIdentifier, SIGTERM)
        let deadline = Date().addingTimeInterval(timeout)
        while child.isRunning, Date() < deadline {
            Thread.sleep(forTimeInterval: 0.1)
        }
        if child.isRunning {
            kill(child.processIdentifier, SIGKILL)
            child.waitUntilExit()
        }
        queue.sync {
            if process === child {
                process = nil
                try? parentDeathPipe?.fileHandleForWriting.close()
                parentDeathPipe = nil
                setState(.stopped)
            }
        }
    }

    /// Drain + respawn the daemon without quitting the UI (Connection tab).
    func restart(settings: RunnerSettings, environment: [String: String]) {
        drainAndStop()
        start(settings: settings, environment: environment)
    }

    var pid: Int32? {
        if case let .running(pid) = state { return pid }
        return nil
    }
}

/// SIGTERM/SIGINT forwarding: both run the same graceful shutdown as Quit, so
/// every `launchctl bootout` redeploy drains cleanly (design section 2.2.2).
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
