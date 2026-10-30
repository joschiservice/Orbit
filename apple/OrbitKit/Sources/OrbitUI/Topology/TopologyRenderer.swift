import Foundation
import Metal
import MetalKit
import OrbitKit
import QuartzCore
import simd

/// Per-instance data; layout matches `Instance` in Topology.metal (48 bytes).
struct TopologyInstance {
    var a: SIMD2<Float>
    var b: SIMD2<Float>
    var color: SIMD4<Float>
    var params: SIMD4<Float>

    enum Kind: Float { case disc = 0, arc, bead, pulse, vignette, line, track, trackGlow, dot, halo }

    static func circle(_ kind: Kind, _ c: SIMD2<Float>, r: Float, color: SIMD4<Float>, z: Float = 0, w: Float = 0) -> Self {
        .init(a: c, b: .zero, color: color, params: SIMD4(r, kind.rawValue, z, w))
    }
    static func line(_ a: SIMD2<Float>, _ b: SIMD2<Float>, halfWidth: Float, color: SIMD4<Float>, intensity: Float) -> Self {
        .init(a: a, b: b, color: color, params: SIMD4(halfWidth, Kind.line.rawValue, intensity, 0))
    }
}

/// Matches `Uniforms` in Topology.metal (48 bytes).
struct TopologyUniforms {
    var viewSize: SIMD2<Float>
    var camera: SIMD2<Float>
    var zoom: Float
    var time: Float
    var motion: Float
    var pad0: Float = 0
    var parallax: SIMD2<Float>
    var pad1: SIMD2<Float> = .zero
}

/// Camera with springy transitions; user gestures move it directly.
struct TopologyCamera {
    var center = Spring<SIMD2<Float>>(.zero)
    var logZoom = Spring1(scalar: 0)
    /// While true the camera keeps fitting the content (until the user pans/zooms).
    var autoFit = true

    var zoom: Float { exp(logZoom.x) }

    mutating func setDirect(center c: SIMD2<Float>? = nil, zoom z: Float? = nil) {
        if let c { center.value = c; center.target = c; center.velocity = .zero }
        if let z { let l = log(z); logZoom.value = SIMD2(l, 0); logZoom.target = SIMD2(l, 0); logZoom.velocity = .zero }
    }
    mutating func animate(center c: SIMD2<Float>, zoom z: Float) {
        center.target = c
        logZoom.set(log(z))
    }
    mutating func step(_ dt: Float, snap: Bool) {
        if snap { center.snap(); logZoom.snap() } else {
            center.step(dt, stiffness: 55, damping: 14)
            logZoom.step(dt, stiffness: 55, damping: 14)
        }
    }
}

/// Renders a `TopologyScene` with one instanced draw call per frame.
@MainActor
final class TopologyRenderer: NSObject {
    /// Graphite background (matches `OrbitTheme.canvas`).
    static let clearColor = MTLClearColor(red: 0.047, green: 0.051, blue: 0.067, alpha: 1)
    let device: MTLDevice
    private let queue: MTLCommandQueue
    private let pipeline: MTLRenderPipelineState
    private var buffers: [MTLBuffer] = []
    private var bufferIndex = 0
    private let inflight = DispatchSemaphore(value: 3)
    private let capacity = 6000
    private var instances: [TopologyInstance] = []
    private var lastTime = CACurrentMediaTime()

    let scene = TopologyScene()
    var camera = TopologyCamera()
    /// Points reserved on the trailing side (inspector overlay) when centering a selection.
    var trailingInset: Float = 0
    /// Points covered at the top (status header) and bottom (attention cards); kept clear when fitting.
    var topInset: Float = 0
    var bottomInset: Float = 0
    var viewSize = SIMD2<Float>(800, 600)
    var reduceMotion = false {
        didSet { scene.reduceMotion = reduceMotion }
    }
    /// Called after each frame with the current camera so label overlays can follow.
    var afterFrame: ((TopologyRenderer) -> Void)?

    static func make() -> TopologyRenderer? {
        guard let device = MTLCreateSystemDefaultDevice() else { return nil }
        return try? TopologyRenderer(device: device)
    }

    init(device: MTLDevice) throws {
        self.device = device
        guard let queue = device.makeCommandQueue() else { throw OrbitError(.internal, "no command queue") }
        self.queue = queue
        let library = try TopologyRenderer.library(device)
        let desc = MTLRenderPipelineDescriptor()
        desc.label = "Orbit topology"
        desc.vertexFunction = library.makeFunction(name: "topology_vertex")
        desc.fragmentFunction = library.makeFunction(name: "topology_fragment")
        let att = desc.colorAttachments[0]!
        att.pixelFormat = .bgra8Unorm
        att.isBlendingEnabled = true
        att.rgbBlendOperation = .add
        att.alphaBlendOperation = .add
        att.sourceRGBBlendFactor = .one
        att.destinationRGBBlendFactor = .oneMinusSourceAlpha
        att.sourceAlphaBlendFactor = .one
        att.destinationAlphaBlendFactor = .oneMinusSourceAlpha
        pipeline = try device.makeRenderPipelineState(descriptor: desc)
        super.init()
        for _ in 0..<3 {
            if let b = device.makeBuffer(length: MemoryLayout<TopologyInstance>.stride * capacity, options: .storageModeShared) {
                buffers.append(b)
            }
        }
    }

    private static func library(_ device: MTLDevice) throws -> MTLLibrary {
        let url = Bundle.module.url(forResource: "Topology", withExtension: "metal")
            ?? Bundle.module.url(forResource: "Topology", withExtension: "metal", subdirectory: "Shaders")
        guard let url, let source = try? String(contentsOf: url, encoding: .utf8) else {
            throw OrbitError(.internal, "Topology.metal missing from bundle")
        }
        let opts = MTLCompileOptions()
        opts.mathMode = .fast
        return try device.makeLibrary(source: source, options: opts)
    }

    // MARK: coordinate transforms

    func worldToView(_ w: SIMD2<Float>) -> SIMD2<Float> {
        (w - camera.center.value) * camera.zoom + viewSize / 2
    }
    func viewToWorld(_ p: SIMD2<Float>) -> SIMD2<Float> {
        (p - viewSize / 2) / camera.zoom + camera.center.value
    }

    // MARK: camera targets

    func fitTargets() -> (center: SIMD2<Float>, zoom: Float) {
        if case .node(let name)? = scene.selection, let c = scene.clusterBounds(name) {
            return focus(center: c.center, radius: c.radius)
        }
        if case .service(let name)? = scene.selection, let s = scene.sats.first(where: { $0.name == name }),
           let c = scene.clusterBounds(s.node) {
            return focus(center: c.center, radius: c.radius * 0.9)
        }
        let b = scene.bounds()
        let size = simd_max(b.max - b.min, SIMD2(200, 200))
        let usable = SIMD2(max(200, viewSize.x - trailingInset * 0.6), max(200, viewSize.y - topInset - bottomInset))
            * (viewSize.x < 600 ? 0.86 : 0.9)
        let zoom = min(1.6, max(0.25, min(usable.x / size.x, usable.y / size.y)))
        var center = (b.min + b.max) / 2
        center.x += (trailingInset * 0.3) / zoom
        center.y -= ((topInset - bottomInset) / 2) / zoom
        return (center, zoom)
    }

    private func focus(center: SIMD2<Float>, radius: Float) -> (center: SIMD2<Float>, zoom: Float) {
        let usableW = max(220, viewSize.x - trailingInset)
        let usableH = max(220, viewSize.y - topInset)
        let zoom = min(2.0, max(0.4, min(usableW, usableH) * 0.8 / (2 * radius)))
        var c = center
        c.x += (trailingInset / 2) / zoom   // keep the cluster centered in the visible area
        c.y -= (topInset / 2) / zoom
        return (c, zoom)
    }

    func refit(animated: Bool = true) {
        let t = fitTargets()
        if animated && !reduceMotion { camera.animate(center: t.center, zoom: t.zoom) } else { camera.setDirect(center: t.center, zoom: t.zoom) }
    }

    // MARK: frame

    /// Advances animation + camera by `dt` seconds.
    func advance(_ dt: Float) {
        scene.step(dt)
        if camera.autoFit {
            let t = fitTargets()
            camera.animate(center: t.center, zoom: t.zoom)
        }
        camera.step(dt, snap: reduceMotion)
    }

    func render(in view: MTKView) {
        let now = CACurrentMediaTime()
        let dt = Float(min(0.1, now - lastTime))
        lastTime = now
        advance(dt)
        buildInstances()
        guard !buffers.isEmpty, let pass = view.currentRenderPassDescriptor, let drawable = view.currentDrawable else {
            afterFrame?(self)
            return
        }
        inflight.wait()
        guard let cmd = queue.makeCommandBuffer() else { inflight.signal(); return }
        encode(cmd, pass, scale: 1)
        let sem = inflight
        cmd.addCompletedHandler { _ in sem.signal() }
        cmd.present(drawable)
        cmd.commit()
        afterFrame?(self)
    }

    private func encode(_ cmd: MTLCommandBuffer, _ pass: MTLRenderPassDescriptor, scale: Float) {
        bufferIndex = (bufferIndex + 1) % buffers.count
        let buffer = buffers[bufferIndex]
        let count = min(instances.count, capacity)
        instances.withUnsafeBytes { raw in
            buffer.contents().copyMemory(from: raw.baseAddress!, byteCount: count * MemoryLayout<TopologyInstance>.stride)
        }
        var uniforms = TopologyUniforms(
            viewSize: viewSize, camera: camera.center.value, zoom: camera.zoom, time: scene.time,
            motion: reduceMotion ? 0 : 1, parallax: -camera.center.value * 0.08 * camera.zoom)
        guard let enc = cmd.makeRenderCommandEncoder(descriptor: pass) else { return }
        enc.label = "topology"
        enc.setRenderPipelineState(pipeline)
        enc.setVertexBuffer(buffer, offset: 0, index: 0)
        enc.setVertexBytes(&uniforms, length: MemoryLayout<TopologyUniforms>.stride, index: 1)
        enc.setFragmentBytes(&uniforms, length: MemoryLayout<TopologyUniforms>.stride, index: 1)
        if count > 0 {
            enc.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 6, instanceCount: count)
        }
        enc.endEncoding()
    }

    /// Offscreen render (tests, previews, debug snapshots). `size` in points, `scale` pixels per point.
    func snapshot(size: SIMD2<Float>, scale: Int = 2, warmupSeconds: Float = 3) -> CGImage? {
        viewSize = size
        let steps = Int(warmupSeconds * 60)
        for _ in 0..<steps { advance(1 / 60) }
        buildInstances()
        let w = Int(size.x) * scale, h = Int(size.y) * scale
        let desc = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .bgra8Unorm, width: w, height: h, mipmapped: false)
        desc.usage = [.renderTarget, .shaderRead]
        desc.storageMode = .shared
        guard let tex = device.makeTexture(descriptor: desc), let cmd = queue.makeCommandBuffer() else { return nil }
        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = tex
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        pass.colorAttachments[0].clearColor = TopologyRenderer.clearColor
        encode(cmd, pass, scale: Float(scale))
        cmd.commit()
        cmd.waitUntilCompleted()
        var bytes = [UInt8](repeating: 0, count: w * h * 4)
        tex.getBytes(&bytes, bytesPerRow: w * 4, from: MTLRegionMake2D(0, 0, w, h), mipmapLevel: 0)
        for i in stride(from: 0, to: bytes.count, by: 4) { bytes[i + 3] = 255 }
        guard let provider = CGDataProvider(data: Data(bytes) as CFData) else { return nil }
        return CGImage(width: w, height: h, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: w * 4,
                       space: CGColorSpaceCreateDeviceRGB(),
                       bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.noneSkipFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue),
                       provider: provider, decode: nil, shouldInterpolate: false, intent: .defaultIntent)
    }

    private func buildInstances() {
        instances.removeAll(keepingCapacity: true)
        let zoom = camera.zoom
        let px = 1 / zoom   // one point in world units
        let s = scene
        let white = TopologyColor.track

        // Background: a soft graphite light behind the content and faint field rings
        // around the anchor (or first node).
        let b = s.bounds()
        let mid = (b.min + b.max) / 2
        let span = simd_length(b.max - b.min)
        instances.append(.circle(.vignette, mid, r: max(600, span * 0.75), color: SIMD4(0.10, 0.11, 0.16, 0.9)))
        if let hub = s.nodes.first(where: \.anchor) ?? s.nodes.first {
            let base = s.edgeRadius(of: hub.name)
            for (i, k) in [1.45, 2.2, 3.0].enumerated() {
                let r = base * Float(k)
                instances.append(.circle(.track, hub.pos.value, r: r, color: SIMD4(white.x, white.y, white.z, 0.035 - Float(i) * 0.006),
                                         z: 0.5 * px / r))
            }
        }

        // Edges + traffic pulses. Edges attach to the outermost service track.
        for e in s.edges {
            guard let pa = s.position(of: e.a), let pb = s.position(of: e.b) else { continue }
            let ra = s.edgeRadius(of: e.a), rb = s.edgeRadius(of: e.b)
            let d = pb - pa
            let len = simd_length(d)
            guard len > ra + rb + 4 else { continue }
            let dir = d / len
            let a = pa + dir * ra, bb = pb - dir * rb
            let online = e.a == TopologyScene.clientID
                ? (s.nodes.first { $0.name == e.b }?.onlineF.x ?? 0)
                : min(s.nodes.first { $0.name == e.a }?.onlineF.x ?? 0, s.nodes.first { $0.name == e.b }?.onlineF.x ?? 0)
            let c = TopologyColor.edge
            instances.append(.line(a, bb, halfWidth: 0.5 * px, color: SIMD4(c.x, c.y, c.z, 0.12 + 0.12 * online), intensity: 1))
            guard !reduceMotion, online > 0.05 else { continue }
            let t = e.traffic.x
            let segLen = simd_length(bb - a)
            let lengthScale = 220 / max(segLen, 60)   // similar on-screen speed regardless of edge length
            let count = 1 + Int(t * 2.5)
            for (travel, sign) in [(e.travelFwd, Float(1)), (e.travelBack, Float(-1))] {
                for i in 0..<count {
                    var u = (Float(i) / Float(count) + travel * lengthScale).truncatingRemainder(dividingBy: 1)
                    if sign < 0 { u = 1 - u }
                    let fade = min(1, min(u, 1 - u) * 6)
                    let p = a + (bb - a) * u
                    let pc = TopologyColor.pulse
                    instances.append(.circle(.pulse, p, r: 7 * max(1, px * 0.8), color: SIMD4(pc.x, pc.y, pc.z, (0.55 + 0.45 * t) * fade * online)))
                }
            }
        }

        // Nodes: glass disc, CPU gauge, memory gauge.
        for n in s.nodes {
            let r = n.radius.x * (0.92 + 0.08 * n.appear.x) * (1 + 0.03 * n.hover.x)
            let tint = TopologyColor.accent
            instances.append(.circle(.disc, n.pos.value, r: r, color: SIMD4(tint.x, tint.y, tint.z, n.appear.x),
                                     z: min(1, n.selected.x + n.hover.x * 0.35), w: n.onlineF.x))
            let gaugeAlpha = n.appear.x * (0.25 + 0.75 * n.onlineF.x)
            let cpuR = r + 14, memR = r + 22
            instances.append(.circle(.arc, n.pos.value, r: cpuR, color: SIMD4(tint.x, tint.y, tint.z, gaugeAlpha),
                                     z: n.online ? max(0.005, n.cpu.x) : 0, w: 3 / cpuR))
            let m = TopologyColor.memory
            instances.append(.circle(.arc, n.pos.value, r: memR, color: SIMD4(m.x, m.y, m.z, 0.65 * gaugeAlpha),
                                     z: n.online ? max(0.005, n.mem.x) : 0, w: 3 / memR))
            // Service tracks.
            let orbits = Set(s.sats.filter { $0.node == n.name }.map { Int($0.orbit.target.x) })
            for o in orbits {
                let rr = s.sats.first { $0.node == n.name && Int($0.orbit.target.x) == o }?.orbit.x ?? Float(o)
                instances.append(.circle(.track, n.pos.value, r: rr, color: SIMD4(white.x, white.y, white.z, (0.08 + 0.03 * n.selected.x) * n.appear.x),
                                         z: 0.5 * px / rr))
            }
        }

        // Client device: a small glass disc (its icon is drawn by the label overlay).
        let clientSelected: Float = s.selection == .client ? 1 : 0
        let a = TopologyColor.accent
        instances.append(.circle(.disc, s.clientPos, r: s.clientRadius, color: SIMD4(a.x, a.y, a.z, 1), z: clientSelected, w: 1))

        // Services: lit stretch of the track, failure glow, bead, status badge.
        for sat in s.sats {
            guard let center = s.position(of: sat.node) else { continue }
            let p = s.satellitePosition(sat)
            let appear = sat.appear.x
            let c = sat.color.value
            let glowA: Float = switch sat.state { case .failed: 0.95; case .stopped: 0.4; default: 0.8 }
            instances.append(.circle(.trackGlow, center, r: sat.orbit.x, color: SIMD4(c.x, c.y, c.z, glowA * appear),
                                     z: atan2(p.y - center.y, p.x - center.x), w: 1.25 * px / sat.orbit.x))
            if sat.state == .failed {
                instances.append(.circle(.halo, p, r: 34, color: SIMD4(c.x, c.y, c.z, 0.45 * appear)))
            }
            let size = max(sat.size.x * appear, 0.01) * (1 + 0.12 * sat.hover.x)
            instances.append(.circle(.bead, p, r: size, color: SIMD4(c.x, c.y, c.z, appear),
                                     z: TopologyColor.code(sat.state), w: sat.selected.x))
            if sat.state == .running || sat.state == .starting {
                let bp = p + SIMD2(0.72, -0.72) * size
                instances.append(.circle(.dot, bp, r: 3.6 * min(1.2, max(0.8, px * 1.2)), color: SIMD4(c.x, c.y, c.z, appear),
                                         w: sat.state == .starting ? 1 : 0))
            }
        }
    }
}

extension TopologyRenderer: MTKViewDelegate {
    func mtkView(_ view: MTKView, drawableSizeWillChange size: CGSize) {
        viewSize = SIMD2(Float(view.bounds.width), Float(view.bounds.height))
        if camera.autoFit { refit(animated: false) }
    }

    func draw(in view: MTKView) {
        viewSize = SIMD2(Float(view.bounds.width), Float(view.bounds.height))
        scene.setPortrait(viewSize.y > viewSize.x * 1.25 && viewSize.x < 600)
        render(in: view)
    }
}

/// Small deterministic RNG so the starfield is stable across launches.
struct SplitMix: RandomNumberGenerator {
    var state: UInt64
    init(seed: UInt64) { state = seed }
    mutating func next() -> UInt64 {
        state &+= 0x9E37_79B9_7F4A_7C15
        var z = state
        z = (z ^ (z >> 30)) &* 0xBF58_476D_1CE4_E5B9
        z = (z ^ (z >> 27)) &* 0x94D0_49BB_1331_11EB
        return z ^ (z >> 31)
    }
}
