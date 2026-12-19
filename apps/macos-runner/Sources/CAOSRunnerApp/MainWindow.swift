import CAOSRunnerCore
import SwiftUI

/// Single sidebar window (`minWidth: 780, minHeight: 560`), design section 4.3.
struct MainWindowView: View {
    @ObservedObject var model: AppModel
    @Environment(\.theme) private var theme
    @State private var query = ""
    @FocusState private var filterFocused: Bool

    var body: some View {
        HStack(spacing: 0) {
            sidebar
            Rectangle().fill(theme.border).frame(width: theme.borderWidth)
            detail.frame(maxWidth: .infinity, maxHeight: .infinity)
        }
        .frame(
            minWidth: SoftmaxDesignTokens.windowMinWidth, minHeight: SoftmaxDesignTokens.windowMinHeight)
        .background(theme.background)
        // `/` focuses the sidebar filter.
        .background(
            Button("") { filterFocused = true }.keyboardShortcut("/", modifiers: []).opacity(0))
    }

    private var sidebar: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Image(systemName: "magnifyingglass").foregroundColor(theme.muted)
                TextField("Filter", text: $query)
                    .textFieldStyle(.plain).font(theme.body()).focused($filterFocused)
                Text("/").font(theme.mono()).foregroundColor(theme.muted)
            }
            .padding(.horizontal, 8).padding(.vertical, 6)
            .background(theme.surface)
            .clipShape(RoundedRectangle(cornerRadius: SoftmaxDesignTokens.controlCornerRadius))
            .overlay(
                RoundedRectangle(cornerRadius: SoftmaxDesignTokens.controlCornerRadius)
                    .stroke(theme.border, lineWidth: theme.borderWidth))
            .padding(.bottom, 8)

            ForEach(SidebarTab.filtered(query)) { tab in tabRow(tab) }
            Spacer()
            HStack {
                Text("Keyboard shortcuts").font(theme.caption()).foregroundColor(theme.muted)
                Spacer()
                Text("?").font(theme.mono()).foregroundColor(theme.muted)
            }
            .help("⌘1 Activity · ⌘2 Profiles · ⌘3 Permissions · ⌘4 General · ⌘5 Connection · ⌘, Settings · ⌘P Pause")
        }
        .padding(12)
        .frame(width: CGFloat(SoftmaxDesignTokens.sidebarWidth))
        .background(theme.background)
    }

    private func tabRow(_ tab: SidebarTab) -> some View {
        let selected = model.selectedTab == tab
        return Button { model.selectedTab = tab } label: {
            HStack(spacing: 8) {
                Image(systemName: tab.symbolName).frame(width: 18)
                Text(tab.title).font(theme.body(selected ? .semibold : .regular))
                Spacer()
                if tab == .permissions, model.needsPermissionAttention {
                    Circle().fill(theme.warning).frame(width: 8, height: 8)
                }
            }
            .padding(.horizontal, 8).padding(.vertical, 6)
            .foregroundColor(selected ? theme.accent : theme.ink)
            .background(selected ? theme.accent.opacity(0.14) : Color.clear)
            .clipShape(RoundedRectangle(cornerRadius: SoftmaxDesignTokens.controlCornerRadius))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .keyboardShortcut(KeyEquivalent(Character(tab.shortcutKey)), modifiers: .command)
    }

    @ViewBuilder private var detail: some View {
        switch model.selectedTab {
        case .activity: ActivityView(model: model)
        case .profiles: ProfilesView(model: model)
        case .permissions: PermissionsView(model: model, permissions: model.permissions)
        case .general: GeneralView(model: model)
        case .connection: ConnectionView(model: model)
        }
    }
}
