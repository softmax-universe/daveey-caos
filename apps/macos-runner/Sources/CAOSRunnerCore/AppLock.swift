import Foundation

/// Single-instance guard: an exclusive non-blocking `flock` on `app.lock`
/// (design section 2.2). The kernel drops the lock if the process dies, so a
/// crashed `CAOSRunner` never leaves a stale lock behind.
public final class AppLock {
    public enum AcquireResult: Equatable {
        /// This process now owns the lock.
        case acquired
        /// Another live process holds it.
        case heldByOther
    }

    public enum LockError: Error, Equatable {
        case openFailed(Int32)
        case lockFailed(Int32)
    }

    public let path: String
    private var fd: Int32 = -1

    public init(path: String) {
        self.path = path
    }

    deinit { release() }

    public var isHeld: Bool { fd >= 0 }

    /// Tries to take the lock without blocking.
    public func acquire() throws -> AcquireResult {
        if fd >= 0 { return .acquired }
        let directory = (path as NSString).deletingLastPathComponent
        try? FileManager.default.createDirectory(
            atPath: directory, withIntermediateDirectories: true,
            attributes: [.posixPermissions: 0o700])
        let handle = open(path, O_RDWR | O_CREAT | O_CLOEXEC, 0o600)
        guard handle >= 0 else { throw LockError.openFailed(errno) }
        if flock(handle, LOCK_EX | LOCK_NB) == 0 {
            fd = handle
            return .acquired
        }
        let code = errno
        close(handle)
        if code == EWOULDBLOCK { return .heldByOther }
        throw LockError.lockFailed(code)
    }

    /// Unlocks AND closes first, so a process we then ask launchd to start can
    /// take the lock immediately (no deadlock between old and new instance).
    public func release() {
        guard fd >= 0 else { return }
        flock(fd, LOCK_UN)
        close(fd)
        fd = -1
    }
}
