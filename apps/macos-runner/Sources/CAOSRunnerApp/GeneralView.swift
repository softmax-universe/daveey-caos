import AppKit
import CAOSRunnerCore
import SwiftUI

struct GeneralView: View {
    @ObservedObject var model: AppModel
    @Environment(\.theme) private var theme

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            startup
            appearance
            storage
        }
        .pageScaffold("General")
    }

    private var startup: some View {
        Card(
            "Startup",
            footer: model.launchAgentInstalled
                ? nil : "The LaunchAgent plist is not installed (local dev run), so launch at login is unavailable."
        ) {
            SettingRow("Launch at login", detail: "Updates RunAtLoad in the LaunchAgent plist") {
                Toggle(
                    "",
                    isOn: Binding(get: { model.launchAtLogin }, set: { model.setLaunchAtLogin($0) })
                )
                .labelsHidden().toggleStyle(.switch).disabled(!model.launchAgentInstalled)
            }
            RowDivider()
            SettingRow("Show active slot count in menu bar") {
                Toggle(
                    "",
                    isOn: Binding(
                        get: { model.settings.showSlotCountInMenubar },
                        set: { value in model.update { $0.showSlotCountInMenubar = value } })
                ).labelsHidden().toggleStyle(.switch)
            }
        }
    }

    private var appearance: some View {
        Card("Appearance") {
            SettingRow("Theme") {
                Picker(
                    "",
                    selection: Binding(
                        get: { model.settings.appearance },
                        set: { value in model.update { $0.appearance = value } })
                ) {
                    ForEach(Appearance.allCases, id: \.self) { Text($0.rawValue).tag($0) }
                }
                .labelsHidden().pickerStyle(.segmented).frame(width: 220)
            }
            RowDivider()
            SettingRow("Text size") {
                Picker(
                    "",
                    selection: Binding(
                        get: { model.settings.textScale },
                        set: { value in model.update { $0.textScale = value } })
                ) {
                    ForEach(TextScale.allCases, id: \.self) { Text($0.label).tag($0) }
                }
                .labelsHidden().pickerStyle(.segmented).frame(width: 260)
            }
        }
    }

    private var storage: some View {
        let storage = model.snapshot?.storage
        return Card(
            "Storage",
            footer: storage.map {
                "Caches are evicted automatically below \(Formatting.bytes($0.evictThresholdBytes)) free and purged below \(Formatting.bytes($0.purgeThresholdBytes))."
            }
        ) {
            SettingRow("Cache usage") {
                Text(Formatting.bytes(storage?.cacheBytes ?? 0)).font(theme.mono(12))
            }
            RowDivider()
            SettingRow("Free disk") {
                Text(Formatting.bytes(storage?.freeDiskBytes ?? 0)).font(theme.mono(12))
            }
            RowDivider()
            SettingRow("Idle caches") {
                HStack(spacing: 8) {
                    Button("Clear Idle Caches") { model.clearCaches() }
                        .buttonStyle(ThemedButtonStyle())
                        .disabled(model.snapshot == nil)
                    Button("Open Logs Folder") { openLogs(model.paths) }
                        .buttonStyle(ThemedButtonStyle())
                }
            }
        }
    }
}

func openLogs(_ paths: RunnerPaths) {
    try? FileManager.default.createDirectory(at: paths.logsDirectory, withIntermediateDirectories: true)
    NSWorkspace.shared.open(paths.logsDirectory)
}
