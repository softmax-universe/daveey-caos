import Foundation

/// Decoded `{"cmd":"snapshot"}` response from `caos-runnerd`'s `control.sock`
/// (design section 2.4). Every field is optional-tolerant: the Rust side may
/// grow fields or omit ones it doesn't know yet, and the UI must keep working.
public struct RunnerSnapshot: Codable, Equatable, Sendable {
    public var pid: Int32?
    public var startedAtUnix: Double?
    public var serverURL: String?
    public var serverConnected: Bool
    public var lastPollError: String?
    public var globalPaused: Bool
    public var draining: Bool
    public var profiles: [ProfileSnapshot]
    public var activeSlots: [ActiveSlot]
    public var recentRuns: [RecentRun]
    public var storage: StorageSnapshot?

    public init(
        pid: Int32? = nil, startedAtUnix: Double? = nil, serverURL: String? = nil,
        serverConnected: Bool = false, lastPollError: String? = nil, globalPaused: Bool = false,
        draining: Bool = false, profiles: [ProfileSnapshot] = [], activeSlots: [ActiveSlot] = [],
        recentRuns: [RecentRun] = [], storage: StorageSnapshot? = nil
    ) {
        self.pid = pid
        self.startedAtUnix = startedAtUnix
        self.serverURL = serverURL
        self.serverConnected = serverConnected
        self.lastPollError = lastPollError
        self.globalPaused = globalPaused
        self.draining = draining
        self.profiles = profiles
        self.activeSlots = activeSlots
        self.recentRuns = recentRuns
        self.storage = storage
    }

    enum CodingKeys: String, CodingKey {
        case pid
        case startedAtUnix = "started_at_unix"
        case serverURL = "server_url"
        case serverConnected = "server_connected"
        case lastPollError = "last_poll_error"
        case globalPaused = "global_paused"
        case draining
        case profiles
        case activeSlots = "active_slots"
        case recentRuns = "recent_runs"
        case storage
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        pid = try c.decodeIfPresent(Int32.self, forKey: .pid)
        startedAtUnix = try c.decodeIfPresent(Double.self, forKey: .startedAtUnix)
        serverURL = try c.decodeIfPresent(String.self, forKey: .serverURL)
        serverConnected = try c.decodeIfPresent(Bool.self, forKey: .serverConnected) ?? false
        lastPollError = try c.decodeIfPresent(String.self, forKey: .lastPollError)
        globalPaused = try c.decodeIfPresent(Bool.self, forKey: .globalPaused) ?? false
        draining = try c.decodeIfPresent(Bool.self, forKey: .draining) ?? false
        profiles = try c.decodeIfPresent([ProfileSnapshot].self, forKey: .profiles) ?? []
        activeSlots = try c.decodeIfPresent([ActiveSlot].self, forKey: .activeSlots) ?? []
        recentRuns = try c.decodeIfPresent([RecentRun].self, forKey: .recentRuns) ?? []
        storage = try c.decodeIfPresent(StorageSnapshot.self, forKey: .storage)
    }

    public var totalSlots: Int { profiles.reduce(0) { $0 + $1.configuredSlots } }
    public var activeCount: Int { activeSlots.count }
    public var failedRunCount: Int {
        recentRuns.filter { $0.outcome != .ok && $0.outcome != .cancelled }.count
    }
    public func activeCount(forProfile name: String) -> Int {
        activeSlots.filter { $0.profile == name }.count
    }
}

public enum PreflightState: String, Codable, Sendable {
    case ok
    case failing
    case none
}

public struct ProfileSnapshot: Codable, Equatable, Sendable, Identifiable {
    public var name: String
    public var configuredSlots: Int
    public var paused: Bool
    public var preserveHome: Bool
    public var hmacRequired: Bool
    public var preflightState: PreflightState
    public var preflightLastCheckedUnix: Double?
    public var preflightSummary: String?

    public var id: String { name }

    public init(
        name: String, configuredSlots: Int = 0, paused: Bool = false, preserveHome: Bool = false,
        hmacRequired: Bool = false, preflightState: PreflightState = .none,
        preflightLastCheckedUnix: Double? = nil, preflightSummary: String? = nil
    ) {
        self.name = name
        self.configuredSlots = configuredSlots
        self.paused = paused
        self.preserveHome = preserveHome
        self.hmacRequired = hmacRequired
        self.preflightState = preflightState
        self.preflightLastCheckedUnix = preflightLastCheckedUnix
        self.preflightSummary = preflightSummary
    }

    enum CodingKeys: String, CodingKey {
        case name
        case configuredSlots = "configured_slots"
        case paused
        case preserveHome = "preserve_home"
        case hmacRequired = "hmac_required"
        case preflightState = "preflight_state"
        case preflightLastCheckedUnix = "preflight_last_checked_unix"
        case preflightSummary = "preflight_summary"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = try c.decode(String.self, forKey: .name)
        configuredSlots = try c.decodeIfPresent(Int.self, forKey: .configuredSlots) ?? 0
        paused = try c.decodeIfPresent(Bool.self, forKey: .paused) ?? false
        preserveHome = try c.decodeIfPresent(Bool.self, forKey: .preserveHome) ?? false
        hmacRequired = try c.decodeIfPresent(Bool.self, forKey: .hmacRequired) ?? false
        preflightState = (try? c.decodeIfPresent(PreflightState.self, forKey: .preflightState)) ?? .none
        preflightLastCheckedUnix = try c.decodeIfPresent(Double.self, forKey: .preflightLastCheckedUnix)
        preflightSummary = try c.decodeIfPresent(String.self, forKey: .preflightSummary)
    }
}

public enum SlotPhase: String, Codable, Sendable {
    case auth
    case fetch
    case running
    case uploading
    case unknown

    public init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self)
        self = SlotPhase(rawValue: raw) ?? .unknown
    }
}

public struct ActiveSlot: Codable, Equatable, Sendable, Identifiable {
    public var slotID: UInt32
    public var profile: String
    public var argTree: String
    public var nonce: String
    public var workerPgid: Int32?
    public var startedAtUnix: Double
    public var phase: SlotPhase
    public var cancelRequested: Bool

    public var id: UInt32 { slotID }

    public init(
        slotID: UInt32, profile: String, argTree: String = "", nonce: String = "",
        workerPgid: Int32? = nil, startedAtUnix: Double = 0, phase: SlotPhase = .running,
        cancelRequested: Bool = false
    ) {
        self.slotID = slotID
        self.profile = profile
        self.argTree = argTree
        self.nonce = nonce
        self.workerPgid = workerPgid
        self.startedAtUnix = startedAtUnix
        self.phase = phase
        self.cancelRequested = cancelRequested
    }

    enum CodingKeys: String, CodingKey {
        case slotID = "slot_id"
        case profile
        case argTree = "arg_tree"
        case nonce
        case workerPgid = "worker_pgid"
        case startedAtUnix = "started_at_unix"
        case phase
        case cancelRequested = "cancel_requested"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        slotID = try c.decode(UInt32.self, forKey: .slotID)
        profile = try c.decode(String.self, forKey: .profile)
        argTree = try c.decodeIfPresent(String.self, forKey: .argTree) ?? ""
        nonce = try c.decodeIfPresent(String.self, forKey: .nonce) ?? ""
        workerPgid = try c.decodeIfPresent(Int32.self, forKey: .workerPgid)
        startedAtUnix = try c.decodeIfPresent(Double.self, forKey: .startedAtUnix) ?? 0
        phase = try c.decodeIfPresent(SlotPhase.self, forKey: .phase) ?? .unknown
        cancelRequested = try c.decodeIfPresent(Bool.self, forKey: .cancelRequested) ?? false
    }

    public func elapsed(now: Date) -> TimeInterval {
        max(0, now.timeIntervalSince1970 - startedAtUnix)
    }
}

public enum RunOutcome: String, Codable, Sendable, CaseIterable {
    case ok
    case failed
    case timedOut = "timed_out"
    case cancelled
    case authRejected = "auth_rejected"
    case unknown

    public init(from decoder: Decoder) throws {
        let raw = try decoder.singleValueContainer().decode(String.self)
        self = RunOutcome(rawValue: raw) ?? .unknown
    }

    public var label: String {
        switch self {
        case .ok: return "OK"
        case .failed: return "Failed"
        case .timedOut: return "Timed Out"
        case .cancelled: return "Cancelled"
        case .authRejected: return "Auth Rejected"
        case .unknown: return "Unknown"
        }
    }
}

public struct RecentRun: Codable, Equatable, Sendable, Identifiable {
    public var slotID: UInt32
    public var profile: String
    public var argTree: String
    public var nonce: String
    public var startedAtUnix: Double
    public var durationMs: Double
    public var exitCode: Int?
    public var outcome: RunOutcome
    public var logTail: String?

    public var id: String { "\(nonce)-\(argTree)-\(startedAtUnix)" }

    public init(
        slotID: UInt32, profile: String, argTree: String, nonce: String, startedAtUnix: Double,
        durationMs: Double, exitCode: Int? = nil, outcome: RunOutcome, logTail: String? = nil
    ) {
        self.slotID = slotID
        self.profile = profile
        self.argTree = argTree
        self.nonce = nonce
        self.startedAtUnix = startedAtUnix
        self.durationMs = durationMs
        self.exitCode = exitCode
        self.outcome = outcome
        self.logTail = logTail
    }

    enum CodingKeys: String, CodingKey {
        case slotID = "slot_id"
        case profile
        case argTree = "arg_tree"
        case nonce
        case startedAtUnix = "started_at_unix"
        case durationMs = "duration_ms"
        case exitCode = "exit_code"
        case outcome
        case logTail = "log_tail"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        slotID = try c.decodeIfPresent(UInt32.self, forKey: .slotID) ?? 0
        profile = try c.decode(String.self, forKey: .profile)
        argTree = try c.decodeIfPresent(String.self, forKey: .argTree) ?? ""
        nonce = try c.decodeIfPresent(String.self, forKey: .nonce) ?? ""
        startedAtUnix = try c.decodeIfPresent(Double.self, forKey: .startedAtUnix) ?? 0
        durationMs = try c.decodeIfPresent(Double.self, forKey: .durationMs) ?? 0
        exitCode = try c.decodeIfPresent(Int.self, forKey: .exitCode)
        outcome = try c.decodeIfPresent(RunOutcome.self, forKey: .outcome) ?? .unknown
        logTail = try c.decodeIfPresent(String.self, forKey: .logTail)
    }
}

public struct StorageSnapshot: Codable, Equatable, Sendable {
    public var cacheBytes: UInt64
    public var freeDiskBytes: UInt64
    public var evictThresholdBytes: UInt64
    public var purgeThresholdBytes: UInt64

    public init(
        cacheBytes: UInt64 = 0, freeDiskBytes: UInt64 = 0, evictThresholdBytes: UInt64 = 0,
        purgeThresholdBytes: UInt64 = 0
    ) {
        self.cacheBytes = cacheBytes
        self.freeDiskBytes = freeDiskBytes
        self.evictThresholdBytes = evictThresholdBytes
        self.purgeThresholdBytes = purgeThresholdBytes
    }

    enum CodingKeys: String, CodingKey {
        case cacheBytes = "cache_bytes"
        case freeDiskBytes = "free_disk_bytes"
        case evictThresholdBytes = "evict_threshold_bytes"
        case purgeThresholdBytes = "purge_threshold_bytes"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        cacheBytes = try c.decodeIfPresent(UInt64.self, forKey: .cacheBytes) ?? 0
        freeDiskBytes = try c.decodeIfPresent(UInt64.self, forKey: .freeDiskBytes) ?? 0
        evictThresholdBytes = try c.decodeIfPresent(UInt64.self, forKey: .evictThresholdBytes) ?? 0
        purgeThresholdBytes = try c.decodeIfPresent(UInt64.self, forKey: .purgeThresholdBytes) ?? 0
    }
}
