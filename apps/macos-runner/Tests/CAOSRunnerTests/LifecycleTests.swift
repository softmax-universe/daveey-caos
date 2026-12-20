import XCTest
@testable import CAOSRunnerCore

final class LifecycleTests: XCTestCase {
    private func tempLockPath() -> String {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("caos-lock-\(UUID().uuidString)/app.lock").path
    }

    // MARK: app.lock

    func testSecondLockerSeesHeldByOther() throws {
        let path = tempLockPath()
        let first = AppLock(path: path)
        let second = AppLock(path: path)
        XCTAssertEqual(try first.acquire(), .acquired)
        XCTAssertTrue(first.isHeld)
        XCTAssertEqual(try second.acquire(), .heldByOther)
        XCTAssertFalse(second.isHeld)
    }

    func testReleaseLetsAnotherAcquire() throws {
        let path = tempLockPath()
        let first = AppLock(path: path)
        let second = AppLock(path: path)
        XCTAssertEqual(try first.acquire(), .acquired)
        first.release()
        XCTAssertFalse(first.isHeld)
        XCTAssertEqual(try second.acquire(), .acquired)
    }

    func testAcquireIsIdempotentAndDeinitReleases() throws {
        let path = tempLockPath()
        var first: AppLock? = AppLock(path: path)
        XCTAssertEqual(try first?.acquire(), .acquired)
        XCTAssertEqual(try first?.acquire(), .acquired)
        first = nil
        XCTAssertEqual(try AppLock(path: path).acquire(), .acquired)
    }

    func testLockFileIsOwnerOnly() throws {
        let path = tempLockPath()
        let lock = AppLock(path: path)
        _ = try lock.acquire()
        let attrs = try FileManager.default.attributesOfItem(atPath: path)
        XCTAssertEqual((attrs[.posixPermissions] as? NSNumber)?.intValue, 0o600)
    }

    // MARK: launch policy

    func testLockHeldByOtherActivatesExisting() {
        for env in [true, false] {
            for loaded in [true, false] {
                let facts = LaunchFacts(lockHeldByOther: true, hasHostProfilesEnv: env, launchAgentLoaded: loaded)
                XCTAssertEqual(LaunchPlan.decide(facts), .activateExistingAndExit)
            }
        }
    }

    func testDirectLaunchWithLoadedAgentHandsOffToLaunchd() {
        let facts = LaunchFacts(lockHeldByOther: false, hasHostProfilesEnv: false, launchAgentLoaded: true)
        XCTAssertEqual(LaunchPlan.decide(facts), .handOffToLaunchd)
    }

    func testLaunchdSpawnedRunsSupervisorWithoutPlistFallback() {
        for loaded in [true, false] {
            let facts = LaunchFacts(lockHeldByOther: false, hasHostProfilesEnv: true, launchAgentLoaded: loaded)
            XCTAssertEqual(LaunchPlan.decide(facts), .runSupervisor(loadEnvironmentFromPlist: false))
        }
    }

    func testStandaloneDevRunFallsBackToPlistEnvironment() {
        let facts = LaunchFacts(lockHeldByOther: false, hasHostProfilesEnv: false, launchAgentLoaded: false)
        XCTAssertEqual(LaunchPlan.decide(facts), .runSupervisor(loadEnvironmentFromPlist: true))
    }

    func testRelaunchPlan() {
        XCTAssertEqual(RelaunchPlan.decide(launchAgentLoaded: true), .kickstartLaunchAgent)
        XCTAssertEqual(RelaunchPlan.decide(launchAgentLoaded: false), .openNewInstance)
    }

    func testLaunchctlCommands() {
        XCTAssertEqual(LaunchctlCommand.domainTarget(uid: 501), "gui/501/com.softmax.caos.runnerd")
        XCTAssertEqual(LaunchctlCommand.print(uid: 501), ["print", "gui/501/com.softmax.caos.runnerd"])
        XCTAssertEqual(
            LaunchctlCommand.kickstart(uid: 501, killExisting: true),
            ["kickstart", "-k", "gui/501/com.softmax.caos.runnerd"])
        XCTAssertEqual(
            LaunchctlCommand.kickstart(uid: 501, killExisting: false),
            ["kickstart", "gui/501/com.softmax.caos.runnerd"])
    }

    // MARK: daemon environment

    func testEnvironmentWiresParentDeathPipeAndControlSocket() {
        let env = DaemonEnvironment.build(
            base: ["PATH": "/usr/bin"], plistEnvironment: [:], settings: RunnerSettings(),
            controlSocketPath: "/tmp/control.sock")
        XCTAssertEqual(env["CAOS_MACOS_PARENT_FD"], "0")
        XCTAssertEqual(env["CAOS_MACOS_CONTROL_SOCKET"], "/tmp/control.sock")
        XCTAssertEqual(env["PATH"], "/usr/bin")
        XCTAssertNil(env["CAOS_MACOS_PAUSED_PROFILES"])
        XCTAssertNil(env["CAOS_MACOS_START_PAUSED"])
        XCTAssertEqual(DaemonEnvironment.arguments, ["--backend=macos"])
    }

    func testEnvironmentPassesInitialPauseState() {
        var settings = RunnerSettings()
        settings.pausedProfiles = ["macbook", "gui"]
        settings.globalPaused = true
        let env = DaemonEnvironment.build(
            base: [:], plistEnvironment: [:], settings: settings, controlSocketPath: "/s")
        XCTAssertEqual(env["CAOS_MACOS_PAUSED_PROFILES"], "gui,macbook")
        XCTAssertEqual(env["CAOS_MACOS_START_PAUSED"], "1")
    }

    func testPauseSettingsPersistAcrossSimulatedRestarts() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let paths = RunnerPaths(home: dir)
        let store = SettingsStore(paths: paths)

        // Disable (pause globally + per-profile), save, reload fresh store (simulates restart).
        var disabled = RunnerSettings()
        disabled.globalPaused = true
        disabled.setPaused(profile: "host://darwin-arm64/xcode", paused: true)
        try store.save(disabled)

        let reloadedDisabled = SettingsStore(paths: paths).load()
        XCTAssertTrue(reloadedDisabled.globalPaused)
        XCTAssertTrue(reloadedDisabled.isPaused(profile: "host://darwin-arm64/xcode"))
        let disabledEnv = DaemonEnvironment.build(
            base: [:], plistEnvironment: [:], settings: reloadedDisabled, controlSocketPath: "/s")
        XCTAssertEqual(disabledEnv["CAOS_MACOS_START_PAUSED"], "1")
        XCTAssertEqual(disabledEnv["CAOS_MACOS_PAUSED_PROFILES"], "host://darwin-arm64/xcode")

        // Re-enable, save, reload fresh store -> pause env vars cleared on next spawn.
        var enabled = reloadedDisabled
        enabled.globalPaused = false
        enabled.setPaused(profile: "host://darwin-arm64/xcode", paused: false)
        try store.save(enabled)

        let reloadedEnabled = SettingsStore(paths: paths).load()
        XCTAssertFalse(reloadedEnabled.globalPaused)
        XCTAssertFalse(reloadedEnabled.isPaused(profile: "host://darwin-arm64/xcode"))
        let enabledEnv = DaemonEnvironment.build(
            base: disabledEnv, plistEnvironment: [:], settings: reloadedEnabled, controlSocketPath: "/s")
        XCTAssertNil(enabledEnv["CAOS_MACOS_START_PAUSED"])
        XCTAssertNil(enabledEnv["CAOS_MACOS_PAUSED_PROFILES"])
    }

    func testEnvironmentClearsStalePauseVariables() {
        let env = DaemonEnvironment.build(
            base: ["CAOS_MACOS_PAUSED_PROFILES": "old", "CAOS_MACOS_START_PAUSED": "1"],
            plistEnvironment: [:], settings: RunnerSettings(), controlSocketPath: "/s")
        XCTAssertNil(env["CAOS_MACOS_PAUSED_PROFILES"])
        XCTAssertNil(env["CAOS_MACOS_START_PAUSED"])
    }

    func testInheritedEnvironmentWinsOverPlistFallback() {
        let env = DaemonEnvironment.build(
            base: ["CAOS_HOST_PROFILES": "xcode:6"],
            plistEnvironment: ["CAOS_HOST_PROFILES": "gui:1", "CAOS_SERVER_URL": "http://x"],
            settings: RunnerSettings(), controlSocketPath: "/s")
        XCTAssertEqual(env["CAOS_HOST_PROFILES"], "xcode:6")
        XCTAssertEqual(env["CAOS_SERVER_URL"], "http://x")
    }

    func testHasHostProfiles() {
        XCTAssertFalse(DaemonEnvironment.hasHostProfiles([:]))
        XCTAssertFalse(DaemonEnvironment.hasHostProfiles(["CAOS_HOST_PROFILES": "  "]))
        XCTAssertTrue(DaemonEnvironment.hasHostProfiles(["CAOS_HOST_PROFILES": "xcode:6"]))
    }

    func testHostProfilesParser() {
        let parsed = HostProfilesParser.parse("xcode:6, gui:1:preserve_home ,macbook,:3,iphone-paired:x")
        XCTAssertEqual(parsed.map(\.name), ["xcode", "gui", "macbook", "iphone-paired"])
        XCTAssertEqual(parsed.map(\.slots), [6, 1, 1, 1])
        XCTAssertEqual(parsed.map(\.preserveHome), [false, true, false, false])
    }

    // MARK: launch agent plist

    private func writePlist(_ dict: [String: Any]) throws -> URL {
        let url = FileManager.default.temporaryDirectory.appendingPathComponent("\(UUID().uuidString).plist")
        let data = try PropertyListSerialization.data(fromPropertyList: dict, format: .xml, options: 0)
        try data.write(to: url)
        return url
    }

    func testRunAtLoadToggleOnlyTouchesThatKey() throws {
        let url = try writePlist([
            "Label": "com.softmax.caos.runnerd", "RunAtLoad": true,
            "KeepAlive": ["SuccessfulExit": false],
            "EnvironmentVariables": ["CAOS_HOST_PROFILES": "xcode:6"],
        ])
        let plist = LaunchAgentPlist(url: url)
        XCTAssertTrue(plist.runAtLoad())
        try plist.setRunAtLoad(false)
        XCTAssertFalse(plist.runAtLoad())

        let after = try XCTUnwrap(
            PropertyListSerialization.propertyList(from: Data(contentsOf: url), options: [], format: nil)
                as? [String: Any])
        XCTAssertEqual(after["Label"] as? String, "com.softmax.caos.runnerd")
        XCTAssertEqual((after["KeepAlive"] as? [String: Any])?["SuccessfulExit"] as? Bool, false)
        XCTAssertEqual(plist.environmentVariables()["CAOS_HOST_PROFILES"], "xcode:6")
    }

    func testMissingPlistBehaviour() {
        let plist = LaunchAgentPlist(url: URL(fileURLWithPath: "/nonexistent/\(UUID().uuidString).plist"))
        XCTAssertFalse(plist.exists)
        XCTAssertFalse(plist.runAtLoad())
        XCTAssertTrue(plist.environmentVariables().isEmpty)
        XCTAssertThrowsError(try plist.setRunAtLoad(true)) {
            XCTAssertEqual($0 as? LaunchAgentPlist.PlistError, .notFound)
        }
    }

    func testMalformedPlistIsReported() throws {
        let url = FileManager.default.temporaryDirectory.appendingPathComponent("\(UUID().uuidString).plist")
        try Data("garbage".utf8).write(to: url)
        XCTAssertThrowsError(try LaunchAgentPlist(url: url).setRunAtLoad(true)) {
            XCTAssertEqual($0 as? LaunchAgentPlist.PlistError, .malformed)
        }
    }
}
