import Foundation

/// An sRGB color expressed without any UI framework dependency so token values
/// are unit-testable in `CAOSRunnerCore`. The app target converts to `Color`.
public struct RGBColor: Equatable, Sendable {
    public let red: Double
    public let green: Double
    public let blue: Double

    public init(red: Double, green: Double, blue: Double) {
        self.red = red
        self.green = green
        self.blue = blue
    }

    /// Builds a color from `0xRRGGBB`.
    public init(hex: UInt32) {
        self.red = Double((hex >> 16) & 0xFF) / 255.0
        self.green = Double((hex >> 8) & 0xFF) / 255.0
        self.blue = Double(hex & 0xFF) / 255.0
    }

    public var hex: UInt32 {
        let r = UInt32((red * 255.0).rounded())
        let g = UInt32((green * 255.0).rounded())
        let b = UInt32((blue * 255.0).rounded())
        return (r << 16) | (g << 8) | b
    }

    public var hexString: String {
        String(format: "#%06X", hex)
    }
}

public enum ColorSchemeKind: Equatable, Sendable {
    case light
    case dark
}

/// Mirror of `SoftmaxDesignTokens` from `coglet/apps/softmax-mac` so CAOS Runner
/// and Softmax.app share one first-party macOS visual language
/// (design/macos-runner-ui.md section 4.1).
public struct DesignPalette: Equatable, Sendable {
    public let background: RGBColor
    public let surface: RGBColor
    public let border: RGBColor
    public let ink: RGBColor
    public let muted: RGBColor
    public let accent: RGBColor
    public let danger: RGBColor

    public init(
        background: RGBColor, surface: RGBColor, border: RGBColor, ink: RGBColor,
        muted: RGBColor, accent: RGBColor, danger: RGBColor
    ) {
        self.background = background
        self.surface = surface
        self.border = border
        self.ink = ink
        self.muted = muted
        self.accent = accent
        self.danger = danger
    }
}

public enum SoftmaxDesignTokens {
    public static let dark = DesignPalette(
        background: RGBColor(hex: 0x11131C),
        surface: RGBColor(hex: 0x1A1D2B),
        border: RGBColor(hex: 0x424862),
        ink: RGBColor(hex: 0xF0F1FA),
        muted: RGBColor(hex: 0xB6BDD5),
        accent: RGBColor(hex: 0xB5A4FF),
        danger: RGBColor(hex: 0xFFA4AC)
    )

    public static let light = DesignPalette(
        background: RGBColor(hex: 0xF7F8FC),
        surface: RGBColor(hex: 0xFFFFFF),
        border: RGBColor(hex: 0xD3D7E5),
        ink: RGBColor(hex: 0x191C2B),
        muted: RGBColor(hex: 0x535B73),
        accent: RGBColor(hex: 0x4F46E5),
        danger: RGBColor(hex: 0xA12C35)
    )

    public static func palette(for scheme: ColorSchemeKind) -> DesignPalette {
        switch scheme {
        case .light: return light
        case .dark: return dark
        }
    }

    // Geometry & typography (points).
    public static let bodyFontSize: Double = 14
    public static let captionFontSize: Double = 11
    public static let titleFontSize: Double = 20
    public static let cardCornerRadius: Double = 10
    public static let controlCornerRadius: Double = 6
    public static let sidebarWidth: Double = 180
    public static let windowMinWidth: Double = 780
    public static let windowMinHeight: Double = 560

    /// 1pt border normally, 2pt when the system "Increase contrast" option is on.
    public static func borderWidth(increasedContrast: Bool) -> Double {
        increasedContrast ? 2 : 1
    }
}
