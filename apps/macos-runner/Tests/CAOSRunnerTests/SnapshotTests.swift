import XCTest
@testable import CAOSRunnerCore

final class SnapshotTests: XCTestCase {
    static let fullJSON = #"""
    {
      "pid": 4242, "started_at_unix": 1700000000, "server_url": "caos://example",
      "server_connected": true, "last_poll_error": null, "global_paused": false, "draining": false,
      "profiles": [
        {"name": "xcode", "configured_slots": 6, "paused": false, "preserve_home": false,
         "hmac_required": true, "preflight_state": "ok", "preflight_last_checked_unix": 1700000100,
         "preflight_summary": "passing"},
        {"name": "gui", "configured_slots": 1, "paused": true, "preserve_home": true,
         "hmac_required": true, "preflight_state": "failing", "preflight_summary": "no display"}
      ],
      "active_slots": [
        {"slot_id": 0, "profile": "xcode", "arg_tree": "ef4b7230aaaa", "nonce": "0759e396bbbb",
         "worker_pgid": 999, "started_at_unix": 1700000200, "phase": "running", "cancel_requested": false},
        {"slot_id": 2, "profile": "xcode", "arg_tree": "476953ff", "nonce": "b8492bcf",
         "started_at_unix": 1700000300, "phase": "fetch", "cancel_requested": true}
      ],
      "recent_runs": [
        {"slot_id": 1, "profile": "xcode", "arg_tree": "ef4b7230", "nonce": "n1", "started_at_unix": 1700000000,
         "duration_ms": 14200, "exit_code": 0, "outcome": "ok", "log_tail": "done"},
        {"slot_id": 1, "profile": "xcode", "arg_tree": "39f6cb1b", "nonce": "n2", "started_at_unix": 1700000050,
         "duration_ms": 41800, "exit_code": 65, "outcome": "failed"},
        {"slot_id": 3, "profile": "gui", "arg_tree": "6782bb16", "nonce": "n3", "started_at_unix": 1700000060,
         "duration_ms": 1100, "outcome": "cancelled"},
        {"slot_id": 3, "profile": "gui", "arg_tree": "aaaa1111", "nonce": "n4", "started_at_unix": 1700000070,
         "duration_ms": 10, "outcome": "auth_rejected"}
      ],
      "storage": {"cache_bytes": 2200000000, "free_disk_bytes": 57000000000,
                  "evict_threshold_bytes": 15000000000, "purge_threshold_bytes": 8000000000}
    }
    """#

    func testDecodesFullSnapshot() throws {
        let snap = try JSONDecoder().decode(RunnerSnapshot.self, from: Data(Self.fullJSON.utf8))
        XCTAssertEqual(snap.pid, 4242)
        XCTAssertTrue(snap.serverConnected)
        XCTAssertEqual(snap.profiles.count, 2)
        XCTAssertEqual(snap.totalSlots, 7)
        XCTAssertEqual(snap.activeCount, 2)
        XCTAssertEqual(snap.activeCount(forProfile: "xcode"), 2)
        XCTAssertEqual(snap.activeCount(forProfile: "gui"), 0)
        XCTAssertEqual(snap.activeSlots[0].workerPgid, 999)
        XCTAssertNil(snap.activeSlots[1].workerPgid)
        XCTAssertEqual(snap.activeSlots[1].phase, .fetch)
        XCTAssertTrue(snap.activeSlots[1].cancelRequested)
        XCTAssertEqual(snap.profiles[1].preflightState, .failing)
        XCTAssertEqual(snap.storage?.cacheBytes, 2_200_000_000)
        // failed + auth_rejected count as failures; ok and cancelled do not.
        XCTAssertEqual(snap.failedRunCount, 2)
        XCTAssertEqual(snap.recentRuns[2].outcome, .cancelled)
        XCTAssertEqual(snap.recentRuns[3].outcome, .authRejected)
    }

    func testEmptyObjectDecodesToDefaults() throws {
        let snap = try JSONDecoder().decode(RunnerSnapshot.self, from: Data("{}".utf8))
        XCTAssertFalse(snap.serverConnected)
        XCTAssertTrue(snap.profiles.isEmpty)
        XCTAssertTrue(snap.activeSlots.isEmpty)
        XCTAssertNil(snap.storage)
        XCTAssertEqual(snap.totalSlots, 0)
    }

    func testUnknownEnumValuesDoNotFailDecoding() throws {
        let json = #"""
        {"active_slots":[{"slot_id":1,"profile":"x","phase":"teleporting"}],
         "recent_runs":[{"profile":"x","outcome":"exploded"}],
         "profiles":[{"name":"x","preflight_state":"weird"}]}
        """#
        let snap = try JSONDecoder().decode(RunnerSnapshot.self, from: Data(json.utf8))
        XCTAssertEqual(snap.activeSlots[0].phase, .unknown)
        XCTAssertEqual(snap.recentRuns[0].outcome, .unknown)
        XCTAssertEqual(snap.profiles[0].preflightState, PreflightState.none)
    }

    func testElapsed() {
        let slot = ActiveSlot(slotID: 0, profile: "xcode", startedAtUnix: 1000)
        XCTAssertEqual(slot.elapsed(now: Date(timeIntervalSince1970: 1084)), 84, accuracy: 1e-9)
        XCTAssertEqual(slot.elapsed(now: Date(timeIntervalSince1970: 900)), 0, accuracy: 1e-9)
    }

    func testRunFilter() throws {
        let snap = try JSONDecoder().decode(RunnerSnapshot.self, from: Data(Self.fullJSON.utf8))
        let runs = snap.recentRuns
        XCTAssertEqual(RunFilter().apply(runs).count, 4)
        XCTAssertEqual(RunFilter(profile: "gui").apply(runs).count, 2)
        XCTAssertEqual(RunFilter(outcome: .failed).apply(runs).count, 1)
        XCTAssertEqual(RunFilter(search: "39F6").apply(runs).first?.argTree, "39f6cb1b")
        XCTAssertEqual(RunFilter(search: "n3").apply(runs).count, 1)
        XCTAssertEqual(RunFilter(profile: "gui", outcome: .failed).apply(runs).count, 0)
    }
}
