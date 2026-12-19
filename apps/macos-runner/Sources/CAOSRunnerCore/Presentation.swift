import Foundation

/// Overall status shown in the menu header and status-item icon (design 4.2).
public enum RunnerStatus: Equatable, Sendable {
    case starting
    case idle
    case running(active: Int, total: Int)
    case paused
    case disconnected
    case permissionsNeeded
}

public enum StatusSummary {
    public static func status(
        snapshot: RunnerSnapshot?, settings: RunnerSettings, permissionsNeedAttention: Bool
    ) -> RunnerStatus {
        guard let snapshot else { return .starting }
        if snapshot.globalPaused || settings.globalPaused { return .paused }
        if !snapshot.serverConnected { return .disconnected }
        if permissionsNeedAttention { return .permissionsNeeded }
        if snapshot.activeCount > 0 {
            return .running(active: snapshot.activeCount, total: snapshot.totalSlots)
        }
        return .idle
    }

    public static func headline(_ status: RunnerStatus) -> String {
        switch status {
        case .starting: return "Starting…"
        case .idle: return "Ready · idle"
        case let .running(active, total): return "Running · \(active) of \(total) slots active"
        case .paused: return "Paused · not accepting jobs"
        case .disconnected: return "Disconnected · reconnecting"
        case .permissionsNeeded: return "Permissions needed"
        }
    }

    /// SF Symbol for the template status-item image.
    public static func symbolName(_ status: RunnerStatus) -> String {
        switch status {
        case .starting, .idle: return "cpu"
        case .running: return "cpu.fill"
        case .paused: return "pause.circle"
        case .disconnected, .permissionsNeeded: return "exclamationmark.triangle"
        }
    }

    /// Compact `2/7` counter beside the icon, only while jobs run and enabled.
    public static func menuBarTitle(
        status: RunnerStatus, settings: RunnerSettings
    ) -> String? {
        guard settings.showSlotCountInMenubar, case let .running(active, total) = status else { return nil }
        return "\(active)/\(total)"
    }
}

/// One disabled profile row in the dropdown, e.g. `xcode   2 / 6 running`.
public struct ProfileMenuRow: Equatable, Sendable {
    public var name: String
    public var detail: String

    public static func rows(snapshot: RunnerSnapshot?, settings: RunnerSettings) -> [ProfileMenuRow] {
        guard let snapshot else { return [] }
        return snapshot.profiles.map { profile in
            let active = snapshot.activeCount(forProfile: profile.name)
            let detail: String
            if profile.paused || settings.isPaused(profile: profile.name) {
                detail = "paused"
            } else if profile.preflightState == .failing {
                detail = profile.preflightSummary.flatMap { $0.isEmpty ? nil : $0 } ?? "preflight failing"
            } else if active > 0 {
                detail = "\(active) / \(profile.configuredSlots) running"
            } else {
                detail = "idle"
            }
            return ProfileMenuRow(name: profile.name, detail: detail)
        }
    }
}

public enum Formatting {
    /// `mm:ss`, or `h:mm:ss` once past an hour.
    public static func duration(_ seconds: TimeInterval) -> String {
        let total = Int(max(0, seconds).rounded(.down))
        let h = total / 3600
        let m = (total % 3600) / 60
        let s = total % 60
        if h > 0 { return String(format: "%d:%02d:%02d", h, m, s) }
        return String(format: "%02d:%02d", m, s)
    }

    /// `14.2s`, `1m 05s` for a finished run's duration.
    public static func runDuration(milliseconds: Double) -> String {
        let seconds = max(0, milliseconds) / 1000.0
        if seconds < 60 { return String(format: "%.1fs", seconds) }
        let total = Int(seconds.rounded(.down))
        return String(format: "%dm %02ds", total / 60, total % 60)
    }

    /// `just now`, `2m ago`, `3h ago`, `5d ago`.
    public static func relativeAge(from unix: Double, now: Date) -> String {
        let delta = max(0, now.timeIntervalSince1970 - unix)
        switch delta {
        case ..<45: return "just now"
        case ..<3600: return "\(Int(delta / 60))m ago"
        case ..<86400: return "\(Int(delta / 3600))h ago"
        default: return "\(Int(delta / 86400))d ago"
        }
    }

    /// Decimal GB/MB like the spec's `2.2 GB cache`, `57 GB free`.
    public static func bytes(_ value: UInt64) -> String {
        let v = Double(value)
        let gb = 1_000_000_000.0
        let mb = 1_000_000.0
        let kb = 1_000.0
        if v >= 10 * gb { return String(format: "%.0f GB", v / gb) }
        if v >= gb { return String(format: "%.1f GB", v / gb) }
        if v >= mb { return String(format: "%.0f MB", v / mb) }
        if v >= kb { return String(format: "%.0f KB", v / kb) }
        return "\(value) B"
    }

    /// First 8 characters of a content hash, as in the spec's `ef4b7230`.
    public static func shortHash(_ hash: String) -> String {
        String(hash.prefix(8))
    }
}

/// Filtering for the Recent Runs list (profile + outcome + SHA search).
public struct RunFilter: Equatable, Sendable {
    public var profile: String?
    public var outcome: RunOutcome?
    public var search: String

    public init(profile: String? = nil, outcome: RunOutcome? = nil, search: String = "") {
        self.profile = profile
        self.outcome = outcome
        self.search = search
    }

    public func apply(_ runs: [RecentRun]) -> [RecentRun] {
        let needle = search.trimmingCharacters(in: .whitespaces).lowercased()
        return runs.filter { run in
            if let profile, run.profile != profile { return false }
            if let outcome, run.outcome != outcome { return false }
            if !needle.isEmpty,
                !run.argTree.lowercased().contains(needle), !run.nonce.lowercased().contains(needle)
            { return false }
            return true
        }
    }
}

/// Sidebar tabs and their keyboard shortcuts (`⌘1`…`⌘5`).
public enum SidebarTab: String, CaseIterable, Identifiable, Sendable {
    case activity
    case profiles
    case permissions
    case general
    case connection

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .activity: return "Activity"
        case .profiles: return "Profiles"
        case .permissions: return "Permissions"
        case .general: return "General"
        case .connection: return "Connection"
        }
    }

    public var symbolName: String {
        switch self {
        case .activity: return "waveform.path.ecg"
        case .profiles: return "gearshape.2"
        case .permissions: return "lock.shield"
        case .general: return "switch.2"
        case .connection: return "network"
        }
    }

    public var shortcutKey: String {
        switch self {
        case .activity: return "1"
        case .profiles: return "2"
        case .permissions: return "3"
        case .general: return "4"
        case .connection: return "5"
        }
    }

    /// Case-insensitive match against the sidebar `Filter /` field.
    public static func filtered(_ query: String) -> [SidebarTab] {
        let needle = query.trimmingCharacters(in: .whitespaces).lowercased()
        guard !needle.isEmpty else { return allCases }
        return allCases.filter { $0.title.lowercased().contains(needle) }
    }
}

/// Wording for the Quit confirmation when jobs are running (design 4.2).
public enum QuitPrompt {
    public static func message(activeJobs: Int) -> String? {
        guard activeJobs > 0 else { return nil }
        return activeJobs == 1 ? "1 job is currently running" : "\(activeJobs) jobs are currently running"
    }
}

/// Parses one line of `ps -o pid=,pcpu=,rss=,command= -g <pgid>` output.
public struct ProcessInfo2: Equatable, Sendable {
    public var pid: Int32
    public var cpuPercent: Double
    public var rssKB: UInt64
    public var command: String

    public init(pid: Int32, cpuPercent: Double, rssKB: UInt64, command: String) {
        self.pid = pid
        self.cpuPercent = cpuPercent
        self.rssKB = rssKB
        self.command = command
    }

    public static func parse(line: String) -> ProcessInfo2? {
        let fields = line.split(separator: " ", maxSplits: 3, omittingEmptySubsequences: true)
        guard fields.count == 4,
            let pid = Int32(fields[0]), let cpu = Double(fields[1]), let rss = UInt64(fields[2])
        else { return nil }
        return ProcessInfo2(
            pid: pid, cpuPercent: cpu, rssKB: rss,
            command: fields[3].trimmingCharacters(in: .whitespaces))
    }

    /// The leaf of the process group: the last (youngest) listed process, which
    /// is the actual `xcodebuild test` / `swift build` rather than a shell wrapper.
    public static func leaf(of output: String) -> ProcessInfo2? {
        output.split(separator: "\n").compactMap { parse(line: String($0)) }.last
    }

    public var rssBytes: UInt64 { rssKB * 1024 }

    /// Short display form such as `xcodebuild test` (basename + first args).
    public var shortCommand: String {
        let parts = command.split(separator: " ", omittingEmptySubsequences: true)
        guard let first = parts.first else { return command }
        let base = (String(first) as NSString).lastPathComponent
        let rest = parts.dropFirst().prefix(1).joined(separator: " ")
        return rest.isEmpty ? base : "\(base) \(rest)"
    }
}
