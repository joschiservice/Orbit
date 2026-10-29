import OrbitKit
import SwiftUI

extension AppModel {
    /// Shows ambient mode (fullscreen window on macOS, full-screen cover on iOS), with a gentle fade.
    public func enterAmbient() {
        guard !ambientPresented else { return }
        var t = Transaction()
        t.disablesAnimations = true
        withTransaction(t) { ambientPresented = true }
    }

    public func exitAmbient() {
        guard ambientPresented else { return }
        var t = Transaction()
        t.disablesAnimations = true
        withTransaction(t) { ambientPresented = false }
    }
}

/// Fades its content in on appear (no intro animation, just a crossfade).
struct FadeIn: ViewModifier {
    @State private var shown = false
    func body(content: Content) -> some View {
        content
            .opacity(shown ? 1 : 0)
            .onAppear { withAnimation(.easeInOut(duration: 0.9)) { shown = true } }
    }
}

#if os(macOS)
import AppKit
import IOKit.pwr_mgt

/// Borderless window covering the current screen; Esc exits, the cursor hides after a few
/// seconds without movement and the display is kept awake while it is shown.
@MainActor
public final class AmbientWindowController {
    public static let shared = AmbientWindowController()

    private final class AmbientWindow: NSWindow {
        var onExit: (() -> Void)?
        override var canBecomeKey: Bool { true }
        override var canBecomeMain: Bool { true }
        override func cancelOperation(_ sender: Any?) { onExit?() }
        override func keyDown(with event: NSEvent) {
            if event.keyCode == 53 { onExit?() } else { super.keyDown(with: event) }
        }
    }

    private var window: AmbientWindow?
    private var assertion: IOPMAssertionID = 0
    private var monitor: Any?
    private var cursorTimer: Timer?
    private var lastMove = Date()
    private var savedOptions: NSApplication.PresentationOptions = []

    public var isPresented: Bool { window != nil }

    public func present(_ model: AppModel) {
        guard window == nil else { return }
        let screen = NSApp.keyWindow?.screen ?? NSApp.mainWindow?.screen ?? NSScreen.main ?? NSScreen.screens.first
        guard let screen else { return }
        let w = AmbientWindow(contentRect: screen.frame, styleMask: [.borderless], backing: .buffered, defer: false, screen: screen)
        w.isReleasedWhenClosed = false
        w.backgroundColor = .black
        w.isOpaque = true
        w.hasShadow = false
        w.acceptsMouseMovedEvents = true
        w.collectionBehavior = [.fullScreenAuxiliary, .moveToActiveSpace]
        w.title = "Orbit Ambient"
        w.onExit = { [weak model] in model?.exitAmbient() }
        let host = NSHostingView(rootView: AmbientView().modifier(FadeIn()).environment(model))
        w.contentView = host
        w.setFrame(screen.frame, display: true)
        w.alphaValue = 0
        savedOptions = NSApp.presentationOptions
        if screen == NSScreen.screens.first { NSApp.presentationOptions = [.hideDock, .hideMenuBar] }
        w.makeKeyAndOrderFront(nil)
        NSApp.activate()
        NSAnimationContext.runAnimationGroup { ctx in
            ctx.duration = 0.6
            w.animator().alphaValue = 1
        }
        window = w

        // Keep the display awake while ambient mode is visible.
        let reason = "Orbit ambient mode is showing" as CFString
        if IOPMAssertionCreateWithName(kIOPMAssertionTypePreventUserIdleDisplaySleep as CFString,
                                       IOPMAssertionLevel(kIOPMAssertionLevelOn), reason, &assertion) != kIOReturnSuccess {
            assertion = 0
        }

        // Auto-hide the cursor after 3 s without movement.
        lastMove = Date()
        monitor = NSEvent.addLocalMonitorForEvents(matching: [.mouseMoved, .leftMouseDown, .scrollWheel]) { [weak self] e in
            self?.lastMove = Date()
            return e
        }
        cursorTimer = Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, self.window?.isKeyWindow == true, Date().timeIntervalSince(self.lastMove) > 3 else { return }
                NSCursor.setHiddenUntilMouseMoves(true)
            }
        }
    }

    public func dismiss() {
        guard let w = window else { return }
        window = nil
        cursorTimer?.invalidate(); cursorTimer = nil
        if let monitor { NSEvent.removeMonitor(monitor) }
        monitor = nil
        if assertion != 0 { IOPMAssertionRelease(assertion); assertion = 0 }
        NSApp.presentationOptions = savedOptions
        NSCursor.setHiddenUntilMouseMoves(false)
        NSAnimationContext.runAnimationGroup({ ctx in
            ctx.duration = 0.35
            w.animator().alphaValue = 0
        }, completionHandler: {
            MainActor.assumeIsolated {
                w.orderOut(nil)
                w.contentView = nil
            }
        })
    }
}

/// Mirrors `AppModel.ambientPresented` into the window controller.
struct AmbientPresentation: ViewModifier {
    @Environment(AppModel.self) private var model
    func body(content: Content) -> some View {
        content.onChange(of: model.ambientPresented, initial: true) { _, shown in
            if shown { AmbientWindowController.shared.present(model) } else { AmbientWindowController.shared.dismiss() }
        }
    }
}
#else
import UIKit
import UIKit.UIGestureRecognizerSubclass

/// Full-screen cover with the idle timer disabled and the status bar hidden; optional
/// auto-start when charging and idle for 2 minutes.
struct AmbientPresentation: ViewModifier {
    @Environment(AppModel.self) private var model
    @Environment(\.scenePhase) private var scenePhase

    func body(content: Content) -> some View {
        @Bindable var model = model
        content
            .fullScreenCover(isPresented: $model.ambientPresented) {
                AmbientView()
                    .modifier(FadeIn())
                    .environment(model)
                    .presentationBackground(.clear)
                    .onAppear { UIApplication.shared.isIdleTimerDisabled = true }
                    .onDisappear { UIApplication.shared.isIdleTimerDisabled = false }
            }
            .background(IdleTracker.Installer())
            .task(id: model.ambient.settings.autoStartWhenCharging) {
                guard model.ambient.settings.autoStartWhenCharging else { return }
                UIDevice.current.isBatteryMonitoringEnabled = true
                while !Task.isCancelled {
                    try? await Task.sleep(for: .seconds(10))
                    let charging = [.charging, .full].contains(UIDevice.current.batteryState)
                    if scenePhase == .active, charging, !model.ambientPresented, IdleTracker.shared.idleSeconds >= 120 {
                        model.enterAmbient()
                    }
                }
            }
            .task {
                // Debug / demo: ORBIT_AMBIENT=1 enters ambient mode at launch.
                if ProcessInfo.processInfo.environment["ORBIT_AMBIENT"] == "1" {
                    try? await Task.sleep(for: .seconds(1.5))
                    model.enterAmbient()
                }
            }
    }
}

/// Notes the last touch anywhere in the window without interfering with it.
@MainActor
final class IdleTracker {
    static let shared = IdleTracker()
    private(set) var lastInteraction = Date()
    var idleSeconds: TimeInterval { Date().timeIntervalSince(lastInteraction) }

    private final class TouchSpy: UIGestureRecognizer {
        var onTouch: (() -> Void)?
        override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent) {
            onTouch?()
            state = .failed
        }
    }

    func install(on window: UIWindow) {
        guard !(window.gestureRecognizers ?? []).contains(where: { $0 is TouchSpy }) else { return }
        let spy = TouchSpy(target: nil, action: nil)
        spy.cancelsTouchesInView = false
        spy.delaysTouchesBegan = false
        spy.delaysTouchesEnded = false
        spy.onTouch = { [weak self] in self?.lastInteraction = Date() }
        window.addGestureRecognizer(spy)
    }

    struct Installer: UIViewRepresentable {
        final class Probe: UIView {
            override func didMoveToWindow() {
                super.didMoveToWindow()
                if let window { IdleTracker.shared.install(on: window) }
            }
        }
        func makeUIView(context: Context) -> Probe { Probe() }
        func updateUIView(_ uiView: Probe, context: Context) {}
    }
}
#endif

extension View {
    /// Presents ambient mode for `AppModel.ambientPresented`.
    public func ambientPresentation() -> some View { modifier(AmbientPresentation()) }
}
