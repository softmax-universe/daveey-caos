import AppKit
import CAOSRunnerCore
import SwiftUI

extension Color {
    init(_ rgb: TokenColor) {
        self.init(.sRGB, red: rgb.red, green: rgb.green, blue: rgb.blue, opacity: 1)
    }
}

/// Resolved palette for the current color scheme, injected into the view tree.
struct Theme {
    let palette: DesignPalette
    let borderWidth: CGFloat
    let scale: CGFloat

    var background: Color { Color(palette.background) }
    var surface: Color { Color(palette.surface) }
    var border: Color { Color(palette.border) }
    var ink: Color { Color(palette.ink) }
    var muted: Color { Color(palette.muted) }
    var accent: Color { Color(palette.accent) }
    var danger: Color { Color(palette.danger) }
    var success: Color { Color(red: 0.25, green: 0.72, blue: 0.45) }
    var warning: Color { Color(red: 0.95, green: 0.62, blue: 0.20) }

    func body(_ weight: Font.Weight = .regular) -> Font {
        .system(size: SoftmaxDesignTokens.bodyFontSize * scale, weight: weight)
    }
    func caption(_ weight: Font.Weight = .regular) -> Font {
        .system(size: SoftmaxDesignTokens.captionFontSize * scale, weight: weight)
    }
    var title: Font {
        .system(size: SoftmaxDesignTokens.titleFontSize * scale, weight: .semibold)
    }
    func mono(_ size: Double = SoftmaxDesignTokens.captionFontSize) -> Font {
        .system(size: size * scale, design: .monospaced)
    }
}

private struct ThemeKey: EnvironmentKey {
    static let defaultValue = Theme(palette: SoftmaxDesignTokens.dark, borderWidth: 1, scale: 1)
}

extension EnvironmentValues {
    var theme: Theme {
        get { self[ThemeKey.self] }
        set { self[ThemeKey.self] = newValue }
    }
}

/// Resolves the palette from the user's appearance preference + the system
/// scheme, and applies the window background.
struct ThemedRoot<Content: View>: View {
    @ObservedObject var model: AppModel
    @Environment(\.colorScheme) private var systemScheme
    @Environment(\.accessibilityContrast) private var contrast
    let content: Content

    init(model: AppModel, @ViewBuilder content: () -> Content) {
        self.model = model
        self.content = content()
    }

    private var scheme: ColorSchemeKind {
        switch model.settings.appearance {
        case .light: return .light
        case .dark: return .dark
        case .system: return systemScheme == .dark ? .dark : .light
        }
    }

    private var preferredScheme: ColorScheme? {
        switch model.settings.appearance {
        case .light: return .light
        case .dark: return .dark
        case .system: return nil
        }
    }

    var body: some View {
        let theme = Theme(
            palette: SoftmaxDesignTokens.palette(for: scheme),
            borderWidth: CGFloat(SoftmaxDesignTokens.borderWidth(increasedContrast: contrast == .increased)),
            scale: CGFloat(model.settings.textScale.rawValue))
        content
            .environment(\.theme, theme)
            .tint(theme.accent)
            .foregroundColor(theme.ink)
            .background(theme.background)
            .preferredColorScheme(preferredScheme)
    }
}

/// Grouped card (10pt radius, 1px border) used for every settings group.
struct Card<Content: View>: View {
    @Environment(\.theme) private var theme
    let title: String?
    let footer: String?
    let content: Content

    init(_ title: String? = nil, footer: String? = nil, @ViewBuilder content: () -> Content) {
        self.title = title
        self.footer = footer
        self.content = content()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let title {
                Text(title.uppercased())
                    .font(theme.caption(.semibold))
                    .foregroundColor(theme.muted)
                    .padding(.leading, 4)
            }
            VStack(alignment: .leading, spacing: 0) { content }
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(theme.surface)
                .clipShape(RoundedRectangle(cornerRadius: SoftmaxDesignTokens.cardCornerRadius))
                .overlay(
                    RoundedRectangle(cornerRadius: SoftmaxDesignTokens.cardCornerRadius)
                        .stroke(theme.border, lineWidth: theme.borderWidth))
            if let footer {
                Text(footer)
                    .font(theme.caption())
                    .foregroundColor(theme.muted)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.horizontal, 4)
            }
        }
    }
}

/// One row inside a `Card`: leading label/detail, trailing accessory.
struct SettingRow<Trailing: View>: View {
    @Environment(\.theme) private var theme
    let title: String
    let detail: String?
    let trailing: Trailing

    init(_ title: String, detail: String? = nil, @ViewBuilder trailing: () -> Trailing) {
        self.title = title
        self.detail = detail
        self.trailing = trailing()
    }

    var body: some View {
        HStack(alignment: .center, spacing: 12) {
            VStack(alignment: .leading, spacing: 2) {
                Text(title).font(theme.body())
                if let detail {
                    Text(detail).font(theme.caption()).foregroundColor(theme.muted)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Spacer(minLength: 8)
            trailing
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
    }
}

struct RowDivider: View {
    @Environment(\.theme) private var theme
    var body: some View {
        Rectangle().fill(theme.border.opacity(0.6)).frame(height: theme.borderWidth)
    }
}

/// Small status pill (`Connected`, `OK`, `Failed`, ...).
struct Pill: View {
    @Environment(\.theme) private var theme
    let text: String
    let color: Color

    var body: some View {
        Text(text)
            .font(theme.caption(.semibold))
            .foregroundColor(color)
            .padding(.horizontal, 8)
            .padding(.vertical, 2)
            .background(color.opacity(0.16))
            .clipShape(Capsule())
    }
}

/// "● Granted" / "● Not Granted" style status dot + label.
struct StatusDot: View {
    @Environment(\.theme) private var theme
    let color: Color
    let label: String

    var body: some View {
        HStack(spacing: 5) {
            Circle().fill(color).frame(width: 7, height: 7)
            Text(label).font(theme.caption(.medium)).foregroundColor(theme.muted)
        }
    }
}

struct ThemedButtonStyle: ButtonStyle {
    @Environment(\.theme) private var theme
    var prominent = false
    var destructive = false

    func makeBody(configuration: Configuration) -> some View {
        let fill: Color = destructive ? theme.danger : (prominent ? theme.accent : theme.surface)
        let text: Color = (prominent || destructive) ? theme.background : theme.ink
        configuration.label
            .font(theme.body(.medium))
            .foregroundColor(text)
            .padding(.horizontal, 12)
            .padding(.vertical, 5)
            .background(fill.opacity(configuration.isPressed ? 0.75 : 1))
            .clipShape(RoundedRectangle(cornerRadius: SoftmaxDesignTokens.controlCornerRadius))
            .overlay(
                RoundedRectangle(cornerRadius: SoftmaxDesignTokens.controlCornerRadius)
                    .stroke(theme.border, lineWidth: (prominent || destructive) ? 0 : theme.borderWidth))
    }
}

extension View {
    func pageScaffold(_ title: String, @ViewBuilder trailing: () -> some View = { EmptyView() }) -> some View {
        PageScaffold(title: title, trailing: trailing(), content: self)
    }
}

struct PageScaffold<Trailing: View, Content: View>: View {
    @Environment(\.theme) private var theme
    let title: String
    let trailing: Trailing
    let content: Content

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Text(title).font(theme.title)
                Spacer()
                trailing
            }
            .padding(.horizontal, 24)
            .padding(.vertical, 14)
            Rectangle().fill(theme.border).frame(height: theme.borderWidth)
            ScrollView {
                VStack(alignment: .leading, spacing: 18) { content }
                    .padding(24)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
    }
}
