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

    enum Kind: Float { case orb = 0, arc, satellite, particle, star, line, orbit, select, nebula }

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
    let device: MTLDevice
    private let queue: MTLCommandQueue
    private let pipeline: MTLRenderPipelineState
    private var buffers: [MTLBuffer] = []
    private var bufferIndex = 0
    private let inflight = DispatchSemaphore(value: 3)
    private let capacity = 6000
    private var instances: [TopologyInstance] = []
    private var stars: [TopologyInstance] = []
    private var lastTime = CACurrentMediaTime()

    let scene = TopologyScene()
    var camera = TopologyCamera()
    /// Points reserved on the trailing side (inspector overlay) when centering a selection.
    var trailingInset: Float = 0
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
        att.destinationRGBBlendFactor = .one
        att.sourceAlphaBlendFactor = .one
        att.destinationAlphaBlendFactor = .one
        pipeline = try device.makeRenderPipelineState(descriptor: desc)
        super.init()
        for _ in 0..<3 {
            if let b = device.makeBuffer(length: MemoryLayout<TopologyInstance>.stride * capacity, options: .storageModeShared) {
                buffers.append(b)
            }
        }
        makeStars()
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

    private func makeStars() {
        var rng = SplitMix(seed: 0x0B17)
        stars = (0..<260).map { i in
            let depth = Float.random(in: 0.15...1.0, using: &rng)
            let warm = Float.random(in: 0...1, using: &rng) < 0.15
            let color = warm ? SIMD4<Float>(1.0, 0.88, 0.75, 1) : SIMD4<Float>(0.75, 0.85, 1.0, 1)
            return TopologyInstance(
                a: SIMD2(Float.random(in: 0...4000, using: &rng), Float.random(in: 0...4000, using: &rng)),
                b: .zero,
                color: SIMD4(color.x, color.y, color.z, 0.25 + 0.55 * depth * depth),
                params: SIMD4(0.6 + depth * 1.3, TopologyInstance.Kind.star.rawValue, Float(i) * 0.618, depth))
        }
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
        let usable = SIMD2(max(200, viewSize.x - trailingInset * 0.6), viewSize.y) * (viewSize.x < 600 ? 0.72 : 0.86)
        let zoom = min(2.2, max(0.25, min(usable.x / size.x, usable.y / size.y)))
        var center = (b.min + b.max) / 2
        center.x += (trailingInset * 0.3) / zoom
        return (center, zoom)
    }

    private func focus(center: SIMD2<Float>, radius: Float) -> (center: SIMD2<Float>, zoom: Float) {
        let usableW = max(220, viewSize.x - trailingInset)
        let zoom = min(2.4, max(0.4, min(usableW, viewSize.y) * 0.62 / (2 * radius)))
        var c = center
        c.x += (trailingInset / 2) / zoom   // keep the cluster centered in the visible area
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
        pass.colorAttachments[0].clearColor = MTLClearColor(red: 0.012, green: 0.018, blue: 0.045, alpha: 1)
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

        // Background: soft nebula glows + stars.
        let b = s.bounds()
        let mid = (b.min + b.max) / 2
        instances.append(.circle(.nebula, mid + SIMD2(-120, -40), r: 520, color: SIMD4(0.10, 0.12, 0.35, 0.22)))
        instances.append(.circle(.nebula, mid + SIMD2(220, 80), r: 420, color: SIMD4(0.22, 0.08, 0.30, 0.14)))
        instances.append(contentsOf: stars)

        // Orbit paths.
        for n in s.nodes {
            let orbits = Set(s.sats.filter { $0.node == n.name }.map { Int($0.orbit.target.x) })
            for o in orbits {
                let r = s.sats.first { $0.node == n.name && Int($0.orbit.target.x) == o }?.orbit.x ?? Float(o)
                instances.append(.circle(.orbit, n.pos.value, r: r, color: SIMD4(0.45, 0.6, 1.0, 0.16 + 0.1 * n.selected.x) * n.appear.x))
            }
        }

        // Edges + traffic particles.
        for e in s.edges {
            guard let pa = s.position(of: e.a), let pb = s.position(of: e.b) else { continue }
            let ra = s.radius(of: e.a) + 6, rb = s.radius(of: e.b) + 6
            let d = pb - pa
            let len = simd_length(d)
            guard len > ra + rb + 4 else { continue }
            let dir = d / len
            let a = pa + dir * ra, bb = pb - dir * rb
            let t = e.traffic.x
            let online = e.a == TopologyScene.clientID
                ? (s.nodes.first { $0.name == e.b }?.onlineF.x ?? 0)
                : min(s.nodes.first { $0.name == e.a }?.onlineF.x ?? 0, s.nodes.first { $0.name == e.b }?.onlineF.x ?? 0)
            let edgeColor = simd_mix(SIMD4<Float>(0.3, 0.32, 0.4, 1), TopologyColor.edge, SIMD4(repeating: online))
            instances.append(.line(a, bb, halfWidth: max(0.8, 1.1 * px), color: SIMD4(edgeColor.x, edgeColor.y, edgeColor.z, 0.55),
                                   intensity: 0.45 + 0.55 * online))
            guard !reduceMotion, online > 0.05 else { continue }
            let segLen = simd_length(bb - a)
            let normal = SIMD2(-dir.y, dir.x)
            let maxCount = 22
            let density = 3 + Int(t * Float(maxCount - 3))
            let lengthScale = 300 / max(segLen, 60)   // similar on-screen speed regardless of edge length
            for (travel, sign) in [(e.travelFwd, Float(1)), (e.travelBack, Float(-1))] {
                for i in 0..<density {
                    var u = (Float(i) / Float(density) + travel * lengthScale).truncatingRemainder(dividingBy: 1)
                    if sign < 0 { u = 1 - u }
                    let edgeFade = min(1, min(u, 1 - u) * 8)
                    let p = a + (bb - a) * u + normal * (sign * 3.2 * px * 1.4)
                    let alpha = (0.35 + 0.65 * t) * edgeFade * online
                    let c = sign > 0 ? TopologyColor.particle : SIMD4<Float>(0.75, 0.6, 1.0, 1)
                    instances.append(.circle(.particle, p, r: max(2.2, 2.8 * px) * (0.8 + t * 0.6),
                                             color: SIMD4(c.x, c.y, c.z, alpha)))
                }
            }
        }

        // Client device.
        let clientSelected: Float = s.selection == .client ? 1 : 0
        instances.append(.circle(.orb, s.clientPos, r: s.clientRadius, color: TopologyColor.client * SIMD4(1, 1, 1, 0.85), z: clientSelected, w: 1))

        // Nodes: orb, CPU arc (outer), memory arc (inner track), selection ring.
        for n in s.nodes {
            let r = n.radius.x * (0.92 + 0.08 * n.appear.x) * (1 + 0.04 * n.hover.x)
            var c = n.color.value
            c.w = 0.55 + 0.45 * n.appear.x
            instances.append(.circle(.orb, n.pos.value, r: r, color: c, z: n.selected.x + n.hover.x * 0.5, w: n.onlineF.x))
            if n.online {
                let cpu = n.cpu.x
                instances.append(.circle(.arc, n.pos.value, r: r + 9, color: TopologyColor.load(cpu) * SIMD4(1, 1, 1, 0.95),
                                         z: max(0.01, cpu), w: 0.07))
                instances.append(.circle(.arc, n.pos.value, r: r + 17, color: SIMD4(0.55, 0.65, 1.0, 0.55),
                                         z: max(0.01, n.mem.x), w: 0.035))
            }
            if n.selected.x > 0.02 {
                // Outside the outermost satellite orbit so it never collides with services.
                let outer = s.sats.filter { $0.node == n.name }.map { $0.orbit.x + $0.size.x }.max() ?? (r + 20)
                instances.append(.circle(.select, n.pos.value, r: max(r + 24, outer + 8), color: SIMD4(0.8, 0.9, 1.0, 0.45 * n.selected.x)))
            }
        }

        // Service satellites.
        for sat in s.sats {
            let p = s.satellitePosition(sat)
            let size = max(sat.size.x * sat.appear.x, 0.01) * (1 + 0.25 * sat.hover.x)
            var c = sat.color.value
            c.w = sat.appear.x
            instances.append(.circle(.satellite, p, r: size, color: c, z: sat.pulse.x, w: sat.selected.x))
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
