import AppKit
import CAOSRunnerCore
import SwiftUI

struct ConnectionView: View {
    @ObservedObject var model: AppModel
    @Environment(\.theme) private var theme
    @State private var copied = false

    private var snapshot: RunnerSnapshot? { model.snapshot }

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            server
            daemon
            actions
        }
        .pageScaffold("Connection")
    }

    private var transport: String {
        guard let url = snapshot?.serverURL, !url.isEmpty else { return "Unknown" }
        if url.hasPrefix("caos://") { return "Iroh (caos://)" }
        if url.hasPrefix("https://") { return "HTTPS" }
        if url.hasPrefix("http://") { return "HTTP" }
        return "Custom"
    }

    private var server: some View {
        Card("Server", footer: snapshot?.lastPollError.map { "Last poll error: \($0)" }) {
            SettingRow("URL") {
                Text(snapshot?.serverURL ?? "—").font(theme.mono(12)).textSelection(.enabled).lineLimit(1)
            }
            RowDivider()
            SettingRow("Transport") { Text(transport).font(theme.body()).foregroundColor(theme.muted) }
            RowDivider()
            SettingRow("Status") {
                if let snapshot {
                    Pill(
                        text: snapshot.serverConnected ? "Connected" : "Reconnecting",
                        color: snapshot.serverConnected ? theme.success : theme.warning)
                } else {
                    Pill(text: "Offline", color: theme.danger)
                }
            }
            RowDivider()
            SettingRow("Runner token", detail: "Configured by the install script (mode 0600)") {
                Text(snapshot == nil ? "—" : "Managed").font(theme.body()).foregroundColor(theme.muted)
            }
        }
    }

    private var daemon: some View {
        Card("Runner Daemon", footer: model.controlError) {
            SettingRow("caos-runnerd PID") {
                Text(snapshot?.pid.map(String.init) ?? model.supervisor.pid.map(String.init) ?? "—")
                    .font(theme.mono(12))
            }
            RowDivider()
            SettingRow("Uptime") {
                Text(uptime).font(theme.mono(12))
            }
            RowDivider()
            SettingRow("Control socket", detail: model.paths.controlSocket.path) {
                StatusDot(
                    color: snapshot == nil ? theme.danger : theme.success,
                    label: snapshot == nil ? "Unavailable" : "Connected")
            }
            RowDivider()
            SettingRow("Process state") {
                Text(stateLabel).font(theme.body()).foregroundColor(theme.muted)
            }
        }
    }

    private var uptime: String {
        guard let started = snapshot?.startedAtUnix else { return "—" }
        return Formatting.duration(model.now.timeIntervalSince1970 - started)
    }

    private var stateLabel: String {
        switch model.daemonState {
        case .stopped: return "Stopped"
        case let .running(pid): return "Running (\(pid))"
        case .draining: return "Draining…"
        }
    }

    private var actions: some View {
        Card {
            SettingRow("Restart Runner Daemon", detail: "Drains running jobs, then respawns caos-runnerd.") {
                Button("Restart") { model.restartDaemon() }.buttonStyle(ThemedButtonStyle())
            }
            RowDivider()
            SettingRow("Copy Diagnostics") {
                Button(copied ? "Copied" : "Copy") {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(model.diagnostics(), forType: .string)
                    copied = true
                    DispatchQueue.main.asyncAfter(deadline: .now() + 2) { copied = false }
                }
                .buttonStyle(ThemedButtonStyle())
            }
        }
    }
}
