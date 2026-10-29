import OrbitKit
import OrbitUI
import SwiftUI
import UserNotifications

/// One AppModel per process, shared with App Intents and the platform delegates.
@MainActor
enum AppState {
    static let model = AppModel()
}

@main
struct OrbitApp: App {
    #if os(macOS)
    @NSApplicationDelegateAdaptor(MacAppDelegate.self) private var delegate
    #else
    @UIApplicationDelegateAdaptor(IOSAppDelegate.self) private var delegate
    #endif
    @Environment(\.scenePhase) private var scenePhase

    private var model: AppModel { AppState.model }

    init() {
        OrbitShortcuts.updateAppShortcutParameters()
    }

    var body: some Scene {
        #if os(macOS)
        Window("Orbit", id: "main") {
            content
                .frame(minWidth: 980, minHeight: 640)
        }
        .defaultSize(width: 1320, height: 860)
        .commands { OrbitCommands(model: model) }

        Settings {
            SettingsView()
                .environment(model)
                .frame(width: 560, height: 640)
                .preferredColorScheme(.dark)
        }
        #else
        WindowGroup {
            content
        }
        #endif
    }

    private var content: some View {
        RootView()
            .environment(model)
            .onOpenURL { url in
                if !model.open(url), url.isFileURL { CaptureSupport.capture(fileURL: url, model: model) }
            }
            .task { await Push.setUp(model: model) }
            .onChange(of: scenePhase) { _, phase in
                if phase == .active { Task { await model.refreshAll() } }
            }
    }
}

#if os(macOS)
struct OrbitCommands: Commands {
    let model: AppModel
    var body: some Commands {
        CommandGroup(after: .newItem) {
            Button("Command Palette…") { model.showPalette = true }
                .keyboardShortcut("k", modifiers: .command)
            Button("Ask Orbit…") { model.screen = .assistant; model.activeConversationID = nil }
                .keyboardShortcut("j", modifiers: .command)
        }
        CommandGroup(before: .toolbar) {
            Button("Enter Ambient Mode") { model.enterAmbient() }
                .keyboardShortcut("a", modifiers: [.control, .command])
            Divider()
        }
        CommandMenu("Go") {
            ForEach(Array(Screen.allCases.enumerated()), id: \.element) { i, s in
                Button(s.title) { model.screen = s }
                    .keyboardShortcut(KeyEquivalent(Character("\(i + 1)")), modifiers: .command)
            }
        }
    }
}
#endif
