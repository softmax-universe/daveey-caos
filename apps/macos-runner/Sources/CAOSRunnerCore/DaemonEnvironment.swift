import Foundation

/// Builds the environment and argv for the supervised `caos-runnerd` child
/// (design sections 2.2 and 2.4).
public enum DaemonEnvironment {
    public static let parentFDKey = "CAOS_MACOS_PARENT_FD"
    public static let controlSocketKey = "CAOS_MACOS_CONTROL_SOCKET"
    public static let pausedProfilesKey = "CAOS_MACOS_PAUSED_PROFILES"
    public static let startPausedKey = "CAOS_MACOS_START_PAUSED"
    public static let hostProfilesKey = "CAOS_HOST_PROFILES"

    /// `caos-runnerd --backend=macos`; the launchd plist no longer passes it
    /// because `CAOSRunner` does.
    public static let arguments = ["--backend=macos"]

    /// `base` is the environment we inherited, `plistEnvironment` the fallback
    /// loaded from the LaunchAgent plist for direct dev launches. Inherited
    /// values win so a launchd-supplied environment is never overridden.
    public static func build(
        base: [String: String],
        plistEnvironment: [String: String],
        settings: RunnerSettings,
        controlSocketPath: String,
        autoPaused: Bool = false
    ) -> [String: String] {
        var env = plistEnvironment
        for (key, value) in base { env[key] = value }

        // stdin is the parent-death pipe; the daemon never reads it for input.
        env[parentFDKey] = "0"
        env[controlSocketKey] = controlSocketPath

        let paused = settings.pausedProfiles.sorted()
        if paused.isEmpty {
            env.removeValue(forKey: pausedProfilesKey)
        } else {
            env[pausedProfilesKey] = paused.joined(separator: ",")
        }
        // `autoPaused` is the battery auto-pause marker: it pauses the daemon for
        // this run without ever being written to settings.json as a manual pause.
        if AutoPausePolicy.startPaused(settings: settings, markerSet: autoPaused) {
            env[startPausedKey] = "1"
        } else {
            env.removeValue(forKey: startPausedKey)
        }
        return env
    }

    public static func hasHostProfiles(_ env: [String: String]) -> Bool {
        !(env[hostProfilesKey] ?? "").trimmingCharacters(in: .whitespaces).isEmpty
    }
}

/// Read-only fleet topology parsed from `CAOS_HOST_PROFILES` for the UI's
/// Profiles tab (the plist stays the single source of truth).
public struct ConfiguredProfile: Equatable, Sendable, Identifiable {
    public var name: String
    public var slots: Int
    public var preserveHome: Bool
    public var id: String { name }

    public init(name: String, slots: Int, preserveHome: Bool) {
        self.name = name
        self.slots = slots
        self.preserveHome = preserveHome
    }
}

public enum HostProfilesParser {
    /// Accepts comma-separated entries of the form `name[:slots[:preserve_home]]`,
    /// tolerating whitespace. Unparseable slot counts default to 1. Used only to
    /// show something sensible before the first snapshot arrives; the daemon's
    /// snapshot is authoritative once connected.
    public static func parse(_ raw: String) -> [ConfiguredProfile] {
        raw.split(separator: ",").compactMap { entry in
            let parts = entry.split(separator: ":", omittingEmptySubsequences: false)
                .map { $0.trimmingCharacters(in: .whitespaces) }
            guard let name = parts.first, !name.isEmpty else { return nil }
            let slots = parts.count > 1 ? (Int(parts[1]) ?? 1) : 1
            let preserve = parts.count > 2
                ? ["1", "true", "preserve_home", "yes"].contains(parts[2].lowercased()) : false
            return ConfiguredProfile(name: name, slots: max(0, slots), preserveHome: preserve)
        }
    }
}
