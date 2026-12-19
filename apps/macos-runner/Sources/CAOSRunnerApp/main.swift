import AppKit

// CAOS Runner: menu bar app (LSUIElement). Entry point is explicit rather than
// `@main` so the launch policy in `AppDelegate` runs before any UI exists.
let app = NSApplication.shared
let delegate = MainActor.assumeIsolated { AppDelegate() }
app.delegate = delegate
app.run()
