// swift-tools-version:5.9
// CAOS Runner for macOS: native menu bar app (design/macos-runner-ui.md, Phase 3).
//
// Standalone SwiftPM package. It deliberately has no third-party dependencies
// and is independent of rust/Cargo.toml so `cargo build --locked` is untouched.
import PackageDescription

let package = Package(
    name: "CAOSRunner",
    platforms: [.macOS(.v13)],
    products: [
        .library(name: "CAOSRunnerCore", targets: ["CAOSRunnerCore"]),
        .executable(name: "CAOSRunner", targets: ["CAOSRunnerApp"]),
    ],
    targets: [
        // Pure, unit-testable state / IPC / settings / plist / design-token logic.
        .target(
            name: "CAOSRunnerCore",
            path: "Sources/CAOSRunnerCore"
        ),
        // SwiftUI + AppKit menu bar executable (installed as Contents/MacOS/CAOSRunner).
        .executableTarget(
            name: "CAOSRunnerApp",
            dependencies: ["CAOSRunnerCore"],
            path: "Sources/CAOSRunnerApp"
        ),
        .testTarget(
            name: "CAOSRunnerTests",
            dependencies: ["CAOSRunnerCore"],
            path: "Tests/CAOSRunnerTests"
        ),
    ]
)
