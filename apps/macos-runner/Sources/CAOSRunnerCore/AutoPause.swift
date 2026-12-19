import Foundation

/// Ownership of the battery auto-pause.
///
/// The auto-pause is *never* written to `settings.json` (that file holds only
/// the user's own choices, including a manual global pause). Instead we keep a
/// separate marker file, so:
///   - a crash/quit/reboot while auto-paused still lets the next launch know the
///     pause was ours and resume it when AC returns, and
///   - a manual pause (in `settings.json`) is never undone by us.
public struct AutoPauseMarker: Sendable {
    public let url: URL

    public init(url: URL) {
        self.url = url
    }

    public init(paths: RunnerPaths) {
        self.url = paths.supportDirectory.appendingPathComponent("auto-paused.marker")
    }

    public var isSet: Bool { FileManager.default.fileExists(atPath: url.path) }

    public func set() {
        let fm = FileManager.default
        try? fm.createDirectory(
            at: url.deletingLastPathComponent(), withIntermediateDirectories: true,
            attributes: [.posixPermissions: 0o700])
        if !fm.fileExists(atPath: url.path) {
            fm.createFile(atPath: url.path, contents: Data(), attributes: [.posixPermissions: 0o600])
        }
    }

    public func clear() {
        try? FileManager.default.removeItem(at: url)
    }
}

/// What the battery monitor should do for one sample. Pure so it is unit-tested.
public enum AutoPauseAction: Equatable, Sendable {
    case none
    /// Pause the daemon (via the control socket only) and set the marker.
    case pause
    /// Resume the daemon and clear the marker.
    case resume
    /// Clear a stale marker without touching the daemon (e.g. the feature was
    /// turned off, or the user paused manually in the meantime).
    case forget
}

public enum AutoPausePolicy {
    /// - Parameters:
    ///   - enabled: `autoPauseOnBattery` setting.
    ///   - onBattery: current power source.
    ///   - manuallyPaused: the user's own pause (`settings.globalPaused`).
    ///   - daemonPaused: the daemon's reported global pause, if known.
    ///   - markerSet: we currently own a pause.
    public static func decide(
        enabled: Bool, onBattery: Bool, manuallyPaused: Bool, daemonPaused: Bool, markerSet: Bool
    ) -> AutoPauseAction {
        // The user took over: a manual pause always wins and is never undone by us.
        if manuallyPaused { return markerSet ? .forget : .none }
        if !enabled { return markerSet ? .resume : .none }
        if onBattery {
            if markerSet { return daemonPaused ? .none : .pause }  // re-assert after a daemon restart
            return daemonPaused ? .none : .pause
        }
        return markerSet ? .resume : .none
    }

    /// Environment hint for a freshly spawned daemon: start paused if we own a
    /// pause, without ever persisting it as a manual one.
    public static func startPaused(settings: RunnerSettings, markerSet: Bool) -> Bool {
        settings.globalPaused || markerSet
    }
}
