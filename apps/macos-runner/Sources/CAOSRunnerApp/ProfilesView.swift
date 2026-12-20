import CAOSRunnerCore
import SwiftUI

struct ProfilesView: View {
    @ObservedObject var model: AppModel
    @Environment(\.theme) private var theme

    private var profiles: [ProfileSnapshot] { model.snapshot?.profiles ?? [] }

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            if profiles.isEmpty {
                Card(footer: "Profiles come from CAOS_HOST_PROFILES in the LaunchAgent plist.") {
                    Text("No profiles reported. Is the runner daemon running?")
                        .font(theme.body()).foregroundColor(theme.muted).padding(14)
                }
            }
            ForEach(profiles) { profile in profileCard(profile) }
            powerCard
        }
        .pageScaffold("Profiles & Pools")
    }

    private func accepting(_ profile: ProfileSnapshot) -> Binding<Bool> {
        Binding(
            get: { !(profile.paused || model.settings.isPaused(profile: profile.name)) },
            set: { model.setPaused(profile: profile.name, paused: !$0) })
    }

    private func profileCard(_ profile: ProfileSnapshot) -> some View {
        Card(
            profile.name,
            footer: profile.paused || model.settings.isPaused(profile: profile.name)
                ? "Paused: no new jobs are accepted. Running jobs finish normally." : nil
        ) {
            SettingRow("Accept Jobs", detail: "Live toggle; persisted across restarts") {
                Toggle("", isOn: accepting(profile)).labelsHidden().toggleStyle(.switch)
            }
            RowDivider()
            SettingRow("Slots") {
                Text("\(model.snapshot?.activeCount(forProfile: profile.name) ?? 0) running / \(profile.configuredSlots) configured")
                    .font(theme.mono(12)).foregroundColor(theme.muted)
            }
            RowDivider()
            SettingRow("Isolation") {
                Pill(
                    text: profile.preserveHome ? "Preserve HOME" : "Isolated HOME",
                    color: profile.preserveHome ? theme.warning : theme.success)
            }
            RowDivider()
            SettingRow("Authentication") {
                Pill(
                    text: profile.hmacRequired ? "HMAC Signed" : "Token only",
                    color: profile.hmacRequired ? theme.success : theme.muted)
            }
            RowDivider()
            SettingRow("Preflight", detail: preflightDetail(profile)) {
                HStack(spacing: 8) {
                    preflightBadge(profile.preflightState)
                    if profile.preflightState == .failing {
                        Button("Recheck") { model.recheckPreflight() }
                            .buttonStyle(ThemedButtonStyle())
                    }
                }
            }
        }
    }

    private func preflightDetail(_ profile: ProfileSnapshot) -> String? {
        var parts: [String] = []
        if let summary = profile.preflightSummary, !summary.isEmpty { parts.append(summary) }
        if let checked = profile.preflightLastCheckedUnix {
            parts.append("checked " + Formatting.relativeAge(from: checked, now: model.now))
        }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }

    @ViewBuilder
    private func preflightBadge(_ state: PreflightState) -> some View {
        switch state {
        case .ok: Pill(text: "Passing", color: theme.success)
        case .failing: Pill(text: "Failing", color: theme.danger)
        case .none: Pill(text: "No check", color: theme.muted)
        }
    }

    private var powerCard: some View {
        Card("Power & Sleep") {
            SettingRow("Keep Mac awake while jobs are running") {
                Toggle(
                    "",
                    isOn: Binding(
                        get: { model.settings.keepAwakeWhileRunning },
                        set: { value in model.update { $0.keepAwakeWhileRunning = value } })
                ).labelsHidden().toggleStyle(.switch)
            }
            if PowerSource.hasBattery {
                RowDivider()
                SettingRow("Auto-pause on battery", detail: "MacBook only; resumes when plugged in") {
                    Toggle(
                        "",
                        isOn: Binding(
                            get: { model.settings.autoPauseOnBattery },
                            set: { value in model.update { $0.autoPauseOnBattery = value } })
                    ).labelsHidden().toggleStyle(.switch)
                }
            }
        }
    }
}

extension PowerSource {
    /// Auto-pause is only offered on machines that actually have a battery.
    /// Computed once: it spawns `pmset`, and SwiftUI re-evaluates `body` often.
    static let hasBattery: Bool = detectBattery()

    private static func detectBattery() -> Bool {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/pmset")
        p.arguments = ["-g", "batt"]
        let pipe = Pipe()
        p.standardOutput = pipe
        p.standardError = FileHandle.nullDevice
        do { try p.run() } catch { return false }
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        p.waitUntilExit()
        return String(decoding: data, as: UTF8.self).contains("InternalBattery")
    }
}
