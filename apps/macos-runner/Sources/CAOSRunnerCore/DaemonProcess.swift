import Foundation

/// Crash-recovery policy for the supervised daemon, as a pure function so it is
/// unit-tested without spawning anything.
public struct RestartPolicy: Equatable, Sendable {
    public var baseDelay: TimeInterval
    public var maxDelay: TimeInterval
    /// A run at least this long counts as healthy and resets the backoff.
    public var healthyUptime: TimeInterval
    /// After this many consecutive quick crashes we stop respawning and surface
    /// the failure (the app exits non-zero so launchd's KeepAlive can take over).
    public var maxConsecutiveFailures: Int

    public init(
        baseDelay: TimeInterval = 1, maxDelay: TimeInterval = 30,
        healthyUptime: TimeInterval = 60, maxConsecutiveFailures: Int = 8
    ) {
        self.baseDelay = baseDelay
        self.maxDelay = maxDelay
        self.healthyUptime = healthyUptime
        self.maxConsecutiveFailures = maxConsecutiveFailures
    }

    public enum Decision: Equatable, Sendable {
        case respawn(after: TimeInterval, consecutiveFailures: Int)
        case giveUp(consecutiveFailures: Int)
    }

    /// `previousFailures` is the streak before this exit; `uptime` how long the
    /// child that just exited ran.
    public func decide(previousFailures: Int, uptime: TimeInterval) -> Decision {
        let failures = uptime >= healthyUptime ? 1 : previousFailures + 1
        if failures > maxConsecutiveFailures { return .giveUp(consecutiveFailures: failures) }
        let delay = min(maxDelay, baseDelay * pow(2, Double(failures - 1)))
        return .respawn(after: delay, consecutiveFailures: failures)
    }
}

/// Owns one child process whose *stdin* is the parent-death pipe.
///
/// macOS `Process` closes every fd above 2 in the child, so the pipe's read end
/// is attached as the child's stdin and `CAOS_MACOS_PARENT_FD=0` tells the
/// daemon to watch it. We keep the write end open for our whole lifetime; if we
/// crash or are SIGKILLed the kernel closes it, the daemon's `read(0)` returns
/// EOF, and it shuts itself down.
///
/// All mutable state is serialized on `queue`, hence `@unchecked Sendable`.
public final class DaemonProcess: @unchecked Sendable {
    public enum State: Equatable, Sendable {
        case stopped
        case running(pid: Int32)
        case draining
    }

    public struct Config: Sendable {
        public var executable: URL
        public var arguments: [String]
        public var environment: [String: String]
        public var logFile: URL?

        public init(executable: URL, arguments: [String], environment: [String: String], logFile: URL? = nil) {
            self.executable = executable
            self.arguments = arguments
            self.environment = environment
            self.logFile = logFile
        }
    }

    public enum ExitKind: Equatable, Sendable {
        /// We asked it to stop (drain / restart): do not respawn.
        case requested
        /// It went away on its own.
        case unexpected(status: Int32, uptime: TimeInterval)
    }

    private let queue = DispatchQueue(label: "com.softmax.caos.runner.daemon-process")
    private var process: Process?
    private var parentDeathPipe: Pipe?
    private var startedAt = Date()
    private var stopRequested = false
    private var _state: State = .stopped
    private let onState: (@Sendable (State) -> Void)?
    private let onExit: (@Sendable (ExitKind) -> Void)?

    public init(
        onState: (@Sendable (State) -> Void)? = nil,
        onExit: (@Sendable (ExitKind) -> Void)? = nil
    ) {
        self.onState = onState
        self.onExit = onExit
    }

    public var state: State { queue.sync { _state } }

    public var pid: Int32? {
        if case let .running(pid) = state { return pid }
        return nil
    }

    @discardableResult
    public func start(_ config: Config) -> Bool {
        queue.sync {
            guard process == nil else { return true }
            let pipe = Pipe()
            let child = Process()
            child.executableURL = config.executable
            child.arguments = config.arguments
            child.environment = config.environment
            child.standardInput = pipe.fileHandleForReading
            if let log = config.logFile {
                try? FileManager.default.createDirectory(
                    at: log.deletingLastPathComponent(), withIntermediateDirectories: true)
                if !FileManager.default.fileExists(atPath: log.path) {
                    FileManager.default.createFile(
                        atPath: log.path, contents: nil, attributes: [.posixPermissions: 0o600])
                }
                if let handle = try? FileHandle(forWritingTo: log) {
                    handle.seekToEndOfFile()
                    child.standardOutput = handle
                    child.standardError = handle
                }
            }
            child.terminationHandler = { [weak self] proc in
                guard let owner = self else { return }
                owner.queue.async { owner.childExited(proc) }
            }
            stopRequested = false
            do { try child.run() } catch { return false }
            // The child owns its copy of the read end; closing ours means EOF is
            // delivered exactly when *our* write end goes away.
            try? pipe.fileHandleForReading.close()
            process = child
            parentDeathPipe = pipe
            startedAt = Date()
            setState(.running(pid: child.processIdentifier))
            return true
        }
    }

    private func childExited(_ proc: Process) {
        guard process === proc else { return }
        let uptime = Date().timeIntervalSince(startedAt)
        let requested = stopRequested
        process = nil
        try? parentDeathPipe?.fileHandleForWriting.close()
        parentDeathPipe = nil
        setState(.stopped)
        onExit?(requested ? .requested : .unexpected(status: proc.terminationStatus, uptime: uptime))
    }

    private func setState(_ new: State) {
        _state = new
        onState?(new)
    }

    /// Closes only the parent-death pipe's write end, exactly what the kernel does
    /// when this process is SIGKILLed. Lets tests prove the child exits on EOF alone.
    func closeParentDeathPipeForTesting() {
        queue.sync { try? parentDeathPipe?.fileHandleForWriting.close() }
    }

    /// SIGTERM, wait up to `timeout` for the child to drain, then SIGKILL as a
    /// last resort. Blocks the *calling* thread, so never call from the main
    /// thread. Returns once the child is gone.
    public func drainAndStop(timeout: TimeInterval) {
        var child: Process?
        queue.sync {
            child = process
            if child != nil {
                stopRequested = true
                setState(.draining)
            }
        }
        guard let child else { return }
        kill(child.processIdentifier, SIGTERM)
        let deadline = Date().addingTimeInterval(timeout)
        while child.isRunning, Date() < deadline {
            Thread.sleep(forTimeInterval: 0.05)
        }
        if child.isRunning {
            kill(child.processIdentifier, SIGKILL)
        }
        child.waitUntilExit()
        queue.sync {
            if process === child {
                process = nil
                try? parentDeathPipe?.fileHandleForWriting.close()
                parentDeathPipe = nil
                setState(.stopped)
            }
        }
    }
}
