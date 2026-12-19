import XCTest
@testable import CAOSRunnerCore

final class DesignTokensTests: XCTestCase {
    func testDarkPaletteMatchesSoftmaxTokens() {
        let p = SoftmaxDesignTokens.dark
        XCTAssertEqual(p.background.hexString, "#11131C")
        XCTAssertEqual(p.surface.hexString, "#1A1D2B")
        XCTAssertEqual(p.border.hexString, "#424862")
        XCTAssertEqual(p.ink.hexString, "#F0F1FA")
        XCTAssertEqual(p.muted.hexString, "#B6BDD5")
        XCTAssertEqual(p.accent.hexString, "#B5A4FF")
        XCTAssertEqual(p.danger.hexString, "#FFA4AC")
    }

    func testLightPaletteMatchesSoftmaxTokens() {
        let p = SoftmaxDesignTokens.light
        XCTAssertEqual(p.background.hexString, "#F7F8FC")
        XCTAssertEqual(p.surface.hexString, "#FFFFFF")
        XCTAssertEqual(p.border.hexString, "#D3D7E5")
        XCTAssertEqual(p.ink.hexString, "#191C2B")
        XCTAssertEqual(p.muted.hexString, "#535B73")
        XCTAssertEqual(p.accent.hexString, "#4F46E5")
        XCTAssertEqual(p.danger.hexString, "#A12C35")
    }

    func testPaletteLookupByScheme() {
        XCTAssertEqual(SoftmaxDesignTokens.palette(for: .dark), SoftmaxDesignTokens.dark)
        XCTAssertEqual(SoftmaxDesignTokens.palette(for: .light), SoftmaxDesignTokens.light)
        XCTAssertNotEqual(SoftmaxDesignTokens.dark, SoftmaxDesignTokens.light)
    }

    func testHexRoundTrip() {
        for hex: UInt32 in [0x000000, 0xFFFFFF, 0x123456, 0xB5A4FF, 0x4F46E5] {
            XCTAssertEqual(TokenColor(hex: hex).hex, hex)
        }
        XCTAssertEqual(TokenColor(hex: 0xFF0000).red, 1.0, accuracy: 1e-9)
        XCTAssertEqual(TokenColor(hex: 0x0000FF).blue, 1.0, accuracy: 1e-9)
    }

    func testGeometry() {
        XCTAssertEqual(SoftmaxDesignTokens.cardCornerRadius, 10)
        XCTAssertEqual(SoftmaxDesignTokens.controlCornerRadius, 6)
        XCTAssertEqual(SoftmaxDesignTokens.sidebarWidth, 180)
        XCTAssertEqual(SoftmaxDesignTokens.windowMinWidth, 780)
        XCTAssertEqual(SoftmaxDesignTokens.windowMinHeight, 560)
        XCTAssertEqual(SoftmaxDesignTokens.bodyFontSize, 14)
        XCTAssertEqual(SoftmaxDesignTokens.captionFontSize, 11)
        XCTAssertEqual(SoftmaxDesignTokens.titleFontSize, 20)
    }

    func testBorderWidthIncreasedContrast() {
        XCTAssertEqual(SoftmaxDesignTokens.borderWidth(increasedContrast: false), 1)
        XCTAssertEqual(SoftmaxDesignTokens.borderWidth(increasedContrast: true), 2)
    }
}
