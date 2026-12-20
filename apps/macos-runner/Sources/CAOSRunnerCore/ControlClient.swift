import Foundation

/// Requests understood by `caos-runnerd`'s control socket (design section 2.4).
/// The wire format is newline-delimited JSON: one request line, one response line.
public enum ControlRequest: Equatable, Sendable {
    case snapshot
    /// `profile == nil` pauses/resumes everything.
    case setPause(profile: String?, paused: Bool)
    case cancelSlot(slotID: UInt32)
    case clearCache
    case recheckPreflight

    public var jsonObject: [String: Any] {
        switch self {
        case .snapshot:
            return ["cmd": "snapshot"]
        case let .setPause(profile, paused):
            let target: Any = profile.map { $0 as Any } ?? NSNull()
            return ["cmd": "set_pause", "profile": target, "paused": paused]
        case let .cancelSlot(slotID):
            return ["cmd": "cancel_slot", "slot_id": slotID]
        case .clearCache:
            return ["cmd": "clear_cache"]
        case .recheckPreflight:
            return ["cmd": "recheck_preflight"]
        }
    }

    /// Encoded request line, including the trailing newline.
    public func encodedLine() throws -> Data {
        var data = try JSONSerialization.data(withJSONObject: jsonObject, options: [.sortedKeys])
        data.append(0x0A)
        return data
    }
}

public enum ControlClientError: Error, Equatable {
    case socketPathTooLong(String)
    case socketCreateFailed(Int32)
    case connectFailed(Int32)
    case writeFailed(Int32)
    case readFailed(Int32)
    case timedOut
    case emptyResponse
    case responseTooLarge
    case daemonError(String)
    case malformedResponse(String)
}

/// Blocking Unix-domain-socket client. Each call opens a fresh connection,
/// sends one request line, reads one response line, and closes. The daemon
/// never holds state per-connection, so this is robust against daemon restarts.
public struct ControlClient: Sendable {
    public let socketPath: String
    public let timeout: TimeInterval
    /// Upper bound on a response line; guards against a runaway peer.
    public let maxResponseBytes: Int

    public init(socketPath: String, timeout: TimeInterval = 3, maxResponseBytes: Int = 8 * 1024 * 1024) {
        self.socketPath = socketPath
        self.timeout = timeout
        self.maxResponseBytes = maxResponseBytes
    }

    public func snapshot() throws -> RunnerSnapshot {
        let line = try send(.snapshot)
        return try ControlClient.decodeSnapshot(line)
    }

    public func setPause(profile: String?, paused: Bool) throws {
        let line = try send(.setPause(profile: profile, paused: paused))
        try ControlClient.checkAck(line)
    }

    public func cancelSlot(_ slotID: UInt32) throws {
        let line = try send(.cancelSlot(slotID: slotID))
        try ControlClient.checkAck(line)
    }

    public func clearCache() throws {
        let line = try send(.clearCache)
        try ControlClient.checkAck(line)
    }

    public func recheckPreflight() throws {
        let line = try send(.recheckPreflight)
        try ControlClient.checkAck(line)
    }

    // MARK: - Response decoding (pure; unit-tested)

    public static func decodeSnapshot(_ line: Data) throws -> RunnerSnapshot {
        try checkAck(line)
        do {
            return try JSONDecoder().decode(RunnerSnapshot.self, from: line)
        } catch {
            throw ControlClientError.malformedResponse("\(error)")
        }
    }

    /// A response is an error iff it carries `"ok": false` (with optional `"error"`)
    /// or a bare `"error"` string. A missing `ok` key is treated as success.
    public static func checkAck(_ line: Data) throws {
        guard !line.isEmpty else { throw ControlClientError.emptyResponse }
        guard let object = try? JSONSerialization.jsonObject(with: line),
            let dict = object as? [String: Any]
        else {
            throw ControlClientError.malformedResponse(String(decoding: line.prefix(200), as: UTF8.self))
        }
        if let ok = dict["ok"] as? Bool, ok == false {
            throw ControlClientError.daemonError((dict["error"] as? String) ?? "request rejected")
        }
        if dict["ok"] == nil, let message = dict["error"] as? String {
            throw ControlClientError.daemonError(message)
        }
    }

    // MARK: - Transport

    public func send(_ request: ControlRequest) throws -> Data {
        let payload = try request.encodedLine()
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { throw ControlClientError.socketCreateFailed(errno) }
        defer { close(fd) }

        // Never die on SIGPIPE if the daemon closes early.
        var one: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))

        var tv = timeval(tv_sec: Int(timeout), tv_usec: Int32((timeout - floor(timeout)) * 1_000_000))
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let capacity = MemoryLayout.size(ofValue: addr.sun_path)
        let pathBytes = Array(socketPath.utf8CString)
        guard pathBytes.count <= capacity else {
            throw ControlClientError.socketPathTooLong(socketPath)
        }
        withUnsafeMutablePointer(to: &addr.sun_path) { ptr in
            ptr.withMemoryRebound(to: CChar.self, capacity: capacity) { dst in
                for (index, byte) in pathBytes.enumerated() { dst[index] = byte }
            }
        }
        let length = socklen_t(MemoryLayout<sockaddr_un>.size)
        let connected = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { connect(fd, $0, length) }
        }
        guard connected == 0 else { throw ControlClientError.connectFailed(errno) }

        try payload.withUnsafeBytes { raw in
            var offset = 0
            while offset < raw.count {
                let n = write(fd, raw.baseAddress!.advanced(by: offset), raw.count - offset)
                if n < 0 {
                    if errno == EINTR { continue }
                    throw ControlClientError.writeFailed(errno)
                }
                offset += n
            }
        }

        var response = Data()
        var buffer = [UInt8](repeating: 0, count: 64 * 1024)
        while true {
            let n = read(fd, &buffer, buffer.count)
            if n < 0 {
                if errno == EINTR { continue }
                if errno == EAGAIN || errno == EWOULDBLOCK { throw ControlClientError.timedOut }
                throw ControlClientError.readFailed(errno)
            }
            if n == 0 { break }
            response.append(buffer, count: n)
            if response.count > maxResponseBytes { throw ControlClientError.responseTooLarge }
            if let newline = response.firstIndex(of: 0x0A) {
                response = response.prefix(upTo: newline)
                return response
            }
        }
        if response.isEmpty { throw ControlClientError.emptyResponse }
        return response
    }
}
