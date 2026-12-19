import XCTest
@testable import CAOSRunnerCore

final class FakeProbe: PermissionProbe, @unchecked Sendable {
    var ax = false, screen = false, fda = false, dev = true
    func accessibilityTrusted() -> Bool { ax }
    func screenRecordingGranted() -> Bool { screen }
    func fullDiskAccessReadable() -> Bool { fda }
    func developerToolsReady() -> Bool { dev }
}

final class PresentationTests: XCTestCase {
    private func snapshot(connected: Bool = true, paused: Bool = false, active: Int = 0) -> RunnerSnapshot {
        RunnerSnapshot(
            serverConnected: connected, globalPaused: paused,
            profiles: [
                ProfileSnapshot(name: "xcode", configuredSlots: 6),
                ProfileSnapshot(name: "gui", configuredSlots: 1),
            ],
            activeSlots: (0..<active).map { ActiveSlot(slotID: UInt32($0), profile: "xcode") })
    }

    // MARK: status

    func testStatusPriority() {
        let s = RunnerSettings()
        XCTAssertEqual(StatusSummary.status(snapshot: nil, settings: s, permissionsNeedAttention: false), .starting)
        XCTAssertEqual(
            StatusSummary.status(snapshot: snapshot(), settings: s, permissionsNeedAttention: false), .idle)
        XCTAssertEqual(
            StatusSummary.status(snapshot: snapshot(active: 2), settings: s, permissionsNeedAttention: false),
            .running(active: 2, total: 7))
        XCTAssertEqual(
            StatusSummary.status(snapshot: snapshot(paused: true, active: 2), settings: s, permissionsNeedAttention: true),
            .paused)
        XCTAssertEqual(
            StatusSummary.status(snapshot: snapshot(connected: false), settings: s, permissionsNeedAttention: true),
            .disconnected)
        XCTAssertEqual(
            StatusSummary.status(snapshot: snapshot(), settings: s, permissionsNeedAttention: true),
            .permissionsNeeded)
        var paused = RunnerSettings()
        paused.globalPaused = true
        XCTAssertEqual(
            StatusSummary.status(snapshot: snapshot(), settings: paused, permissionsNeedAttention: false), .paused)
    }

    func testHeadlineAndMenuBarTitle() {
        XCTAssertEqual(
            StatusSummary.headline(.running(active: 2, total: 7)), "Running · 2 of 7 slots active")
        var s = RunnerSettings()
        XCTAssertEqual(StatusSummary.menuBarTitle(status: .running(active: 2, total: 7), settings: s), "2/7")
        XCTAssertNil(StatusSummary.menuBarTitle(status: .idle, settings: s))
        s.showSlotCountInMenubar = false
        XCTAssertNil(StatusSummary.menuBarTitle(status: .running(active: 2, total: 7), settings: s))
    }

    func testSymbols() {
        XCTAssertEqual(StatusSummary.symbolName(.paused), "pause.circle")
        XCTAssertEqual(StatusSummary.symbolName(.disconnected), "exclamationmark.triangle")
        XCTAssertEqual(StatusSummary.symbolName(.permissionsNeeded), "exclamationmark.triangle")
        XCTAssertNotEqual(StatusSummary.symbolName(.idle), StatusSummary.symbolName(.running(active: 1, total: 1)))
    }

    func testProfileMenuRows() {
        var snap = snapshot(active: 2)
        snap.profiles.append(ProfileSnapshot(name: "iphone-paired", configuredSlots: 1, preflightState: .failing, preflightSummary: "unplugged"))
        snap.profiles.append(ProfileSnapshot(name: "macbook", configuredSlots: 1, paused: true))
        let rows = ProfileMenuRow.rows(snapshot: snap, settings: RunnerSettings())
        XCTAssertEqual(rows.map(\.name), ["xcode", "gui", "iphone-paired", "macbook"])
        XCTAssertEqual(rows.map(\.detail), ["2 / 6 running", "idle", "unplugged", "paused"])
        XCTAssertTrue(ProfileMenuRow.rows(snapshot: nil, settings: RunnerSettings()).isEmpty)

        var userPaused = RunnerSettings()
        userPaused.setPaused(profile: "gui", paused: true)
        XCTAssertEqual(ProfileMenuRow.rows(snapshot: snap, settings: userPaused)[1].detail, "paused")
    }

    // MARK: formatting

    func testDurationFormatting() {
        XCTAssertEqual(Formatting.duration(84), "01:24")
        XCTAssertEqual(Formatting.duration(0), "00:00")
        XCTAssertEqual(Formatting.duration(-5), "00:00")
        XCTAssertEqual(Formatting.duration(3725), "1:02:05")
        XCTAssertEqual(Formatting.runDuration(milliseconds: 14_200), "14.2s")
        XCTAssertEqual(Formatting.runDuration(milliseconds: 65_000), "1m 05s")
    }

    func testRelativeAge() {
        let now = Date(timeIntervalSince1970: 100_000)
        XCTAssertEqual(Formatting.relativeAge(from: 99_990, now: now), "just now")
        XCTAssertEqual(Formatting.relativeAge(from: 100_000 - 120, now: now), "2m ago")
        XCTAssertEqual(Formatting.relativeAge(from: 100_000 - 7200, now: now), "2h ago")
        XCTAssertEqual(Formatting.relativeAge(from: 100_000 - 2 * 86400, now: now), "2d ago")
    }

    func testBytesAndHash() {
        XCTAssertEqual(Formatting.bytes(2_200_000_000), "2.2 GB")
        XCTAssertEqual(Formatting.bytes(57_000_000_000), "57 GB")
        XCTAssertEqual(Formatting.bytes(420_000_000), "420 MB")
        XCTAssertEqual(Formatting.bytes(512), "512 B")
        XCTAssertEqual(Formatting.shortHash("ef4b7230aaaabbbb"), "ef4b7230")
        XCTAssertEqual(Formatting.shortHash("abc"), "abc")
    }

    // MARK: tabs, quit prompt, ps

    func testSidebarTabsAndFilter() {
        XCTAssertEqual(SidebarTab.allCases.map(\.shortcutKey), ["1", "2", "3", "4", "5"])
        XCTAssertEqual(
            SidebarTab.allCases.map(\.title), ["Activity", "Profiles", "Permissions", "General", "Connection"])
        XCTAssertEqual(SidebarTab.filtered(""), SidebarTab.allCases)
        XCTAssertEqual(SidebarTab.filtered("PERM"), [.permissions])
        XCTAssertEqual(SidebarTab.filtered("zzz"), [])
    }

    func testQuitPrompt() {
        XCTAssertNil(QuitPrompt.message(activeJobs: 0))
        XCTAssertEqual(QuitPrompt.message(activeJobs: 1), "1 job is currently running")
        XCTAssertEqual(QuitPrompt.message(activeJobs: 3), "3 jobs are currently running")
    }

    func testPsParsing() {
        let line = " 1234  12.5 430080 /usr/bin/xcodebuild test -scheme Foo"
        let p = LeafProcess.parse(line: line)
        XCTAssertEqual(p?.pid, 1234)
        XCTAssertEqual(p?.cpuPercent, 12.5)
        XCTAssertEqual(p?.rssKB, 430_080)
        XCTAssertEqual(p?.command, "/usr/bin/xcodebuild test -scheme Foo")
        XCTAssertEqual(p?.shortCommand, "xcodebuild test")
        XCTAssertEqual(p?.rssBytes, 430_080 * 1024)
        XCTAssertNil(LeafProcess.parse(line: "garbage"))

        let out = " 100 0.0 1000 /bin/sh -c x\n 101 55.0 2000 swift build\n"
        XCTAssertEqual(LeafProcess.leaf(of: out)?.pid, 101)
        XCTAssertEqual(LeafProcess.leaf(of: out)?.shortCommand, "swift build")
        XCTAssertNil(LeafProcess.leaf(of: ""))
    }

    // MARK: permissions

    func testPermissionsEvaluation() {
        let probe = FakeProbe()
        let evaluator = PermissionsEvaluator(probe: probe)
        var status = evaluator.evaluate()
        XCTAssertEqual(status.grantedCoreCount, 0)
        XCTAssertEqual(status.summary, "0 of 2 core permissions granted")
        XCTAssertEqual(status.missingCore, [.accessibility, .screenRecording])
        XCTAssertEqual(status.state(.automation), .perApp)
        XCTAssertEqual(status.state(.developerTools), .granted)

        probe.ax = true
        status = evaluator.evaluate()
        XCTAssertEqual(status.summary, "1 of 2 core permissions granted")
        XCTAssertEqual(status.missingCore, [.screenRecording])

        probe.screen = true
        status = evaluator.evaluate()
        XCTAssertEqual(status.summary, "2 of 2 core permissions granted")
        XCTAssertTrue(status.missingCore.isEmpty)
        // FDA being absent never counts against the core summary.
        XCTAssertEqual(status.state(.fullDiskAccess), .notGranted)
    }

    func testOnlyAccessibilityAndScreenRecordingAreCore() {
        XCTAssertEqual(PermissionKind.allCases.filter(\.isCore), [.accessibility, .screenRecording])
        XCTAssertTrue(PermissionKind.fullDiskAccess.isOptional)
        XCTAssertEqual(PermissionStatus.coreTotal, 2)
    }

    func testSettingsDeepLinks() {
        XCTAssertEqual(
            PermissionKind.accessibility.settingsURL?.absoluteString,
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        XCTAssertTrue(PermissionKind.screenRecording.settingsURL?.absoluteString.hasSuffix("Privacy_ScreenCapture") == true)
        XCTAssertTrue(PermissionKind.automation.settingsURL?.absoluteString.hasSuffix("Privacy_Automation") == true)
        XCTAssertTrue(PermissionKind.fullDiskAccess.settingsURL?.absoluteString.hasSuffix("Privacy_AllFiles") == true)
        XCTAssertNil(PermissionKind.developerTools.settingsURL)
    }

    func testNeedsAttentionOnlyForUnpausedGuiProfiles() {
        let missing = PermissionStatus(states: [.accessibility: .notGranted, .screenRecording: .granted])
        let granted = PermissionStatus(states: [.accessibility: .granted, .screenRecording: .granted])
        let gui = ProfileSnapshot(name: "gui", configuredSlots: 1)
        let xcode = ProfileSnapshot(name: "xcode", configuredSlots: 6)
        let settings = RunnerSettings()

        XCTAssertTrue(missing.needsAttention(profiles: [xcode, gui], settings: settings))
        XCTAssertFalse(granted.needsAttention(profiles: [xcode, gui], settings: settings))
        XCTAssertFalse(missing.needsAttention(profiles: [xcode], settings: settings), "no GUI profile configured")

        var pausedByUser = RunnerSettings()
        pausedByUser.setPaused(profile: "gui", paused: true)
        XCTAssertFalse(missing.needsAttention(profiles: [gui], settings: pausedByUser))
        var pausedByDaemon = gui
        pausedByDaemon.paused = true
        XCTAssertFalse(missing.needsAttention(profiles: [pausedByDaemon], settings: settings))
        XCTAssertTrue(
            missing.needsAttention(profiles: [ProfileSnapshot(name: "macbook", configuredSlots: 1)], settings: settings))
    }
}
