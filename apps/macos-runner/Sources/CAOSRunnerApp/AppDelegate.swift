import AppKit
import CAOSRunnerCore
import SwiftUI

/// Drives the launch policy (design section 2.2), quit flow, and windows.
@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    static weak var shared: AppDelegate?

    private let paths = RunnerPaths.current()
    private lazy var appLock = AppLock(path: paths.appLockFile.path)
    private(set) var model: AppModel!
    private var statusMenu: StatusBarMenu?
    private var window: NSWindow?
    private var signals: SignalForwarder?
    private var activateObserver: NSObjectProtocol?
    private var windowObservers: [NSObjectProtocol] = []
    private var terminating = false

    // MARK: launch

    func applicationDidFinishLaunching(_ notification: Notification) {
        AppDelegate.shared = self
        NSApp.setActivationPolicy(.accessory)  // LSUIElement behaviour for `swift run` too.

        let env = ProcessInfo.processInfo.environment
        // Fail closed: if the single-instance lock cannot be taken or inspected,
        // running anyway could start a duplicate daemon.
        let lockResult: AppLock.AcquireResult
        do {
            lockResult = try appLock.acquire()
        } catch {
            NSLog("CAOS Runner: cannot acquire app.lock (\(error)); exiting")
            exit(1)
        }
        let facts = LaunchFacts(
            lockHeldByOther: lockResult == .heldByOther,
            hasHostProfilesEnv: DaemonEnvironment.hasHostProfiles(env),
            // Only worth a launchctl round trip when we aren't already launchd-spawned.
            launchAgentLoaded: lockResult == .acquired && !DaemonEnvironment.hasHostProfiles(env)
                ? Launchd.isLoaded() : false)

        switch LaunchPlan.decide(facts) {
        case .activateExistingAndExit:
            DistributedNotificationCenter.default().postNotificationName(
                Notification.Name(RunnerIdentifiers.activateNotification), object: nil,
                userInfo: nil, deliverImmediately: true)
            exit(0)
        case .handOffToLaunchd:
            // Unlock + close FIRST so the launchd-spawned instance can take the lock.
            appLock.release()
            // If launchd cannot start the job, fall back to running here so the
            // user is never left with no runner and a silent exit 0.
            if Launchd.kickstart(killExisting: false) { exit(0) }
            if (try? appLock.acquire()) == .acquired {
                runSupervisor(baseEnvironment: env, loadPlistEnvironment: true)
            } else {
                exit(0)  // someone else took the lock in the meantime
            }
        case let .runSupervisor(loadPlist):
            runSupervisor(baseEnvironment: env, loadPlistEnvironment: loadPlist)
        }
    }

    private func runSupervisor(baseEnvironment: [String: String], loadPlistEnvironment: Bool) {
        let model = AppModel(paths: paths)
        self.model = model

        var environment = baseEnvironment
        if loadPlistEnvironment {
            for (key, value) in LaunchAgentPlist(url: paths.launchAgentPlist).environmentVariables()
            where environment[key] == nil { environment[key] = value }
        }

        statusMenu = StatusBarMenu(
            model: model,
            actions: .init(
                showActivity: { [weak self] in self?.show(.activity) },
                showSettings: { [weak self] in self?.show(self?.model.selectedTab ?? .activity) },
                showPermissions: { [weak self] in self?.show(.permissions) },
                showAbout: { [weak self] in self?.showAbout() },
                quit: { [weak self] in self?.requestQuit() }))

        signals = SignalForwarder { [weak self] in self?.quitNow() }
        activateObserver = DistributedNotificationCenter.default().addObserver(
            forName: Notification.Name(RunnerIdentifiers.activateNotification), object: nil, queue: .main
        ) { [weak self] _ in
            Task { @MainActor in self?.show(self?.model.selectedTab ?? .activity) }
        }

        // The daemon kept crashing: exit non-zero so launchd's
        // `KeepAlive { SuccessfulExit: false }` restarts the app with a fresh daemon.
        model.onDaemonGaveUp = { [weak self] _ in
            self?.appLock.release()
            exit(1)
        }
        model.startDaemon(environment: environment)
        // Surface the Permissions tab on first run when a core grant is missing.
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { [weak self] in
            guard let self, self.model.needsPermissionAttention else { return }
            self.show(.permissions)
        }
    }

    // MARK: windows

    func show(_ tab: SidebarTab) {
        guard let model else { return }
        model.selectedTab = tab
        if window == nil {
            let host = NSHostingController(rootView: ThemedRoot(model: model) { MainWindowView(model: model) })
            let win = NSWindow(contentViewController: host)
            win.title = "CAOS Runner"
            win.styleMask = [.titled, .closable, .miniaturizable, .resizable]
            win.setContentSize(NSSize(width: 900, height: 640))
            win.contentMinSize = NSSize(
                width: SoftmaxDesignTokens.windowMinWidth, height: SoftmaxDesignTokens.windowMinHeight)
            win.isReleasedWhenClosed = false
            win.center()
            window = win
            // The hosting controller is retained, so SwiftUI `onDisappear` does not
            // fire when the window is closed: stop the 1s `ps` polling from the
            // window's own visibility instead.
            let center = NotificationCenter.default
            for name in [NSWindow.willCloseNotification, NSWindow.didMiniaturizeNotification] {
                windowObservers.append(
                    center.addObserver(forName: name, object: win, queue: .main) { [weak self] _ in
                        Task { @MainActor in self?.model.activityWindowVisible = false }
                    })
            }
            windowObservers.append(
                center.addObserver(forName: NSWindow.didDeminiaturizeNotification, object: win, queue: .main) {
                    [weak self] _ in
                    Task { @MainActor in
                        if self?.model.selectedTab == .activity { self?.model.activityWindowVisible = true }
                    }
                })
        }
        if model.selectedTab == .activity { model.activityWindowVisible = true }
        NSApp.activate(ignoringOtherApps: true)
        window?.makeKeyAndOrderFront(nil)
    }

    func showAbout() {
        NSApp.activate(ignoringOtherApps: true)
        NSApp.orderFrontStandardAboutPanel(options: [
            .applicationName: "CAOS Runner",
            .credits: NSAttributedString(string: "Runs CAOS jobs on this Mac.\n\(RunnerIdentifiers.bundleID)"),
        ])
    }

    // MARK: quit / relaunch

    /// Menu / ⌘Q entry point: confirms first when jobs are running.
    func requestQuit() {
        if let message = QuitPrompt.message(activeJobs: model?.snapshot?.activeCount ?? 0) {
            NSApp.activate(ignoringOtherApps: true)
            let alert = NSAlert()
            alert.messageText = message
            alert.informativeText = "Quitting will drain them: running jobs are requeued so another runner can pick them up."
            alert.addButton(withTitle: "Drain & Quit")
            alert.addButton(withTitle: "Cancel")
            guard alert.runModal() == .alertFirstButtonReturn else { return }
        }
        quitNow()
    }

    /// Shared graceful shutdown for Quit, SIGTERM and SIGINT. Exits 0, so with
    /// `KeepAlive { SuccessfulExit: false }` launchd does NOT respawn us.
    func quitNow() {
        guard !terminating else { return }
        terminating = true
        guard let model else {
            appLock.release()
            exit(0)
        }
        // The drain (up to 12s, then SIGKILL) runs off the main thread, so the UI
        // and any Quit alert stay responsive; we exit once the daemon is gone.
        model.shutdownDaemon { [weak self] in
            self?.appLock.release()
            exit(0)
        }
    }

    /// "Already turned it on? Relaunch" after a TCC grant (design section 2.2.3).
    func relaunch() {
        guard !terminating else { return }
        terminating = true
        let finish: @MainActor @Sendable () -> Void = { [weak self] in
            self?.appLock.release()
            // `launchctl`/`open` are short-lived; run them off the main thread too.
            DispatchQueue.global(qos: .userInitiated).async {
                switch RelaunchPlan.decide(launchAgentLoaded: Launchd.isLoaded()) {
                case .kickstartLaunchAgent:
                    // Synchronous Mach IPC to launchd; `-k` bypasses ThrottleInterval.
                    Launchd.kickstart(killExisting: true)
                case .openNewInstance:
                    Launchd.openNewInstance(appPath: Bundle.main.bundlePath)
                }
                exit(0)
            }
        }
        if let model {
            model.shutdownDaemon(completion: finish)
        } else {
            finish()
        }
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        // Route any system-initiated quit (e.g. ⌘Q in the window) through our flow.
        if terminating { return .terminateNow }
        requestQuit()
        return .terminateCancel
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }
}
