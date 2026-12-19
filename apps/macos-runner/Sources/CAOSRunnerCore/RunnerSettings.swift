import Foundation

public enum Appearance: String, Codable, CaseIterable, Sendable {
    case system = "System"
    case light = "Light"
    case dark = "Dark"
}

public enum TextScale: Double, Codable, CaseIterable, Sendable {
    case standard = 1.0
    case large = 1.3
    case largest = 1.6

    public var label: String {
        switch self {
        case .standard: return "Standard"
        case .large: return "Large"
        case .largest: return "Largest"
        }
    }
}

/// User-owned toggles persisted at
/// `~/Library/Application Support/caos-runnerd/settings.json` (mode 0600).
///
/// Fleet topology (profiles, slot counts, server URL, tokens) is intentionally
/// NOT stored here: it is owned by `install-macos-runner-app.sh` and the
/// LaunchAgent plist and is shown read-only (design section 2.3).
///
/// Key names are shared with `caos-ax` (`allow_screen_capture`,
/// `allow_ax_actions`) which reads the same file, so they must not change.
public struct RunnerSettings: Codable, Equatable, Sendable {
    public var pausedProfiles: [String]
    public var globalPaused: Bool
    public var allowScreenCapture: Bool
    public var allowAXActions: Bool
    public var keepAwakeWhileRunning: Bool
    public var autoPauseOnBattery: Bool
    public var showSlotCountInMenubar: Bool
    public var appearance: Appearance
    public var textScale: TextScale

    public init(
        pausedProfiles: [String] = [],
        globalPaused: Bool = false,
        allowScreenCapture: Bool = true,
        allowAXActions: Bool = true,
        keepAwakeWhileRunning: Bool = true,
        autoPauseOnBattery: Bool = false,
        showSlotCountInMenubar: Bool = true,
        appearance: Appearance = .system,
        textScale: TextScale = .standard
    ) {
        self.pausedProfiles = pausedProfiles
        self.globalPaused = globalPaused
        self.allowScreenCapture = allowScreenCapture
        self.allowAXActions = allowAXActions
        self.keepAwakeWhileRunning = keepAwakeWhileRunning
        self.autoPauseOnBattery = autoPauseOnBattery
        self.showSlotCountInMenubar = showSlotCountInMenubar
        self.appearance = appearance
        self.textScale = textScale
    }

    enum CodingKeys: String, CodingKey {
        case pausedProfiles = "paused_profiles"
        case globalPaused = "global_paused"
        case allowScreenCapture = "allow_screen_capture"
        case allowAXActions = "allow_ax_actions"
        case keepAwakeWhileRunning = "keep_awake_while_running"
        case autoPauseOnBattery = "auto_pause_on_battery"
        case showSlotCountInMenubar = "show_slot_count_in_menubar"
        case appearance
        case textScale = "text_scale"
    }

    /// Tolerant decoding: every key is optional and falls back to its default, so
    /// a hand-edited, older, or partial `settings.json` never loses the other
    /// toggles. (`caos-ax` applies the same "absent means default" rule.)
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let d = RunnerSettings()
        pausedProfiles = (try? c.decodeIfPresent([String].self, forKey: .pausedProfiles)) ?? d.pausedProfiles
        globalPaused = (try? c.decodeIfPresent(Bool.self, forKey: .globalPaused)) ?? d.globalPaused
        allowScreenCapture = (try? c.decodeIfPresent(Bool.self, forKey: .allowScreenCapture)) ?? d.allowScreenCapture
        allowAXActions = (try? c.decodeIfPresent(Bool.self, forKey: .allowAXActions)) ?? d.allowAXActions
        keepAwakeWhileRunning = (try? c.decodeIfPresent(Bool.self, forKey: .keepAwakeWhileRunning)) ?? d.keepAwakeWhileRunning
        autoPauseOnBattery = (try? c.decodeIfPresent(Bool.self, forKey: .autoPauseOnBattery)) ?? d.autoPauseOnBattery
        showSlotCountInMenubar = (try? c.decodeIfPresent(Bool.self, forKey: .showSlotCountInMenubar)) ?? d.showSlotCountInMenubar
        appearance = (try? c.decodeIfPresent(Appearance.self, forKey: .appearance)) ?? d.appearance
        textScale = (try? c.decodeIfPresent(TextScale.self, forKey: .textScale)) ?? d.textScale
    }

    public func isPaused(profile: String) -> Bool {
        globalPaused || pausedProfiles.contains(profile)
    }

    public mutating func setPaused(profile: String, paused: Bool) {
        pausedProfiles.removeAll { $0 == profile }
        if paused {
            pausedProfiles.append(profile)
            pausedProfiles.sort()
        }
    }
}

/// Filesystem locations under `~/Library/Application Support/caos-runnerd/`.
/// The home directory is injectable so tests never touch the real one.
public struct RunnerPaths: Equatable, Sendable {
    public let home: URL

    public init(home: URL) {
        self.home = home
    }

    /// Resolves the home directory through `getpwuid`, never `$HOME`, matching
    /// `caos-ax` so both always read the same `settings.json`.
    public static func current() -> RunnerPaths {
        if let pw = getpwuid(getuid()), let dir = pw.pointee.pw_dir {
            return RunnerPaths(home: URL(fileURLWithPath: String(cString: dir), isDirectory: true))
        }
        return RunnerPaths(home: URL(fileURLWithPath: NSHomeDirectory(), isDirectory: true))
    }

    public var supportDirectory: URL {
        home.appendingPathComponent("Library/Application Support/caos-runnerd", isDirectory: true)
    }
    public var settingsFile: URL { supportDirectory.appendingPathComponent("settings.json") }
    public var appLockFile: URL { supportDirectory.appendingPathComponent("app.lock") }
    public var controlSocket: URL { supportDirectory.appendingPathComponent("control.sock") }
    public var launchAgentPlist: URL {
        home.appendingPathComponent("Library/LaunchAgents/\(RunnerIdentifiers.daemonLabel).plist")
    }
    public var logsDirectory: URL { home.appendingPathComponent("Library/Logs/caos-runnerd", isDirectory: true) }
    public var cacheDirectory: URL { home.appendingPathComponent("Library/Caches/caos-runnerd", isDirectory: true) }
}

public enum RunnerIdentifiers {
    public static let bundleID = "com.softmax.caos.runner.macos"
    public static let daemonLabel = "com.softmax.caos.runnerd"
    public static let activateNotification = "com.softmax.caos.runner.activate"
}

public enum SettingsStoreError: Error, Equatable {
    case unreadable(String)
}

/// Loads/saves `settings.json`. Missing or unparseable files yield defaults
/// (never an error) so a corrupt file can't brick the menu bar app.
public struct SettingsStore: Sendable {
    public let paths: RunnerPaths

    public init(paths: RunnerPaths) {
        self.paths = paths
    }

    public func load() -> RunnerSettings {
        guard let data = try? Data(contentsOf: paths.settingsFile) else { return RunnerSettings() }
        return (try? JSONDecoder().decode(RunnerSettings.self, from: data)) ?? RunnerSettings()
    }

    /// Atomically writes the file with mode 0600 inside a 0700 directory.
    public func save(_ settings: RunnerSettings) throws {
        let fm = FileManager.default
        try fm.createDirectory(
            at: paths.supportDirectory, withIntermediateDirectories: true,
            attributes: [.posixPermissions: 0o700])
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        var data = try encoder.encode(settings)
        // Preserve keys this app does not model (e.g. ones `caos-ax` adds): merge
        // our typed keys over the existing top-level object instead of replacing it.
        if let existing = try? Data(contentsOf: paths.settingsFile),
            var merged = (try? JSONSerialization.jsonObject(with: existing)) as? [String: Any],
            let ours = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
        {
            for (key, value) in ours { merged[key] = value }
            if let out = try? JSONSerialization.data(
                withJSONObject: merged, options: [.prettyPrinted, .sortedKeys])
            {
                data = out
            }
        }
        let tmp = paths.supportDirectory.appendingPathComponent("settings.json.tmp.\(getpid())")
        // Create the temp file 0600 from the start (no window at the default umask).
        guard fm.createFile(atPath: tmp.path, contents: data, attributes: [.posixPermissions: 0o600]) else {
            throw SettingsStoreError.unreadable("cannot create \(tmp.lastPathComponent)")
        }
        if rename(tmp.path, paths.settingsFile.path) != 0 {
            let message = String(cString: strerror(errno))
            try? fm.removeItem(at: tmp)
            throw SettingsStoreError.unreadable(message)
        }
    }
}
