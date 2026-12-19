import Foundation

/// Reads/writes the LaunchAgent plist `~/Library/LaunchAgents/com.softmax.caos.runnerd.plist`.
///
/// The app only ever touches `RunAtLoad` (the Launch-at-Login toggle). It never
/// calls `launchctl disable`, which would break later `launchctl bootstrap`
/// redeploys (design section 2.2.3). Everything else in the plist is owned by
/// `install-macos-runner-app.sh` and is preserved byte-for-byte semantically.
public struct LaunchAgentPlist {
    public enum PlistError: Error, Equatable {
        case notFound
        case malformed
    }

    public let url: URL

    public init(url: URL) {
        self.url = url
    }

    private func readDictionary() throws -> [String: Any] {
        guard let data = try? Data(contentsOf: url) else { throw PlistError.notFound }
        guard
            let object = try? PropertyListSerialization.propertyList(from: data, options: [], format: nil),
            let dict = object as? [String: Any]
        else { throw PlistError.malformed }
        return dict
    }

    public var exists: Bool { FileManager.default.fileExists(atPath: url.path) }

    /// Missing plist or missing key reads as `false` (launchd's own default).
    public func runAtLoad() -> Bool {
        ((try? readDictionary())?["RunAtLoad"] as? Bool) ?? false
    }

    public func setRunAtLoad(_ value: Bool) throws {
        var dict = try readDictionary()
        dict["RunAtLoad"] = value
        let data = try PropertyListSerialization.data(fromPropertyList: dict, format: .xml, options: 0)
        try data.write(to: url, options: .atomic)
    }

    /// Base `EnvironmentVariables` used when we are started directly (no launchd
    /// env) but must still supply the fleet topology to the daemon.
    public func environmentVariables() -> [String: String] {
        guard let dict = try? readDictionary(),
            let env = dict["EnvironmentVariables"] as? [String: Any]
        else { return [:] }
        var out: [String: String] = [:]
        for (key, value) in env {
            if let string = value as? String { out[key] = string }
        }
        return out
    }
}
