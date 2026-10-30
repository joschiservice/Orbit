import OrbitKit
import SwiftUI

/// App root: sidebar on macOS / iPad-regular, tab bar on iPhone. Hosts the palette and banners.
public struct RootView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.openURL) private var openURL

    public init() {}

    public var body: some View {
        @Bindable var model = model
        Group {
            if !model.isEnrolled && model.loaded {
                WelcomeView()
            } else {
                #if os(macOS)
                sidebarLayout
                #else
                TabLayout()
                #endif
            }
        }
        .overlay(alignment: .top) {
            if let b = model.banner {
                BannerView(banner: b)
                    .padding(.top, 8)
                    .transition(.move(edge: .top).combined(with: .opacity))
                    .onTapGesture { model.banner = nil }
            }
        }
        .animation(.spring(duration: 0.35), value: model.banner)
        .sheet(isPresented: $model.showPalette) {
            CommandPaletteView()
                #if os(iOS)
                .presentationDetents([.large])
                #endif
        }
        .environment(\.openURL, OpenURLAction { url in
            model.open(url) ? .handled : .systemAction
        })
        .preferredColorScheme(.dark)
        .tint(OrbitTheme.accent)
        .ambientPresentation()
        .task { model.start() }
    }

    #if os(macOS)
    private var connectedLabel: String {
        model.nodes.first(where: \.anchor).map { "Connected via \($0.name)" } ?? "Connected"
    }

    private var sidebarLayout: some View {
        @Bindable var model = model
        return NavigationSplitView {
            List(selection: Binding<Screen?>(get: { model.screen }, set: { if let s = $0 { model.screen = s } })) {
                Section {
                    ForEach([Screen.mission, .apps, .assistant, .tasks, .approvals, .audit, .capture]) { s in
                        Label(s.title, systemImage: s.symbol)
                            .badge(s == .approvals ? model.pendingApprovals.count : (s == .tasks ? model.tasks.filter { $0.state == .draft }.count : 0))
                            .tag(s)
                    }
                }
                Section("Nodes") {
                    ForEach(model.nodes) { n in
                        Button {
                            model.screen = .mission
                            model.selection = .node(n.name)
                        } label: {
                            HStack {
                                MiniRing(value: (n.metrics?.cpuPct ?? 0) / 100, online: n.online)
                                Text(n.name)
                                Spacer()
                                if let m = n.metrics { Text(Fmt.pct(m.cpuPct)).font(.caption.monospacedDigit()).foregroundStyle(.secondary) }
                            }
                        }
                        .buttonStyle(.plain)
                    }
                }
                Section {
                    Label(Screen.settings.title, systemImage: Screen.settings.symbol)
                        .badge(model.conflicts.count)
                        .tag(Screen.settings)
                }
            }
            .navigationSplitViewColumnWidth(min: 200, ideal: 220)
            .safeAreaInset(edge: .bottom) {
                HStack(spacing: 7) {
                    Circle().fill(model.backendKind == .mock ? OrbitTheme.starting : OrbitTheme.running).frame(width: 6, height: 6)
                    Text(model.backendKind == .mock ? "Simulated Orbit" : connectedLabel)
                    Spacer()
                }
                .font(.caption)
                .foregroundStyle(.secondary)
                .padding(.horizontal, 16).padding(.vertical, 12)
            }
        } detail: {
            detail(model.screen)
                .toolbar {
                    ToolbarItem(placement: .primaryAction) {
                        Button { model.enterAmbient() } label: { Label("Ambient Mode", systemImage: "photo.tv") }
                            .help("Enter Ambient Mode (⌃⌘A)")
                    }
                    ToolbarItem(placement: .primaryAction) {
                        Button { model.showPalette = true } label: { Label("Command Palette", systemImage: "command") }
                            .keyboardShortcut("k", modifiers: .command)
                            .help("Search & run (⌘K)")
                    }
                }
        }
    }
    #endif

    @ViewBuilder
    func detail(_ screen: Screen) -> some View {
        switch screen {
        case .mission: MissionControlView()
        case .apps: AppsView()
        case .assistant: AssistantView()
        case .tasks: TasksView()
        case .approvals: ApprovalsView()
        case .audit: AuditView()
        case .capture: CaptureView()
        case .settings: SettingsView()
        }
    }
}

#if os(iOS)
struct TabLayout: View {
    @Environment(AppModel.self) private var model
    @Environment(\.horizontalSizeClass) private var sizeClass

    var body: some View {
        @Bindable var model = model
        TabView(selection: Binding(get: { tabFor(model.screen) }, set: { model.screen = $0 })) {
            Tab("Mission", systemImage: Screen.mission.symbol, value: Screen.mission) {
                MissionControlView().paletteButton()
            }
            if sizeClass != .compact {
                Tab("Apps", systemImage: Screen.apps.symbol, value: Screen.apps) {
                    NavigationStack { AppsView() }
                }
            }
            Tab("Assistant", systemImage: Screen.assistant.symbol, value: Screen.assistant) {
                AssistantView()
            }
            Tab("Tasks", systemImage: Screen.tasks.symbol, value: Screen.tasks) {
                TasksView()
            }
            Tab("Inbox", systemImage: Screen.approvals.symbol, value: Screen.approvals) {
                InboxView()
            }
            .badge(model.pendingApprovals.count)
            Tab("Settings", systemImage: Screen.settings.symbol, value: Screen.settings) {
                SettingsView()
            }
            .badge(model.conflicts.count)
        }
    }

    /// Audit and capture live under other tabs on iPhone.
    private func tabFor(_ s: Screen) -> Screen {
        switch s {
        case .audit: .approvals
        case .capture: .mission
        case .apps: sizeClass == .compact ? .settings : .apps   // iPhone: Settings → Apps
        default: s
        }
    }
}

/// Approvals + audit + capture on iPhone.
struct InboxView: View {
    @Environment(AppModel.self) private var model
    @State private var section = 0
    var body: some View {
        VStack(spacing: 0) {
            Picker("Inbox", selection: $section) {
                Text("Approvals").tag(0)
                Text("Audit").tag(1)
                Text("Capture").tag(2)
            }
            .pickerStyle(.segmented)
            .padding()
            switch section {
            case 0: ApprovalsView()
            case 1: AuditView()
            default: CaptureView()
            }
        }
        .onAppear { if model.screen == .audit { section = 1 } }
    }
}

extension View {
    /// Adds a search button that opens the command palette.
    func paletteButton() -> some View { modifier(PaletteButton()) }
}

private struct PaletteButton: ViewModifier {
    @Environment(AppModel.self) private var model
    func body(content: Content) -> some View {
        content.overlay(alignment: .bottomTrailing) {
            Button { model.showPalette = true } label: {
                Image(systemName: "magnifyingglass")
                    .font(.title2.weight(.semibold))
                    .frame(width: 56, height: 56)
                    .background(OrbitTheme.accent.gradient, in: Circle())
                    .foregroundStyle(.white)
                    .shadow(color: OrbitTheme.accent.opacity(0.5), radius: 12)
            }
            .padding(20)
            .accessibilityLabel("Search and run")
        }
    }
}
#endif

/// First run: not enrolled.
struct WelcomeView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        ScrollView {
            VStack(spacing: 20) {
                Image(systemName: "circle.hexagongrid.circle")
                    .font(.system(size: 64))
                    .foregroundStyle(OrbitTheme.accent)
                    .padding(.top, 60)
                Text("Welcome to Orbit").font(.largeTitle.bold())
                Text("Your devices and servers as one personal system. Join your Orbit with a token from your owner device.")
                    .multilineTextAlignment(.center)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: 460)
                switch model.localJoin {
                case .joining(let node):
                    HStack(spacing: 10) {
                        ProgressView().controlSize(.small)
                        Text("Connecting to \(node), the Orbit agent on this Mac…")
                    }
                    .foregroundStyle(.secondary)
                    .padding(.top, 8)
                case .failed(let message):
                    Label("Couldn’t connect to the agent on this Mac: \(message)", systemImage: "exclamationmark.triangle")
                        .foregroundStyle(OrbitTheme.starting)
                        .frame(maxWidth: 520)
                    enrollmentForm
                case .idle:
                    enrollmentForm
                }
            }
            .padding()
            .frame(maxWidth: .infinity)
        }
        .orbitBackground()
    }

    private var enrollmentForm: some View {
        Form { EnrollmentForm() }
            .formStyle(.grouped)
            .frame(maxWidth: 520, minHeight: 260)
            .scrollDisabled(true)
    }
}
