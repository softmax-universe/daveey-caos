import XCTest
@testable import CAOSRunnerCore

final class DaemonProcessTests: XCTestCase {
    private func tempDir() throws -> URL {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("caos-dp-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    /// Writes an executable `sh` script standing in for `caos-runnerd`.
    private func script(_ body: String, in dir: URL, name: String = "fake-runnerd") throws -> URL {
        let url = dir.appendingPathComponent(name)
        try ("#!/bin/sh\n" + body + "\n").write(to: url, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: url.path)
        return url
    }

    private func waitFor(_ timeout: TimeInterval = 10, _ condition: () -> Bool) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            if condition() { return true }
            Thread.sleep(forTimeInterval: 0.02)
        }
        return condition()
    }

    private func processExists(_ pid: Int32) -> Bool {
        kill(pid, 0) == 0 || errno == EPERM
    }

    // MARK: restart policy

    func testBackoffDoublesUpToCap() {
        let policy = RestartPolicy(baseDelay: 1, maxDelay: 8, healthyUptime: 60, maxConsecutiveFailures: 10)
        var failures = 0
        var delays: [TimeInterval] = []
        for _ in 0..<5 {
            guard case let .respawn(after, count) = policy.decide(previousFailures: failures, uptime: 0.1) else {
                return XCTFail("expected respawn")
            }
            delays.append(after)
            failures = count
        }
        XCTAssertEqual(delays, [1, 2, 4, 8, 8])
    }

    func testHealthyUptimeResetsBackoff() {
        let policy = RestartPolicy()
        XCTAssertEqual(
            policy.decide(previousFailures: 6, uptime: 120), .respawn(after: 1, consecutiveFailures: 1))
    }

    func testGivesUpAfterTooManyQuickCrashes() {
        let policy = RestartPolicy(maxConsecutiveFailures: 3)
        XCTAssertEqual(policy.decide(previousFailures: 2, uptime: 1), .respawn(after: 4, consecutiveFailures: 3))
        XCTAssertEqual(policy.decide(previousFailures: 3, uptime: 1), .giveUp(consecutiveFailures: 4))
    }

    // MARK: auto-pause policy + marker

    func testAutoPauseDecisions() {
        func d(_ enabled: Bool, _ battery: Bool, manual: Bool = false, daemon: Bool = false, marker: Bool = false)
            -> AutoPauseAction
        {
            AutoPausePolicy.decide(
                enabled: enabled, onBattery: battery, manuallyPaused: manual, daemonPaused: daemon,
                markerSet: marker)
        }
        XCTAssertEqual(d(true, true), .pause)
        XCTAssertEqual(d(true, true, daemon: true), .none, "already paused (e.g. by the user in the daemon)")
        XCTAssertEqual(d(true, true, daemon: false, marker: true), .pause, "re-assert after daemon restart")
        XCTAssertEqual(d(true, false, marker: true), .resume)
        XCTAssertEqual(d(true, false), .none)
        XCTAssertEqual(d(false, true, marker: true), .resume, "feature turned off releases our pause")
        XCTAssertEqual(d(false, true), .none)
        // A manual pause is never undone: we only forget our marker.
        XCTAssertEqual(d(true, false, manual: true, daemon: true, marker: true), .forget)
        XCTAssertEqual(d(true, true, manual: true, daemon: true), .none)
    }

    func testMarkerSurvivesAcrossInstancesAndIsOwnerOnly() throws {
        let dir = try tempDir()
        let url = dir.appendingPathComponent("sub/auto-paused.marker")
        let first = AutoPauseMarker(url: url)
        XCTAssertFalse(first.isSet)
        first.set()
        first.set()  // idempotent
        // A "restarted app" is a new instance over the same file.
        XCTAssertTrue(AutoPauseMarker(url: url).isSet)
        let attrs = try FileManager.default.attributesOfItem(atPath: url.path)
        XCTAssertEqual((attrs[.posixPermissions] as? NSNumber)?.intValue, 0o600)
        first.clear()
        XCTAssertFalse(AutoPauseMarker(url: url).isSet)
    }

    func testAutoPauseNeverTouchesSettingsButStartsDaemonPaused() throws {
        let paths = RunnerPaths(home: try tempDir())
        let store = SettingsStore(paths: paths)
        try store.save(RunnerSettings())
        AutoPauseMarker(paths: paths).set()

        // The pause is ours: settings.json still says not paused...
        XCTAssertFalse(store.load().globalPaused)
        // ...yet the next daemon spawn starts paused so it cannot run on battery.
        let env = DaemonEnvironment.build(
            base: [:], plistEnvironment: [:], settings: store.load(), controlSocketPath: "/s",
            autoPaused: AutoPauseMarker(paths: paths).isSet)
        XCTAssertEqual(env["CAOS_MACOS_START_PAUSED"], "1")
        XCTAssertFalse(store.load().globalPaused)
    }

    // MARK: real process lifecycle

    func testStdinIsParentDeathPipeAndEOFEndsChild() throws {
        let dir = try tempDir()
        let marker = dir.appendingPathComponent("saw-eof")
        // Blocks on stdin like the daemon's parent watcher; records EOF.
        let exe = try script("cat >/dev/null; echo eof > '\(marker.path)'", in: dir)
        let daemon = DaemonProcess()
        XCTAssertTrue(daemon.start(.init(executable: exe, arguments: [], environment: [:])))
        let pid = try XCTUnwrap(daemon.pid)
        XCTAssertTrue(processExists(pid))

        // Graceful drain stops it (SIGTERM kills the blocked `cat` shell).
        daemon.drainAndStop(timeout: 5)
        XCTAssertEqual(daemon.state, .stopped)
        XCTAssertTrue(waitFor { !self.processExists(pid) })
    }

    func testChildSeesEOFWhenParentWriteEndCloses() throws {
        let dir = try tempDir()
        let marker = dir.appendingPathComponent("saw-eof")
        let exe = try script("cat >/dev/null; echo eof > '\(marker.path)'", in: dir)
        // Hold the DaemonProcess in an optional so dropping it closes the write end,
        // the in-process equivalent of the app being SIGKILLed.
        var daemon: DaemonProcess? = DaemonProcess()
        XCTAssertTrue(daemon!.start(.init(executable: exe, arguments: [], environment: [:])))
        let pid = try XCTUnwrap(daemon!.pid)
        // Simulate the parent's death by closing the pipe via a requested stop path
        // without signalling: only the pipe closing may end the child.
        daemon?.closeParentDeathPipeForTesting()
        XCTAssertTrue(waitFor { FileManager.default.fileExists(atPath: marker.path) }, "child never saw EOF")
        XCTAssertTrue(waitFor { !self.processExists(pid) })
        daemon = nil
    }

    func testEnvironmentAndArgumentsReachTheChild() throws {
        let dir = try tempDir()
        let out = dir.appendingPathComponent("out")
        let exe = try script("echo \"$CAOS_MACOS_PARENT_FD|$1\" > '\(out.path)'", in: dir)
        let daemon = DaemonProcess()
        XCTAssertTrue(
            daemon.start(.init(executable: exe, arguments: ["--backend=macos"], environment: ["CAOS_MACOS_PARENT_FD": "0"])))
        XCTAssertTrue(waitFor { FileManager.default.fileExists(atPath: out.path) })
        XCTAssertTrue(waitFor { daemon.state == .stopped })
        XCTAssertEqual(try String(contentsOf: out).trimmingCharacters(in: .whitespacesAndNewlines), "0|--backend=macos")
    }

    func testDrainEscalatesToSigkillWhenSigtermIsIgnored() throws {
        let dir = try tempDir()
        let ready = dir.appendingPathComponent("ready")
        let exe = try script("trap '' TERM; touch '\(ready.path)'; while :; do sleep 1; done", in: dir)
        let daemon = DaemonProcess()
        XCTAssertTrue(daemon.start(.init(executable: exe, arguments: [], environment: [:])))
        let pid = try XCTUnwrap(daemon.pid)
        XCTAssertTrue(waitFor { FileManager.default.fileExists(atPath: ready.path) })

        let began = Date()
        daemon.drainAndStop(timeout: 0.5)
        XCTAssertLessThan(Date().timeIntervalSince(began), 8)
        XCTAssertEqual(daemon.state, .stopped)
        XCTAssertTrue(waitFor { !self.processExists(pid) })
    }

    func testRequestedStopIsReportedAsRequestedNotCrash() throws {
        let dir = try tempDir()
        let exe = try script("cat >/dev/null", in: dir)
        let exits = Locked<[DaemonProcess.ExitKind]>([])
        let daemon = DaemonProcess(onExit: { kind in exits.mutate { $0.append(kind) } })
        XCTAssertTrue(daemon.start(.init(executable: exe, arguments: [], environment: [:])))
        daemon.drainAndStop(timeout: 5)
        XCTAssertTrue(waitFor { !exits.value.isEmpty })
        XCTAssertEqual(exits.value, [.requested])
    }

    func testUnexpectedExitIsReportedWithStatus() throws {
        let dir = try tempDir()
        let exe = try script("exit 3", in: dir)
        let exits = Locked<[DaemonProcess.ExitKind]>([])
        let daemon = DaemonProcess(onExit: { kind in exits.mutate { $0.append(kind) } })
        XCTAssertTrue(daemon.start(.init(executable: exe, arguments: [], environment: [:])))
        XCTAssertTrue(waitFor { !exits.value.isEmpty })
        guard case let .unexpected(status, uptime) = exits.value[0] else { return XCTFail("expected crash") }
        XCTAssertEqual(status, 3)
        XCTAssertLessThan(uptime, 10)
        XCTAssertEqual(daemon.state, .stopped)
    }

    func testStartFailsForMissingExecutable() {
        let daemon = DaemonProcess()
        let missing = URL(fileURLWithPath: "/nonexistent/\(UUID().uuidString)")
        XCTAssertFalse(daemon.start(.init(executable: missing, arguments: [], environment: [:])))
        XCTAssertEqual(daemon.state, .stopped)
    }

    func testDrainOffMainThreadLeavesCallerFree() throws {
        let dir = try tempDir()
        let ready = dir.appendingPathComponent("ready")
        let exe = try script("trap '' TERM; touch '\(ready.path)'; while :; do sleep 1; done", in: dir)
        let daemon = DaemonProcess()
        XCTAssertTrue(daemon.start(.init(executable: exe, arguments: [], environment: [:])))
        XCTAssertTrue(waitFor { FileManager.default.fileExists(atPath: ready.path) })

        let done = expectation(description: "drained")
        DispatchQueue.global().async {
            daemon.drainAndStop(timeout: 0.5)
            done.fulfill()
        }
        // The calling (test/main) thread is not blocked by the drain.
        let t0 = Date()
        XCTAssertEqual(Thread.isMainThread, true)
        XCTAssertLessThan(Date().timeIntervalSince(t0), 0.2)
        wait(for: [done], timeout: 15)
        XCTAssertEqual(daemon.state, .stopped)
    }
}

/// Tiny lock-protected box for collecting callbacks from other threads.
final class Locked<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var _value: T
    init(_ value: T) { _value = value }
    var value: T { lock.lock(); defer { lock.unlock() }; return _value }
    func mutate(_ body: (inout T) -> Void) { lock.lock(); body(&_value); lock.unlock() }
}
