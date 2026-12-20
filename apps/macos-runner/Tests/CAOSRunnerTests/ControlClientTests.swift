import XCTest
@testable import CAOSRunnerCore

/// A one-shot-per-connection newline-JSON server on a real Unix socket, so the
/// client's actual transport is exercised (not just its decoding).
final class FakeControlServer {
    let path: String
    private var listenFD: Int32 = -1
    private let queue = DispatchQueue(label: "fake-control-server")
    private let lock = NSLock()
    private var received: [String] = []
    private let responder: (String) -> Data?

    var requests: [String] {
        lock.lock(); defer { lock.unlock() }
        return received
    }

    /// `responder` returns the response bytes (newline appended if missing) or
    /// nil to close the connection without answering.
    init(responder: @escaping (String) -> Data?) throws {
        // sun_path is ~104 bytes on macOS; keep it short under /tmp.
        self.path = "/tmp/caos-\(UInt32.random(in: 0...UInt32.max)).sock"
        self.responder = responder
        unlink(path)
        listenFD = socket(AF_UNIX, SOCK_STREAM, 0)
        guard listenFD >= 0 else { throw NSError(domain: "fake", code: Int(errno)) }
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let cap = MemoryLayout.size(ofValue: addr.sun_path)
        let bytes = Array(path.utf8CString)
        withUnsafeMutablePointer(to: &addr.sun_path) { ptr in
            ptr.withMemoryRebound(to: CChar.self, capacity: cap) { dst in
                for (i, b) in bytes.enumerated() { dst[i] = b }
            }
        }
        let len = socklen_t(MemoryLayout<sockaddr_un>.size)
        let rc = withUnsafePointer(to: &addr) { p in
            p.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(listenFD, $0, len) }
        }
        guard rc == 0, listen(listenFD, 8) == 0 else { throw NSError(domain: "fake", code: Int(errno)) }
        queue.async { [weak self] in self?.acceptLoop() }
    }

    deinit { stop() }

    func stop() {
        if listenFD >= 0 { close(listenFD); listenFD = -1 }
        unlink(path)
    }

    private func acceptLoop() {
        while true {
            let fd = accept(listenFD, nil, nil)
            if fd < 0 { return }
            var line = Data()
            var byte: UInt8 = 0
            while read(fd, &byte, 1) == 1 {
                if byte == 0x0A { break }
                line.append(byte)
            }
            let text = String(decoding: line, as: UTF8.self)
            lock.lock(); received.append(text); lock.unlock()
            if var reply = responder(text) {
                if reply.last != 0x0A { reply.append(0x0A) }
                reply.withUnsafeBytes { _ = write(fd, $0.baseAddress, $0.count) }
            }
            close(fd)
        }
    }
}

final class ControlClientTests: XCTestCase {
    func testRequestEncoding() throws {
        func object(_ r: ControlRequest) throws -> [String: Any] {
            let line = try r.encodedLine()
            XCTAssertEqual(line.last, 0x0A)
            return try XCTUnwrap(JSONSerialization.jsonObject(with: line.dropLast()) as? [String: Any])
        }
        XCTAssertEqual(try object(.snapshot)["cmd"] as? String, "snapshot")

        let pauseOne = try object(.setPause(profile: "gui", paused: true))
        XCTAssertEqual(pauseOne["cmd"] as? String, "set_pause")
        XCTAssertEqual(pauseOne["profile"] as? String, "gui")
        XCTAssertEqual(pauseOne["paused"] as? Bool, true)

        let pauseAll = try object(.setPause(profile: nil, paused: false))
        XCTAssertTrue(pauseAll["profile"] is NSNull, "nil profile means all profiles")
        XCTAssertEqual(pauseAll["paused"] as? Bool, false)

        let cancel = try object(.cancelSlot(slotID: 7))
        XCTAssertEqual(cancel["cmd"] as? String, "cancel_slot")
        XCTAssertEqual(cancel["slot_id"] as? Int, 7)

        XCTAssertEqual(try object(.clearCache)["cmd"] as? String, "clear_cache")
        XCTAssertEqual(try object(.recheckPreflight)["cmd"] as? String, "recheck_preflight")
    }

    func testSnapshotOverRealSocket() throws {
        let server = try FakeControlServer { _ in Data(SnapshotTests.fullJSON.utf8.filter { $0 != 0x0A }) }
        defer { server.stop() }
        let snap = try ControlClient(socketPath: server.path).snapshot()
        XCTAssertEqual(snap.pid, 4242)
        XCTAssertEqual(snap.activeCount, 2)
        XCTAssertEqual(server.requests, [#"{"cmd":"snapshot"}"#])
    }

    func testSetPauseCancelClearAckOverRealSocket() throws {
        let server = try FakeControlServer { _ in Data(#"{"ok":true}"#.utf8) }
        defer { server.stop() }
        let client = ControlClient(socketPath: server.path)
        try client.setPause(profile: "gui", paused: true)
        try client.cancelSlot(3)
        try client.clearCache()
        try client.recheckPreflight()
        XCTAssertEqual(server.requests.count, 4)
        XCTAssertTrue(server.requests[0].contains(#""cmd":"set_pause""#))
        XCTAssertTrue(server.requests[1].contains(#""slot_id":3"#))
        XCTAssertTrue(server.requests[2].contains(#""cmd":"clear_cache""#))
    }

    func testDaemonErrorIsSurfaced() throws {
        let server = try FakeControlServer { _ in Data(#"{"ok":false,"error":"no such slot"}"#.utf8) }
        defer { server.stop() }
        XCTAssertThrowsError(try ControlClient(socketPath: server.path).cancelSlot(99)) { error in
            XCTAssertEqual(error as? ControlClientError, .daemonError("no such slot"))
        }
    }

    func testConnectFailsWhenNothingListening() {
        let client = ControlClient(socketPath: "/tmp/caos-does-not-exist-\(UUID().uuidString.prefix(8)).sock")
        XCTAssertThrowsError(try client.snapshot()) { error in
            guard case .connectFailed = error as? ControlClientError else {
                return XCTFail("expected connectFailed, got \(error)")
            }
        }
    }

    func testSocketPathTooLongIsRejected() {
        let client = ControlClient(socketPath: "/tmp/" + String(repeating: "a", count: 200))
        XCTAssertThrowsError(try client.snapshot()) { error in
            guard case .socketPathTooLong = error as? ControlClientError else {
                return XCTFail("expected socketPathTooLong, got \(error)")
            }
        }
    }

    func testClosedWithoutReplyIsEmptyResponse() throws {
        let server = try FakeControlServer { _ in nil }
        defer { server.stop() }
        XCTAssertThrowsError(try ControlClient(socketPath: server.path).snapshot()) { error in
            XCTAssertEqual(error as? ControlClientError, .emptyResponse)
        }
    }

    func testCheckAckClassification() {
        XCTAssertNoThrow(try ControlClient.checkAck(Data(#"{"ok":true}"#.utf8)))
        XCTAssertNoThrow(try ControlClient.checkAck(Data(#"{"anything":1}"#.utf8)))
        XCTAssertThrowsError(try ControlClient.checkAck(Data(#"{"error":"boom"}"#.utf8))) {
            XCTAssertEqual($0 as? ControlClientError, .daemonError("boom"))
        }
        XCTAssertThrowsError(try ControlClient.checkAck(Data(#"{"ok":false}"#.utf8))) {
            XCTAssertEqual($0 as? ControlClientError, .daemonError("request rejected"))
        }
        XCTAssertThrowsError(try ControlClient.checkAck(Data("nope".utf8)))
        XCTAssertThrowsError(try ControlClient.checkAck(Data())) {
            XCTAssertEqual($0 as? ControlClientError, .emptyResponse)
        }
    }
}
