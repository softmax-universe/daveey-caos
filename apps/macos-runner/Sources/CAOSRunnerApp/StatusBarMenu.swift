import AppKit
import CAOSRunnerCore
import Combine

/// `NSStatusItem` + `NSMenu` (design section 4.2). The menu is rebuilt each time
/// it opens (`menuNeedsUpdate`) so it always reflects the latest snapshot.
@MainActor
final class StatusBarMenu: NSObject, NSMenuDelegate {
    private let model: AppModel
    private let statusItem: NSStatusItem
    private let actions: Actions
    private var cancellables: Set<AnyCancellable> = []

    struct Actions {
        var showActivity: () -> Void
        var showSettings: () -> Void
        var showPermissions: () -> Void
        var showAbout: () -> Void
        var quit: () -> Void
    }

    init(model: AppModel, actions: Actions) {
        self.model = model
        self.actions = actions
        self.statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        super.init()
        statusItem.autosaveName = "CAOSRunnerStatus"
        let menu = NSMenu()
        menu.delegate = self
        menu.autoenablesItems = false
        statusItem.menu = menu

        // Repaint the icon whenever anything that feeds it changes.
        model.$snapshot.map { _ in () }
            .merge(with: model.$settings.map { _ in () }, model.permissions.$status.map { _ in () })
            .receive(on: DispatchQueue.main)
            .sink { [weak self] in self?.updateIcon() }
            .store(in: &cancellables)
        updateIcon()
    }

    // MARK: icon

    func updateIcon() {
        let status = model.status
        let symbol = StatusSummary.symbolName(status)
        let image = NSImage(systemSymbolName: symbol, accessibilityDescription: "CAOS Runner")
        image?.isTemplate = true
        statusItem.button?.image = image
        statusItem.button?.imagePosition = .imageLeading
        statusItem.button?.title = StatusSummary.menuBarTitle(status: status, settings: model.settings).map { " \($0)" } ?? ""
        statusItem.button?.toolTip = StatusSummary.headline(status)
    }

    // MARK: menu

    func menuNeedsUpdate(_ menu: NSMenu) {
        menu.removeAllItems()
        let status = model.status

        let header = NSMenuItem(title: dot(status) + StatusSummary.headline(status), action: nil, keyEquivalent: "")
        header.isEnabled = false
        menu.addItem(header)

        if model.needsPermissionAttention {
            menu.addItem(item("⚠︎ Permissions Needed…", #selector(showPermissions)))
        }
        menu.addItem(.separator())

        let rows = ProfileMenuRow.rows(snapshot: model.snapshot, settings: model.settings)
        if rows.isEmpty {
            let none = NSMenuItem(title: "No profiles", action: nil, keyEquivalent: "")
            none.isEnabled = false
            menu.addItem(none)
        } else {
            let width = rows.map { $0.name.count }.max() ?? 0
            for row in rows {
                let title = row.name.padding(toLength: width + 2, withPad: " ", startingAt: 0) + row.detail
                let entry = NSMenuItem(title: title, action: nil, keyEquivalent: "")
                entry.isEnabled = false
                entry.attributedTitle = NSAttributedString(
                    string: title,
                    attributes: [.font: NSFont.monospacedSystemFont(ofSize: 12, weight: .regular)])
                menu.addItem(entry)
            }
        }
        menu.addItem(.separator())

        menu.addItem(item("Activity Monitor…", #selector(showActivity), key: "1"))
        menu.addItem(
            item(model.allPaused ? "Resume Accepting Jobs" : "Pause Accepting Jobs", #selector(togglePause), key: "p"))
        menu.addItem(.separator())
        menu.addItem(item("Settings…", #selector(showSettings), key: ","))
        menu.addItem(item("Open Logs Folder", #selector(openLogsFolder)))
        menu.addItem(item("About CAOS Runner", #selector(showAbout)))
        menu.addItem(.separator())
        menu.addItem(item("Quit CAOS Runner", #selector(quit), key: "q"))
    }

    private func dot(_ status: RunnerStatus) -> String {
        switch status {
        case .running, .idle: return "● "
        case .paused: return "❚❚ "
        case .starting, .disconnected, .permissionsNeeded: return "○ "
        }
    }

    private func item(_ title: String, _ action: Selector, key: String = "") -> NSMenuItem {
        let entry = NSMenuItem(title: title, action: action, keyEquivalent: key)
        entry.target = self
        entry.isEnabled = true
        return entry
    }

    @objc private func showActivity() { actions.showActivity() }
    @objc private func showSettings() { actions.showSettings() }
    @objc private func showPermissions() { actions.showPermissions() }
    @objc private func showAbout() { actions.showAbout() }
    @objc private func togglePause() { model.toggleGlobalPause() }
    @objc private func openLogsFolder() { openLogs(model.paths) }
    @objc private func quit() { actions.quit() }
}
