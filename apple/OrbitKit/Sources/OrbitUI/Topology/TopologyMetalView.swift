import MetalKit
import OrbitKit
import QuartzCore
import SwiftUI

#if os(macOS)
import AppKit
typealias PlatformView = NSView
typealias PlatformColor = NSColor
typealias PlatformFont = NSFont
#else
import UIKit
typealias PlatformView = UIView
typealias PlatformColor = UIColor
typealias PlatformFont = UIFont
#endif

/// Inputs from SwiftUI. Kept as plain values so `updateNSView/updateUIView` can diff cheaply.
struct TopologyInput: Equatable {
    var nodes: [NodeView]
    var services: [ServiceState]
    var selection: TopologySelection?
    var clientName: String
    var reduceMotion: Bool
    var trailingInset: CGFloat
    var fitRequest: Int
    var zoomRequest: Int
    var zoomDelta: CGFloat
}

/// Coordinator owning the renderer and the label overlay; shared by both platforms.
@MainActor
final class TopologyCoordinator: NSObject {
    let renderer: TopologyRenderer?
    var onSelect: (TopologySelection?) -> Void = { _ in }
    var onOpen: (TopologySelection) -> Void = { _ in }
    weak var view: MTKView?
    private var labels: [String: CATextLayer] = [:]
    let labelHost = CALayer()
    private var lastFit = 0
    private var lastZoom = 0
    private var lastInput: TopologyInput?

    override init() {
        renderer = TopologyRenderer.make()
        super.init()
        renderer?.afterFrame = { [weak self] r in self?.layoutLabels(r) }
    }

    func apply(_ input: TopologyInput) {
        guard let r = renderer, input != lastInput else { return }
        let selectionChanged = lastInput?.selection != input.selection
        lastInput = input
        r.reduceMotion = input.reduceMotion
        r.trailingInset = Float(input.trailingInset)
        r.scene.clientName = input.clientName
        r.scene.update(nodes: input.nodes, services: input.services, selection: input.selection)
        if selectionChanged {
            r.camera.autoFit = true   // zoom transition into / out of the selection
        }
        if input.fitRequest != lastFit {
            lastFit = input.fitRequest
            r.camera.autoFit = true
        }
        if input.zoomRequest != lastZoom {
            lastZoom = input.zoomRequest
            zoom(by: Float(input.zoomDelta), around: r.viewSize / 2)
        }
        updatePaused()
        view?.setNeedsDisplayCompat()
    }

    private func updatePaused() {
        guard let v = view, let r = renderer else { return }
        // Reduce Motion: static layout, render on demand only.
        v.isPaused = r.reduceMotion
        v.enableSetNeedsDisplay = r.reduceMotion
    }

    // MARK: gestures (shared math)

    func pan(by delta: CGSize) {
        guard let r = renderer else { return }
        r.camera.autoFit = false
        let d = SIMD2(Float(delta.width), Float(delta.height)) / r.camera.zoom
        r.camera.setDirect(center: r.camera.center.value - d)
        view?.setNeedsDisplayCompat()
    }

    func zoom(by factor: Float, around p: SIMD2<Float>) {
        guard let r = renderer, factor.isFinite, factor > 0 else { return }
        r.camera.autoFit = false
        let before = r.viewToWorld(p)
        let z = min(5, max(0.2, r.camera.zoom * factor))
        r.camera.setDirect(zoom: z)
        let after = r.viewToWorld(p)
        r.camera.setDirect(center: r.camera.center.value + (before - after))
        view?.setNeedsDisplayCompat()
    }

    func hit(_ p: CGPoint) -> TopologySelection? {
        guard let r = renderer else { return nil }
        let w = r.viewToWorld(SIMD2(Float(p.x), Float(p.y)))
        return r.scene.hitTest(w, slop: 8 / r.camera.zoom)
    }

    func tap(at p: CGPoint) {
        let h = hit(p)
        onSelect(h)
        if h == nil, let r = renderer { r.camera.autoFit = true }
    }

    func doubleTap(at p: CGPoint) {
        if let h = hit(p) { onOpen(h) } else { renderer?.camera.autoFit = true; onSelect(nil) }
    }

    func hover(at p: CGPoint?) -> Bool {
        guard let r = renderer else { return false }
        let h = p.flatMap(hit)
        if h != r.scene.hover { r.scene.setHover(h); view?.setNeedsDisplayCompat() }
        return h != nil
    }

    // MARK: labels (native text over the Metal layer)

    private func label(_ key: String) -> CATextLayer {
        if let l = labels[key] { return l }
        let l = CATextLayer()
        l.alignmentMode = .center
        l.isWrapped = false
        l.truncationMode = .end
        #if os(macOS)
        l.contentsScale = NSScreen.main?.backingScaleFactor ?? 2
        #else
        l.contentsScale = UIScreen.main.scale
        #endif
        l.actions = ["position": NSNull(), "bounds": NSNull(), "contents": NSNull(), "opacity": NSNull()]
        labelHost.addSublayer(l)
        labels[key] = l
        return l
    }

    private func attributed(_ title: String, _ subtitle: String?, size: CGFloat, color: PlatformColor) -> NSAttributedString {
        let s = NSMutableAttributedString(string: title, attributes: [
            .font: PlatformFont.systemFont(ofSize: size, weight: .semibold), .foregroundColor: color,
        ])
        if let subtitle {
            s.append(NSAttributedString(string: "\n" + subtitle, attributes: [
                .font: PlatformFont.monospacedDigitSystemFont(ofSize: size * 0.78, weight: .regular),
                .foregroundColor: color.withAlphaComponent(0.62),
            ]))
        }
        return s
    }

    func layoutLabels(_ r: TopologyRenderer) {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        var used = Set<String>()
        let s = r.scene
        let zoom = r.camera.zoom
        let primary = PlatformColor(white: 0.95, alpha: 1)
        let fontSize = CGFloat(min(15, max(11, 12 * sqrt(zoom))))

        func place(_ key: String, _ text: NSAttributedString, at p: SIMD2<Float>, width: CGFloat, height: CGFloat, opacity: Float = 1) {
            let l = label(key)
            if l.string as? NSAttributedString != text { l.string = text }
            l.bounds = CGRect(x: 0, y: 0, width: width, height: height)
            l.position = CGPoint(x: CGFloat(p.x), y: CGFloat(p.y))
            l.opacity = opacity
            used.insert(key)
        }

        for n in s.nodes {
            let outer = s.sats.filter { $0.node == n.name }.map { $0.orbit.x + $0.size.x }.max() ?? (n.radius.x + 20)
            let p = r.worldToView(n.pos.value + SIMD2(0, max(n.radius.x + 26, outer + 4)))
            let sub = n.online ? "\(Int(n.cpuPct.rounded()))% CPU · \(Int((n.memFraction * 100).rounded()))% mem" : "offline"
            place("n:" + n.name, attributed(n.name + (n.anchor ? " ⚓︎" : ""), sub, size: fontSize, color: primary),
                  at: p + SIMD2(0, Float(fontSize) * 1.1), width: 200, height: fontSize * 2.6)
        }
        let cp = r.worldToView(s.clientPos + SIMD2(0, s.clientRadius + 12))
        place("client", attributed(s.clientName, nil, size: fontSize * 0.9, color: primary.withAlphaComponent(0.8)),
              at: cp + SIMD2(0, Float(fontSize) * 0.7), width: 220, height: fontSize * 1.5)

        // Service names when zoomed in or when their node is focused.
        let focusedNode: String? = {
            switch s.selection {
            case .node(let n)?: return n
            case .service(let name)?: return s.sats.first { $0.name == name }?.node
            default: return nil
            }
        }()
        for sat in s.sats where zoom > 1.25 || sat.node == focusedNode || sat.hover.target.x > 0 {
            let wp = s.satellitePosition(sat)
            let center = s.position(of: sat.node) ?? .zero
            let outward = simd_normalize(wp - center + SIMD2(0.0001, 0))
            let p = r.worldToView(wp) + outward * (sat.size.x * zoom + 10) * SIMD2(1, 1)
            let color: PlatformColor = sat.state == .failed ? PlatformColor(red: 1, green: 0.55, blue: 0.55, alpha: 1)
                : PlatformColor(white: 0.9, alpha: 1)
            let text = attributed(sat.name, nil, size: fontSize * 0.82, color: color)
            let width = CGFloat(sat.name.count) * fontSize * 0.55 + 12
            // Anchor text away from the node.
            let shift = SIMD2(Float(width / 2) * (outward.x >= 0 ? 1 : -1) * min(1, abs(outward.x) * 1.6), 0)
            place("s:" + sat.name, text, at: p + shift, width: width, height: fontSize * 1.3, opacity: sat.appear.x)
        }
        for (k, l) in labels where !used.contains(k) {
            l.removeFromSuperlayer()
            labels.removeValue(forKey: k)
        }
        CATransaction.commit()
    }
}

extension MTKView {
    func setNeedsDisplayCompat() {
        #if os(macOS)
        needsDisplay = true
        #else
        setNeedsDisplay()
        #endif
    }
}

#if os(macOS)
/// Flipped MTKView with mouse/trackpad navigation.
final class TopologyMTKView: MTKView {
    weak var coordinator: TopologyCoordinator?
    private var dragOrigin: NSPoint?
    private var dragged = false
    private var tracking: NSTrackingArea?
    private let overlay = LabelOverlay()

    final class LabelOverlay: NSView {
        override var isFlipped: Bool { true }
        override func hitTest(_ point: NSPoint) -> NSView? { nil }
    }

    override var isFlipped: Bool { true }
    override var acceptsFirstResponder: Bool { true }

    func install(_ c: TopologyCoordinator) {
        coordinator = c
        overlay.wantsLayer = true
        overlay.frame = bounds
        overlay.autoresizingMask = [.width, .height]
        addSubview(overlay)
        overlay.layer?.addSublayer(c.labelHost)
    }

    override func layout() {
        super.layout()
        coordinator?.labelHost.frame = overlay.bounds
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        if let tracking { removeTrackingArea(tracking) }
        let t = NSTrackingArea(rect: bounds, options: [.mouseMoved, .mouseEnteredAndExited, .activeInKeyWindow, .inVisibleRect],
                               owner: self, userInfo: nil)
        addTrackingArea(t)
        tracking = t
    }

    private func point(_ e: NSEvent) -> CGPoint { convert(e.locationInWindow, from: nil) }

    override func mouseMoved(with e: NSEvent) {
        let onTarget = coordinator?.hover(at: point(e)) ?? false
        (onTarget ? NSCursor.pointingHand : NSCursor.arrow).set()
    }
    override func mouseExited(with e: NSEvent) { _ = coordinator?.hover(at: nil); NSCursor.arrow.set() }

    override func mouseDown(with e: NSEvent) {
        dragOrigin = point(e)
        dragged = false
        if e.clickCount == 2 { coordinator?.doubleTap(at: point(e)) }
    }
    override func mouseDragged(with e: NSEvent) {
        guard let o = dragOrigin else { return }
        let p = point(e)
        let d = CGSize(width: p.x - o.x, height: p.y - o.y)
        if abs(d.width) + abs(d.height) > 2 { dragged = true }
        coordinator?.pan(by: d)
        dragOrigin = p
        NSCursor.closedHand.set()
    }
    override func mouseUp(with e: NSEvent) {
        if !dragged, e.clickCount == 1 { coordinator?.tap(at: point(e)) }
        dragOrigin = nil
        NSCursor.arrow.set()
    }
    override func scrollWheel(with e: NSEvent) {
        let p = point(e)
        if e.hasPreciseScrollingDeltas && !e.modifierFlags.contains(.command) {
            coordinator?.pan(by: CGSize(width: e.scrollingDeltaX, height: e.scrollingDeltaY))
        } else {
            let f = Float(exp(e.scrollingDeltaY * (e.hasPreciseScrollingDeltas ? 0.01 : 0.08)))
            coordinator?.zoom(by: f, around: SIMD2(Float(p.x), Float(p.y)))
        }
    }
    override func magnify(with e: NSEvent) {
        let p = point(e)
        coordinator?.zoom(by: Float(1 + e.magnification), around: SIMD2(Float(p.x), Float(p.y)))
    }
    override func smartMagnify(with e: NSEvent) { coordinator?.doubleTap(at: point(e)) }
}

struct TopologyMetalView: NSViewRepresentable {
    var input: TopologyInput
    var onSelect: (TopologySelection?) -> Void
    var onOpen: (TopologySelection) -> Void

    func makeCoordinator() -> TopologyCoordinator { TopologyCoordinator() }

    func makeNSView(context: Context) -> NSView {
        let c = context.coordinator
        guard let r = c.renderer else { return NSHostingView(rootView: MetalUnavailableView()) }
        let v = TopologyMTKView(frame: .init(x: 0, y: 0, width: 800, height: 600), device: r.device)
        configure(v, r)
        v.install(c)
        c.view = v
        return v
    }

    func updateNSView(_ view: NSView, context: Context) {
        context.coordinator.onSelect = onSelect
        context.coordinator.onOpen = onOpen
        context.coordinator.apply(input)
    }
}
#else
final class TopologyMTKView: MTKView {
    weak var coordinator: TopologyCoordinator?
    private let overlay = UIView()

    func install(_ c: TopologyCoordinator) {
        coordinator = c
        overlay.isUserInteractionEnabled = false
        overlay.frame = bounds
        overlay.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        addSubview(overlay)
        overlay.layer.addSublayer(c.labelHost)
        let pinch = UIPinchGestureRecognizer(target: self, action: #selector(onPinch(_:)))
        let pan = UIPanGestureRecognizer(target: self, action: #selector(onPan(_:)))
        let tap = UITapGestureRecognizer(target: self, action: #selector(onTap(_:)))
        let dtap = UITapGestureRecognizer(target: self, action: #selector(onDoubleTap(_:)))
        dtap.numberOfTapsRequired = 2
        tap.require(toFail: dtap)
        [pinch, pan, tap, dtap].forEach(addGestureRecognizer)
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        coordinator?.labelHost.frame = overlay.bounds
    }

    private var lastPinch: CGFloat = 1
    @objc private func onPinch(_ g: UIPinchGestureRecognizer) {
        if g.state == .began { lastPinch = 1 }
        let p = g.location(in: self)
        coordinator?.zoom(by: Float(g.scale / lastPinch), around: SIMD2(Float(p.x), Float(p.y)))
        lastPinch = g.scale
    }
    @objc private func onPan(_ g: UIPanGestureRecognizer) {
        let t = g.translation(in: self)
        coordinator?.pan(by: CGSize(width: t.x, height: t.y))
        g.setTranslation(.zero, in: self)
    }
    @objc private func onTap(_ g: UITapGestureRecognizer) { coordinator?.tap(at: g.location(in: self)) }
    @objc private func onDoubleTap(_ g: UITapGestureRecognizer) { coordinator?.doubleTap(at: g.location(in: self)) }
}

struct TopologyMetalView: UIViewRepresentable {
    var input: TopologyInput
    var onSelect: (TopologySelection?) -> Void
    var onOpen: (TopologySelection) -> Void

    func makeCoordinator() -> TopologyCoordinator { TopologyCoordinator() }

    func makeUIView(context: Context) -> UIView {
        let c = context.coordinator
        guard let r = c.renderer else {
            let host = UIHostingController(rootView: MetalUnavailableView())
            return host.view
        }
        let v = TopologyMTKView(frame: .init(x: 0, y: 0, width: 400, height: 600), device: r.device)
        configure(v, r)
        v.install(c)
        c.view = v
        return v
    }

    func updateUIView(_ view: UIView, context: Context) {
        context.coordinator.onSelect = onSelect
        context.coordinator.onOpen = onOpen
        context.coordinator.apply(input)
    }
}
#endif

@MainActor
private func configure(_ v: MTKView, _ r: TopologyRenderer) {
    v.colorPixelFormat = .bgra8Unorm
    v.clearColor = MTLClearColor(red: 0.012, green: 0.018, blue: 0.045, alpha: 1)
    v.framebufferOnly = true
    v.preferredFramesPerSecond = 60
    v.sampleCount = 1
    v.autoResizeDrawable = true
    v.delegate = r
    #if os(iOS)
    v.isOpaque = true
    v.backgroundColor = .black
    #endif
}

struct MetalUnavailableView: View {
    var body: some View {
        ContentUnavailableView("Topology unavailable", systemImage: "cube.transparent",
                               description: Text("This device doesn't support Metal. Use the list below."))
    }
}
