import XCTest
@testable import CAOSRunnerCore

final class SettingsTests: XCTestCase {
    private func tempPaths() -> RunnerPaths {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("caos-runner-tests-\(UUID().uuidString)", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return RunnerPaths(home: dir)
    }

    func testDefaultsMatchSpec() {
        let s = RunnerSettings()
        XCTAssertTrue(s.pausedProfiles.isEmpty)
        XCTAssertFalse(s.globalPaused)
        XCTAssertTrue(s.allowScreenCapture)
        XCTAssertTrue(s.allowAXActions)
        XCTAssertTrue(s.keepAwakeWhileRunning)
        XCTAssertFalse(s.autoPauseOnBattery)
        XCTAssertTrue(s.showSlotCountInMenubar)
        XCTAssertEqual(s.appearance, .system)
        XCTAssertEqual(s.textScale, .standard)
    }

    func testMissingFileLoadsDefaults() {
        let store = SettingsStore(paths: tempPaths())
        XCTAssertEqual(store.load(), RunnerSettings())
    }

    func testSaveLoadRoundTripAndPermissions() throws {
        let paths = tempPaths()
        let store = SettingsStore(paths: paths)
        var s = RunnerSettings()
        s.pausedProfiles = ["gui", "macbook"]
        s.globalPaused = true
        s.allowScreenCapture = false
        s.allowAXActions = false
        s.appearance = .dark
        s.textScale = .largest
        try store.save(s)
        XCTAssertEqual(store.load(), s)

        let attrs = try FileManager.default.attributesOfItem(atPath: paths.settingsFile.path)
        XCTAssertEqual((attrs[.posixPermissions] as? NSNumber)?.intValue, 0o600)
        let dirAttrs = try FileManager.default.attributesOfItem(atPath: paths.supportDirectory.path)
        XCTAssertEqual((dirAttrs[.posixPermissions] as? NSNumber)?.intValue, 0o700)
    }

    func testWireKeysAreSharedWithCaosAx() throws {
        var s = RunnerSettings()
        s.allowScreenCapture = false
        s.allowAXActions = false
        let data = try JSONEncoder().encode(s)
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        // caos-ax reads exactly these keys from settings.json.
        XCTAssertEqual(object["allow_screen_capture"] as? Bool, false)
        XCTAssertEqual(object["allow_ax_actions"] as? Bool, false)
        XCTAssertNotNil(object["paused_profiles"])
        XCTAssertEqual(object["appearance"] as? String, "System")
        XCTAssertEqual(object["text_scale"] as? Double, 1.0)
    }

    func testPartialFileKeepsDefaultsForMissingKeys() throws {
        let paths = tempPaths()
        try FileManager.default.createDirectory(at: paths.supportDirectory, withIntermediateDirectories: true)
        try Data(#"{"allow_screen_capture": false}"#.utf8).write(to: paths.settingsFile)
        let loaded = SettingsStore(paths: paths).load()
        XCTAssertFalse(loaded.allowScreenCapture)
        XCTAssertTrue(loaded.allowAXActions)
        XCTAssertTrue(loaded.keepAwakeWhileRunning)
    }

    func testWrongTypeForOneKeyDoesNotLoseOthers() throws {
        let paths = tempPaths()
        try FileManager.default.createDirectory(at: paths.supportDirectory, withIntermediateDirectories: true)
        try Data(#"{"allow_ax_actions": "nope", "global_paused": true, "appearance": "Sepia"}"#.utf8)
            .write(to: paths.settingsFile)
        let loaded = SettingsStore(paths: paths).load()
        XCTAssertTrue(loaded.allowAXActions, "wrong type falls back to default")
        XCTAssertTrue(loaded.globalPaused)
        XCTAssertEqual(loaded.appearance, .system, "unknown appearance falls back to default")
    }

    func testSavePreservesUnknownKeysFromOtherTools() throws {
        let paths = tempPaths()
        try FileManager.default.createDirectory(at: paths.supportDirectory, withIntermediateDirectories: true)
        try Data(#"{"future_key": {"a": 1}, "global_paused": false}"#.utf8).write(to: paths.settingsFile)
        let store = SettingsStore(paths: paths)
        var s = store.load()
        s.globalPaused = true
        try store.save(s)
        let data = try Data(contentsOf: paths.settingsFile)
        let object = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        XCTAssertNotNil(object["future_key"], "keys we do not model survive a save")
        XCTAssertEqual(object["global_paused"] as? Bool, true)
        XCTAssertEqual(store.load(), s)
    }

    func testGarbageFileLoadsDefaults() throws {
        let paths = tempPaths()
        try FileManager.default.createDirectory(at: paths.supportDirectory, withIntermediateDirectories: true)
        try Data("not json".utf8).write(to: paths.settingsFile)
        XCTAssertEqual(SettingsStore(paths: paths).load(), RunnerSettings())
    }

    func testSetPausedKeepsSortedUniqueList() {
        var s = RunnerSettings()
        s.setPaused(profile: "gui", paused: true)
        s.setPaused(profile: "gui", paused: true)
        s.setPaused(profile: "android", paused: true)
        XCTAssertEqual(s.pausedProfiles, ["android", "gui"])
        s.setPaused(profile: "android", paused: false)
        XCTAssertEqual(s.pausedProfiles, ["gui"])
        XCTAssertTrue(s.isPaused(profile: "gui"))
        XCTAssertFalse(s.isPaused(profile: "xcode"))
        s.globalPaused = true
        XCTAssertTrue(s.isPaused(profile: "xcode"))
    }

    func testPathsLayout() {
        let home = URL(fileURLWithPath: "/Users/test", isDirectory: true)
        let p = RunnerPaths(home: home)
        XCTAssertEqual(p.settingsFile.path, "/Users/test/Library/Application Support/caos-runnerd/settings.json")
        XCTAssertEqual(p.appLockFile.path, "/Users/test/Library/Application Support/caos-runnerd/app.lock")
        XCTAssertEqual(p.controlSocket.path, "/Users/test/Library/Application Support/caos-runnerd/control.sock")
        XCTAssertEqual(p.launchAgentPlist.path, "/Users/test/Library/LaunchAgents/com.softmax.caos.runnerd.plist")
    }

    func testIdentifiersUseSoftmaxNamespace() {
        XCTAssertEqual(RunnerIdentifiers.bundleID, "com.softmax.caos.runner.macos")
        XCTAssertEqual(RunnerIdentifiers.daemonLabel, "com.softmax.caos.runnerd")
        XCTAssertFalse(RunnerIdentifiers.bundleID.contains("athena"))
        XCTAssertFalse(RunnerIdentifiers.daemonLabel.contains("athena"))
        XCTAssertFalse(RunnerIdentifiers.activateNotification.contains("athena"))
    }
}
