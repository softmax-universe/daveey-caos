import Foundation

/// What a freshly started `CAOSRunner` should do (design section 2.2.1).
/// Kept as a pure function of observable facts so the policy is unit-tested
/// without touching flock/launchctl.
public enum LaunchDecision: Equatable, Sendable {
    /// Another instance owns `app.lock`: ask it to come to front, then exit 0.
    case activateExistingAndExit
    /// We were started directly and the LaunchAgent is loaded: release the lock,
    /// `launchctl kickstart` it so launchd owns the canonical process, exit 0.
    case handOffToLaunchd
    /// We own the lock and run the daemon ourselves (launchd-spawned, or a local
    /// dev run where the LaunchAgent isn't loaded).
    case runSupervisor(loadEnvironmentFromPlist: Bool)
}

public struct LaunchFacts: Equatable, Sendable {
    public var lockHeldByOther: Bool
    /// `CAOS_HOST_PROFILES` present and non-empty in our inherited environment,
    /// i.e. launchd started us with the full `EnvironmentVariables`.
    public var hasHostProfilesEnv: Bool
    /// `launchctl print gui/<uid>/com.softmax.caos.runnerd` succeeded.
    public var launchAgentLoaded: Bool

    public init(lockHeldByOther: Bool, hasHostProfilesEnv: Bool, launchAgentLoaded: Bool) {
        self.lockHeldByOther = lockHeldByOther
        self.hasHostProfilesEnv = hasHostProfilesEnv
        self.launchAgentLoaded = launchAgentLoaded
    }
}

public enum LaunchPlan {
    public static func decide(_ facts: LaunchFacts) -> LaunchDecision {
        if facts.lockHeldByOther { return .activateExistingAndExit }
        if !facts.hasHostProfilesEnv && facts.launchAgentLoaded { return .handOffToLaunchd }
        // Launched by launchd (env present), or standalone with no agent: we run.
        return .runSupervisor(loadEnvironmentFromPlist: !facts.hasHostProfilesEnv)
    }
}

/// What the Relaunch-after-TCC-grant action does (design section 2.2.3).
public enum RelaunchPlan: Equatable, Sendable {
    /// `launchctl kickstart -k gui/<uid>/<label>`; bypasses ThrottleInterval.
    case kickstartLaunchAgent
    /// `open -n -a <app>` then exit 0 (standalone dev run, agent not loaded).
    case openNewInstance

    public static func decide(launchAgentLoaded: Bool) -> RelaunchPlan {
        launchAgentLoaded ? .kickstartLaunchAgent : .openNewInstance
    }
}

public enum LaunchctlCommand {
    public static func domainTarget(uid: uid_t, label: String = RunnerIdentifiers.daemonLabel) -> String {
        "gui/\(uid)/\(label)"
    }
    public static func print(uid: uid_t) -> [String] {
        ["print", domainTarget(uid: uid)]
    }
    public static func kickstart(uid: uid_t, killExisting: Bool) -> [String] {
        var args = ["kickstart"]
        if killExisting { args.append("-k") }
        args.append(domainTarget(uid: uid))
        return args
    }
}
