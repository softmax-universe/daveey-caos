import AppKit
import ApplicationServices
import CAOSRunnerCore
import CoreGraphics
import Foundation
import ScreenCaptureKit

/// Real TCC probes. All of these are non-prompting.
struct SystemPermissionProbe: PermissionProbe {
    func accessibilityTrusted() -> Bool {
        AXIsProcessTrusted()
    }

    func screenRecordingGranted() -> Bool {
        CGPreflightScreenCaptureAccess()
    }

    /// Full Disk Access has no API; the standard non-prompting probe is whether
    /// the user TCC database is readable.
    func fullDiskAccessReadable() -> Bool {
        let path = (NSHomeDirectory() as NSString)
            .appendingPathComponent("Library/Application Support/com.apple.TCC/TCC.db")
        return access(path, R_OK) == 0
    }

    func developerToolsReady() -> Bool {
        func succeeds(_ exe: String, _ args: [String]) -> Bool {
            let p = Process()
            p.executableURL = URL(fileURLWithPath: exe)
            p.arguments = args
            p.standardOutput = FileHandle.nullDevice
            p.standardError = FileHandle.nullDevice
            do { try p.run() } catch { return false }
            p.waitUntilExit()
            return p.terminationStatus == 0
        }
        return succeeds("/usr/bin/xcrun", ["--find", "xcodebuild"])
    }
}

/// Polls permission state and publishes changes. Grants made in System Settings
/// can't be observed by notification, so we re-check on a timer and whenever the
/// app becomes active (the user returning from System Settings).
@MainActor
final class PermissionsMonitor: ObservableObject {
    @Published private(set) var status = PermissionStatus()

    private let evaluator: PermissionsEvaluator
    private var timer: Timer?
    private var activationObserver: NSObjectProtocol?

    init(probe: PermissionProbe = SystemPermissionProbe()) {
        self.evaluator = PermissionsEvaluator(probe: probe)
        refresh()
    }

    func start(interval: TimeInterval = 3) {
        stop()
        refresh()
        timer = Timer.scheduledTimer(withTimeInterval: interval, repeats: true) { [weak self] _ in
            Task { @MainActor in self?.refresh() }
        }
        activationObserver = NotificationCenter.default.addObserver(
            forName: NSApplication.didBecomeActiveNotification, object: nil, queue: .main
        ) { [weak self] _ in
            Task { @MainActor in self?.refresh() }
        }
    }

    func stop() {
        timer?.invalidate()
        timer = nil
        if let activationObserver { NotificationCenter.default.removeObserver(activationObserver) }
        activationObserver = nil
    }

    func refresh() {
        let fresh = evaluator.evaluate()
        if fresh != status { status = fresh }
    }

    // MARK: requests

    /// Triggers the system prompt (Accessibility / Screen Recording) or opens the
    /// matching Privacy pane, so the app appears in the list to be enabled.
    func requestAccess(_ kind: PermissionKind) {
        switch kind {
        case .accessibility:
            let key = kCGPromptKey()
            _ = AXIsProcessTrustedWithOptions([key: true] as CFDictionary)
        case .screenRecording:
            _ = CGRequestScreenCaptureAccess()
            // On macOS 15+, CGRequestScreenCaptureAccess alone may not register the
            // app in Screen & System Audio Recording; querying SCShareableContent
            // forces TCC to add the entry so the toggle appears in System Settings.
            SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: true) { _, _ in }
        case .automation, .fullDiskAccess, .developerTools:
            break
        }
        openSettings(kind)
    }

    func openSettings(_ kind: PermissionKind) {
        if let url = kind.settingsURL { NSWorkspace.shared.open(url) }
    }

    func revealAppInFinder() {
        NSWorkspace.shared.activateFileViewerSelecting([Bundle.main.bundleURL])
    }

    /// "Grant Missing Permissions": prompts for every missing core permission.
    func grantMissing() {
        for kind in status.missingCore { requestAccess(kind) }
    }

    private func kCGPromptKey() -> String {
        // `kAXTrustedCheckOptionPrompt` is a CFString global that Swift 6 flags as
        // non-Sendable; its documented value is a stable string.
        "AXTrustedCheckOptionPrompt"
    }
}
