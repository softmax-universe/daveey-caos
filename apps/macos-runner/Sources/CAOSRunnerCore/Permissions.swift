import Foundation

public enum PermissionKind: String, CaseIterable, Sendable, Identifiable {
    case accessibility
    case screenRecording
    case automation
    case fullDiskAccess
    case developerTools

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .accessibility: return "Accessibility"
        case .screenRecording: return "Screen Recording"
        case .automation: return "Automation (AppleEvents)"
        case .fullDiskAccess: return "Full Disk Access"
        case .developerTools: return "Developer Tools"
        }
    }

    /// Only Accessibility and Screen Recording count toward "X of 2 core
    /// permissions granted" (design section 3.2).
    public var isCore: Bool {
        self == .accessibility || self == .screenRecording
    }

    public var isOptional: Bool { self == .fullDiskAccess }

    /// `x-apple.systempreferences:` deep link for the matching Privacy pane.
    public var settingsURL: URL? {
        let anchor: String
        switch self {
        case .accessibility: anchor = "Privacy_Accessibility"
        case .screenRecording: anchor = "Privacy_ScreenCapture"
        case .automation: anchor = "Privacy_Automation"
        case .fullDiskAccess: anchor = "Privacy_AllFiles"
        case .developerTools: return nil
        }
        return URL(string: "x-apple.systempreferences:com.apple.preference.security?\(anchor)")
    }

    public var detail: String {
        switch self {
        case .accessibility: return "caos-ax tree inspection, press, move-window, open-url"
        case .screenRecording: return "caos-ax screenshot, screencapture, visual QA"
        case .automation: return "osascript driving Chrome, Safari, Simulator, Xcode"
        case .fullDiskAccess: return "Optional jobs reading TCC-protected app data"
        case .developerTools: return "xcodebuild and devicectl for xcode / iphone-paired jobs"
        }
    }
}

public enum PermissionState: Equatable, Sendable {
    case granted
    case notGranted
    /// No global preflight exists (Automation is per target app).
    case perApp
    case unknown

    public var isGranted: Bool { self == .granted }

    public var label: String {
        switch self {
        case .granted: return "Granted"
        case .notGranted: return "Not Granted"
        case .perApp: return "Per-app"
        case .unknown: return "Unknown"
        }
    }
}

public struct PermissionStatus: Equatable, Sendable {
    public var states: [PermissionKind: PermissionState]

    public init(states: [PermissionKind: PermissionState] = [:]) {
        self.states = states
    }

    public func state(_ kind: PermissionKind) -> PermissionState {
        states[kind] ?? .unknown
    }

    public var grantedCoreCount: Int {
        PermissionKind.allCases.filter { $0.isCore && state($0).isGranted }.count
    }
    public static var coreTotal: Int { PermissionKind.allCases.filter(\.isCore).count }

    public var missingCore: [PermissionKind] {
        PermissionKind.allCases.filter { $0.isCore && !state($0).isGranted }
    }

    public var summary: String {
        "\(grantedCoreCount) of \(PermissionStatus.coreTotal) core permissions granted"
    }

    /// The orange dot / menu "Permissions Needed…" row only fires when a core
    /// permission is missing AND an unpaused GUI-class profile is configured
    /// (`gui` / `macbook`); otherwise nothing depends on the grant.
    public func needsAttention(profiles: [ProfileSnapshot], settings: RunnerSettings) -> Bool {
        guard !missingCore.isEmpty else { return false }
        return profiles.contains { profile in
            PermissionStatus.guiProfiles.contains(profile.name)
                && !profile.paused && !settings.isPaused(profile: profile.name)
        }
    }

    public static let guiProfiles: Set<String> = ["gui", "macbook"]
}

/// Abstraction over the OS probes so `PermissionsMonitor` is testable with a
/// fake. The real implementation lives in the app target (AX / CoreGraphics).
public protocol PermissionProbe: Sendable {
    func accessibilityTrusted() -> Bool
    func screenRecordingGranted() -> Bool
    func fullDiskAccessReadable() -> Bool
    func developerToolsReady() -> Bool
}

public struct PermissionsEvaluator: Sendable {
    public let probe: PermissionProbe

    public init(probe: PermissionProbe) {
        self.probe = probe
    }

    public func evaluate() -> PermissionStatus {
        PermissionStatus(states: [
            .accessibility: probe.accessibilityTrusted() ? .granted : .notGranted,
            .screenRecording: probe.screenRecordingGranted() ? .granted : .notGranted,
            .automation: .perApp,
            .fullDiskAccess: probe.fullDiskAccessReadable() ? .granted : .notGranted,
            .developerTools: probe.developerToolsReady() ? .granted : .notGranted,
        ])
    }
}
