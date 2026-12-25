import SwiftUI

// SwiftUI: the harder case, since the open-source compiler has to read
// Apple's SwiftUI.swiftinterface from the SDK. No #Preview (a macro whose
// plugin only ships with Xcode).
@main
struct HelloSwiftUIApp: App {
    var body: some Scene {
        WindowGroup("Hello from caos") {
            ContentView()
        }
        .windowResizability(.contentSize)
    }
}

struct ContentView: View {
    @State private var count = 0

    var body: some View {
        VStack(spacing: 16) {
            Text("Built on Linux, running on macOS.")
                .font(.title2)
            Button("Clicked \(count) times") { count += 1 }
        }
        .padding(40)
    }
}
