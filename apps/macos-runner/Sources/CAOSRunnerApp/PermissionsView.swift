import CAOSRunnerCore
import SwiftUI

struct PermissionsView: View {
    @ObservedObject var model: AppModel
    @ObservedObject var permissions: PermissionsMonitor
    @Environment(\.theme) private var theme

    private var status: PermissionStatus { permissions.status }

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            summary
            macOSPermissions
            capabilityControls
        }
        .pageScaffold("Permissions")
    }

    private var summary: some View {
        Card {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text(status.summary).font(theme.body(.semibold))
                    Text("macOS grants apply to the CAOS Runner app, so jobs it launches inherit them.")
                        .font(theme.caption()).foregroundColor(theme.muted)
                }
                Spacer()
                if !status.missingCore.isEmpty {
                    Button("Grant Missing Permissions") { permissions.grantMissing() }
                        .buttonStyle(ThemedButtonStyle(prominent: true))
                } else {
                    StatusDot(color: theme.success, label: "All set")
                }
            }
            .padding(14)
        }
    }

    private var macOSPermissions: some View {
        Card(
            "macOS Permissions",
            footer: "After turning a permission on in System Settings, relaunch CAOS Runner so it takes effect."
        ) {
            ForEach(Array(PermissionKind.allCases.enumerated()), id: \.element.id) { index, kind in
                if index > 0 { RowDivider() }
                row(kind)
            }
            RowDivider()
            SettingRow("Already turned it on?") {
                Button("Relaunch CAOS Runner") { AppDelegate.shared?.relaunch() }
                    .buttonStyle(ThemedButtonStyle())
            }
        }
    }

    private func color(_ state: PermissionState) -> Color {
        switch state {
        case .granted: return theme.success
        case .notGranted: return theme.warning
        case .perApp, .unknown: return theme.muted
        }
    }

    private func row(_ kind: PermissionKind) -> some View {
        let state = status.state(kind)
        let title = kind.isOptional ? "\(kind.title) (Optional)" : kind.title
        return SettingRow(title, detail: kind.detail) {
            HStack(spacing: 12) {
                StatusDot(color: color(state), label: state.label)
                if kind == .developerTools {
                    EmptyView()
                } else if state.isGranted {
                    Button("Open Settings…") { permissions.openSettings(kind) }
                        .buttonStyle(ThemedButtonStyle())
                } else {
                    Button(kind == .accessibility || kind == .screenRecording ? "Enable…" : "Open Settings…") {
                        permissions.requestAccess(kind)
                    }
                    .buttonStyle(ThemedButtonStyle(prominent: kind.isCore))
                }
            }
        }
    }

    private var capabilityControls: some View {
        Card(
            "Capability Controls (caos-ax)",
            footer: "These switches gate caos-ax directly. macOS grants apply at the app level, so arbitrary shell commands on preserve-HOME profiles inherit them; pausing the gui / macbook profile is the hard stop for interactive jobs."
        ) {
            SettingRow("Allow desktop screenshots", detail: "caos-ax screenshot") {
                Toggle(
                    "",
                    isOn: Binding(
                        get: { model.settings.allowScreenCapture },
                        set: { value in model.update { $0.allowScreenCapture = value } })
                ).labelsHidden().toggleStyle(.switch)
            }
            RowDivider()
            SettingRow("Allow UI actions", detail: "caos-ax press / move-window / open-url") {
                Toggle(
                    "",
                    isOn: Binding(
                        get: { model.settings.allowAXActions },
                        set: { value in model.update { $0.allowAXActions = value } })
                ).labelsHidden().toggleStyle(.switch)
            }
        }
    }
}
