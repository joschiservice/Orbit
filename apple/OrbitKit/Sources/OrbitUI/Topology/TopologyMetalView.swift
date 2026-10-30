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
    /// SF Symbol per service (from its spec); missing entries are guessed from the name.
    var icons: [String: String] = [:]
    var selection: TopologySelection?
    var clientName: String
    var reduceMotion: Bool
    var trailingInset: CGFloat
    var topInset: CGFloat = 0
    var bottomInset: CGFloat = 0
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
    private var images: [String: CALayer] = [:]
    private var symbolCache: [String: (CGImage, CGSize)] = [:]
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
        r.topInset = Float(input.topInset)
        r.bottomInset = Float(input.bottomInset)
        r.scene.clientName = input.clientName
        r.scene.update(nodes: input.nodes, services: input.services, icons: input.icons, selection: input.selection)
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

    // MARK: labels (native text and symbols over the Metal layer)

    private static var contentsScale: CGFloat {
        #if os(macOS)
        NSScreen.main?.backingScaleFactor ?? 2
        #else
        UIScreen.main.scale
        #endif
    }

    private func label(_ key: String) -> CATextLayer {
        if let l = labels[key] { return l }
        let l = CATextLayer()
        l.isWrapped = false
        l.truncationMode = .end
        l.contentsScale = Self.contentsScale
        l.actions = ["position": NSNull(), "bounds": NSNull(), "contents": NSNull(), "opacity": NSNull(),
                     "alignmentMode": NSNull(), "backgroundColor": NSNull(), "borderColor": NSNull()]
        labelHost.addSublayer(l)
        labels[key] = l
        return l
    }

    private func imageLayer(_ key: String) -> CALayer {
        if let l = images[key] { return l }
        let l = CALayer()
        l.contentsScale = Self.contentsScale
        l.contentsGravity = .resizeAspect
        l.actions = ["position": NSNull(), "bounds": NSNull(), "contents": NSNull(), "opacity": NSNull()]
        labelHost.addSublayer(l)
        images[key] = l
        return l
    }

    static func rounded(_ size: CGFloat, _ weight: PlatformFont.Weight) -> PlatformFont {
        let base = PlatformFont.systemFont(ofSize: size, weight: weight)
        #if os(macOS)
        return base.fontDescriptor.withDesign(.rounded).flatMap { NSFont(descriptor: $0, size: size) } ?? base
        #else
        return base.fontDescriptor.withDesign(.rounded).map { UIFont(descriptor: $0, size: size) } ?? base
        #endif
    }

    private func text(_ title: String, _ subtitle: String?, size: CGFloat, weight: PlatformFont.Weight = .medium,
                      color: PlatformColor, subColor: PlatformColor, align: NSTextAlignment, roundedTitle: Bool = false) -> NSAttributedString {
        let para = NSMutableParagraphStyle()
        para.alignment = align
        para.lineSpacing = 1
        let titleFont = roundedTitle ? Self.rounded(size, weight) : PlatformFont.systemFont(ofSize: size, weight: weight)
        let s = NSMutableAttributedString(string: title, attributes: [.font: titleFont, .foregroundColor: color, .paragraphStyle: para])
        if let subtitle, !subtitle.isEmpty {
            s.append(NSAttributedString(string: "\n" + subtitle, attributes: [
                .font: Self.rounded(roundedTitle ? max(9, size * 0.48) : size * 0.9, .regular), .foregroundColor: subColor,
                .paragraphStyle: para,
            ]))
        }
        return s
    }

    /// Tinted SF Symbol as a CGImage, cached by name/size/color.
    private func symbol(_ name: String, pointSize: CGFloat, color: PlatformColor) -> (CGImage, CGSize)? {
        let size = (pointSize * 2).rounded() / 2
        var r: CGFloat = 0, g: CGFloat = 0, b: CGFloat = 0, a: CGFloat = 0
        #if os(macOS)
        (color.usingColorSpace(.sRGB) ?? color).getRed(&r, green: &g, blue: &b, alpha: &a)
        #else
        color.getRed(&r, green: &g, blue: &b, alpha: &a)
        #endif
        let key = "\(name)|\(size)|\(Int(r * 255)),\(Int(g * 255)),\(Int(b * 255)),\(Int(a * 255))"
        if let hit = symbolCache[key] { return hit }
        #if os(macOS)
        let config = NSImage.SymbolConfiguration(pointSize: size, weight: .medium).applying(.init(paletteColors: [color]))
        guard let img = (NSImage(systemSymbolName: name, accessibilityDescription: nil)
                         ?? NSImage(systemSymbolName: "shippingbox", accessibilityDescription: nil))?.withSymbolConfiguration(config)
        else { return nil }
        var rect = CGRect(origin: .zero, size: img.size)
        let scale = Self.contentsScale
        let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: Int(img.size.width * scale), pixelsHigh: Int(img.size.height * scale),
                                   bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                                   colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)
        guard let rep else { return nil }
        rep.size = img.size
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
        img.draw(in: rect)
        NSGraphicsContext.restoreGraphicsState()
        rect = CGRect(origin: .zero, size: img.size)
        guard let cg = rep.cgImage else { return nil }
        let out = (cg, rect.size)
        #else
        let config = UIImage.SymbolConfiguration(pointSize: size, weight: .medium)
        guard let img = (UIImage(systemName: name, withConfiguration: config) ?? UIImage(systemName: "shippingbox", withConfiguration: config))?
            .withTintColor(color, renderingMode: .alwaysOriginal) else { return nil }
        let rendered = UIGraphicsImageRenderer(size: img.size).image { _ in img.draw(at: .zero) }
        guard let cg = rendered.cgImage else { return nil }
        let out = (cg, img.size)
        #endif
        if symbolCache.count > 400 { symbolCache.removeAll() }
        symbolCache[key] = out
        return out
    }

    private func textSize(_ s: NSAttributedString) -> CGSize {
        let r = s.boundingRect(with: CGSize(width: 1000, height: 1000), options: [.usesLineFragmentOrigin], context: nil)
        return CGSize(width: ceil(r.width) + 2, height: ceil(r.height) + 1)
    }

    func layoutLabels(_ r: TopologyRenderer) {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        var used = Set<String>()
        var usedImages = Set<String>()
        let s = r.scene
        let zoom = r.camera.zoom
        let primary = PlatformColor(red: 0.95, green: 0.953, blue: 0.973, alpha: 1)
        let secondary = PlatformColor(red: 0.616, green: 0.635, blue: 0.698, alpha: 1)
        let tertiary = PlatformColor(red: 0.541, green: 0.561, blue: 0.627, alpha: 1)
        let coral = PlatformColor(red: 1, green: 0.69, blue: 0.659, alpha: 1)

        /// Places text with its left / center / right edge at `p` (view points), vertically centered.
        func place(_ key: String, _ str: NSAttributedString, at p: SIMD2<Float>, align: NSTextAlignment, opacity: Float = 1,
                   chip: Bool = false) {
            let l = label(key)
            if l.string as? NSAttributedString != str { l.string = str }
            var size = textSize(str)
            if chip { size.width += 16; size.height += 4 }
            l.alignmentMode = chip ? .center : (align == .left ? .left : align == .right ? .right : .center)
            l.bounds = CGRect(origin: .zero, size: size)
            let dx: CGFloat = align == .left ? size.width / 2 : align == .right ? -size.width / 2 : 0
            l.position = CGPoint(x: CGFloat(p.x) + dx, y: CGFloat(p.y))
            l.opacity = opacity
            if chip {
                l.backgroundColor = CGColor(red: 0.078, green: 0.086, blue: 0.118, alpha: 0.95)
                l.borderColor = CGColor(gray: 1, alpha: 0.08)
                l.borderWidth = 1
                l.cornerRadius = size.height / 2
            }
            used.insert(key)
        }

        func icon(_ key: String, _ name: String, at p: SIMD2<Float>, pointSize: CGFloat, color: PlatformColor, opacity: Float = 1) {
            guard let (img, size) = symbol(name, pointSize: pointSize, color: color) else { return }
            let l = imageLayer(key)
            if l.contents == nil || (l.contents as! CGImage) !== img { l.contents = img }
            l.bounds = CGRect(origin: .zero, size: size)
            l.position = CGPoint(x: CGFloat(p.x), y: CGFloat(p.y))
            l.opacity = opacity
            usedImages.insert(key)
        }

        // Nodes: name and load inside the disc; below it when the disc is small on screen.
        for n in s.nodes {
            let rView = CGFloat(n.radius.x * zoom)
            let center = r.worldToView(n.pos.value)
            let sub = n.online ? "\(Int(n.cpuPct.rounded()))% · \(Int((n.memFraction * 100).rounded()))%" : "offline"
            let alpha = n.appear.x * (n.online ? 1 : 0.7)
            if rView >= 26 {
                let size = min(28, max(11, rView * 0.34))
                let str = text(n.name, sub, size: size, weight: .semibold, color: primary, subColor: secondary, align: .center, roundedTitle: true)
                let lift: Float = n.anchor ? Float(size) * 0.35 : 0
                place("n:" + n.name, str, at: center - SIMD2(0, lift), align: .center, opacity: alpha)
                if n.anchor {
                    place("na:" + n.name, text("⚓︎", nil, size: size * 0.5, color: tertiary, subColor: tertiary, align: .center),
                          at: center + SIMD2(0, Float(size) * 1.3), align: .center, opacity: alpha)
                }
            } else {
                let str = text(n.name + (n.anchor ? " ⚓︎" : ""), sub, size: 12, weight: .semibold, color: primary, subColor: secondary,
                               align: .center)
                place("n:" + n.name, str, at: center + SIMD2(0, Float(rView) + 30 + 16), align: .center, opacity: alpha)
            }
        }

        // Client: device glyph inside its disc, name below.
        let cc = r.worldToView(s.clientPos)
        let cr = CGFloat(s.clientRadius * zoom)
        #if os(macOS)
        let deviceSymbol = "laptopcomputer"
        #else
        let deviceSymbol = UIDevice.current.userInterfaceIdiom == .pad ? "ipad" : "iphone"
        #endif
        icon("client.icon", deviceSymbol, at: cc, pointSize: max(9, min(22, cr * 0.75)), color: PlatformColor(white: 0.8, alpha: 1))
        place("client", text(s.clientName, nil, size: 12, color: PlatformColor(white: 0.8, alpha: 1), subColor: secondary, align: .center),
              at: cc + SIMD2(0, Float(cr) + 14), align: .center)

        // Latency on client ↔ node edges, at the midpoint of the visible line.
        for n in s.nodes where n.online {
            guard let ms = n.latencyMs else { continue }
            let pa = s.clientPos, pb = n.pos.value
            let d = pb - pa
            let len = simd_length(d)
            guard len > 1 else { continue }
            let dir = d / len
            let a = pa + dir * s.edgeRadius(of: TopologyScene.clientID), b = pb - dir * s.edgeRadius(of: n.name)
            guard simd_length(b - a) * zoom > 90 else { continue }
            let str = text(ms < 10 ? String(format: "%.1f ms", ms) : "\(Int(ms.rounded())) ms", nil, size: 10.5, color: tertiary,
                           subColor: tertiary, align: .center)
            place("lat:" + n.name, str, at: r.worldToView((a + b) / 2), align: .center, opacity: n.appear.x, chip: true)
        }

        // Services: icon inside the bead; name + status outside, anchored away from the node.
        let focusedNode: String? = {
            switch s.selection {
            case .node(let n)?: return n
            case .service(let name)?: return s.sats.first { $0.name == name }?.node
            default: return nil
            }
        }()
        for sat in s.sats {
            let wp = s.satellitePosition(sat)
            let beadView = CGFloat(sat.size.x * zoom)
            let iconColor: PlatformColor = switch sat.state {
            case .failed: coral
            case .stopped, .unknown: tertiary
            default: PlatformColor(red: 0.875, green: 0.89, blue: 0.933, alpha: 1)
            }
            if beadView >= 6 {
                icon("si:" + sat.name, sat.icon, at: r.worldToView(wp), pointSize: max(6, min(15, beadView * 0.78)), color: iconColor,
                     opacity: sat.appear.x * (sat.state == .stopped ? 0.8 : 1))
            }
            guard beadView >= 8 || sat.node == focusedNode || sat.hover.target.x > 0 else { continue }
            guard let center = s.position(of: sat.node) else { continue }
            let outward = simd_normalize(wp - center + SIMD2(0.0001, 0))
            let p = r.worldToView(wp) + outward * Float(beadView + 14)
            let sub: String = switch sat.state {
            case .running: "\(Int(sat.cpuPct.rounded()))%"
            case .starting: "starting"
            case .stopped: "stopped"
            case .failed: "failed"
            case .unknown: "unknown"
            }
            let nameColor: PlatformColor = switch sat.state {
            case .failed: coral
            case .stopped, .unknown: tertiary
            default: PlatformColor(red: 0.83, green: 0.843, blue: 0.878, alpha: 1)
            }
            let size = CGFloat(min(13, max(11, 12 * sqrt(zoom))))
            let align: NSTextAlignment = abs(outward.x) < 0.25 ? .center : (outward.x > 0 ? .left : .right)
            let str = text(sat.name, sub, size: size, color: nameColor, subColor: tertiary, align: align)
            // Centered labels (straight above/below) sit fully outside the bead.
            let vshift: Float = align == .center ? Float(textSize(str).height / 2) * (outward.y > 0 ? 1 : -1) : 0
            place("s:" + sat.name, str, at: p + SIMD2(0, vshift), align: align, opacity: sat.appear.x)
        }
        for (k, l) in labels where !used.contains(k) {
            l.removeFromSuperlayer()
            labels.removeValue(forKey: k)
        }
        for (k, l) in images where !usedImages.contains(k) {
            l.removeFromSuperlayer()
            images.removeValue(forKey: k)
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
    v.clearColor = TopologyRenderer.clearColor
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
