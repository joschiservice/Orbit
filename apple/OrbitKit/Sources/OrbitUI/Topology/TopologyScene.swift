import Foundation
import OrbitKit
import simd

/// Critically-damped-ish spring used for every animated visual property.
struct Spring<V: SIMD> where V.Scalar == Float {
    var value: V
    var velocity: V = .zero
    var target: V

    init(_ v: V) { value = v; target = v }

    mutating func step(_ dt: Float, stiffness: Float = 90, damping: Float = 17) {
        // Semi-implicit Euler, sub-stepped for stability with long frames.
        let steps = max(1, Int((dt / (1.0 / 120.0)).rounded(.up)))
        let h = dt / Float(steps)
        for _ in 0..<steps {
            let force = (target - value) * stiffness - velocity * damping
            velocity += force * h
            value += velocity * h
        }
    }

    mutating func snap() { value = target; velocity = .zero }

    var settled: Bool {
        let d = target - value
        return (d * d).sum() < 1e-6 && (velocity * velocity).sum() < 1e-6
    }
}

typealias Spring1 = Spring<SIMD2<Float>>  // .x used; SIMD2 keeps the generic simple
extension Spring where V == SIMD2<Float> {
    init(scalar: Float) { self.init(SIMD2(scalar, 0)) }
    var x: Float { value.x }
    mutating func set(_ t: Float) { target = SIMD2(t, 0) }
}

/// Visual palette (display-referred RGB, used with additive blending).
enum TopologyColor {
    static let nodeOnline = SIMD4<Float>(0.55, 0.72, 1.0, 1)
    static let anchor = SIMD4<Float>(0.70, 0.60, 1.0, 1)
    static let offline = SIMD4<Float>(0.30, 0.33, 0.40, 1)
    static let client = SIMD4<Float>(0.92, 0.95, 1.0, 1)
    static let running = SIMD4<Float>(0.22, 0.92, 0.72, 1)
    static let starting = SIMD4<Float>(1.0, 0.72, 0.22, 1)
    static let stopped = SIMD4<Float>(0.42, 0.46, 0.52, 1)
    static let failed = SIMD4<Float>(1.0, 0.30, 0.32, 1)
    static let unknown = SIMD4<Float>(0.55, 0.45, 0.75, 1)
    static let edge = SIMD4<Float>(0.35, 0.55, 1.0, 1)
    static let particle = SIMD4<Float>(0.55, 0.85, 1.0, 1)

    static func state(_ s: RunState) -> SIMD4<Float> {
        switch s {
        case .running: running
        case .starting: starting
        case .stopped: stopped
        case .failed: failed
        case .unknown: unknown
        }
    }

    /// Teal → amber → red as load increases.
    static func load(_ f: Float) -> SIMD4<Float> {
        let teal = SIMD4<Float>(0.25, 0.95, 0.85, 1), amber = SIMD4<Float>(1.0, 0.75, 0.25, 1), red = SIMD4<Float>(1.0, 0.32, 0.30, 1)
        if f < 0.6 { return simd_mix(teal, amber, SIMD4(repeating: max(0, f - 0.25) / 0.35)) }
        return simd_mix(amber, red, SIMD4(repeating: min(1, (f - 0.6) / 0.3)))
    }
}

/// Layout + animation state for the topology. Pure CPU; the renderer turns it into
/// instances and the coordinator uses it for hit testing.
@MainActor
final class TopologyScene {
    struct NodeVis {
        var name: String
        var anchor: Bool
        var online: Bool
        var pos: Spring<SIMD2<Float>>
        var radius: Spring1
        var cpu: Spring1
        var mem: Spring1
        var color: Spring<SIMD4<Float>>
        var onlineF: Spring1
        var selected: Spring1
        var hover: Spring1 = .init(scalar: 0)
        var appear: Spring1 = .init(scalar: 0)
        var rx: Float = 0
        var tx: Float = 0
        var cpuPct: Double = 0
        var memFraction: Double = 0
    }

    struct SatVis {
        var name: String
        var node: String
        var state: RunState
        var angle: Float
        var speed: Float
        var orbit: Spring1
        var size: Spring1
        var color: Spring<SIMD4<Float>>
        var pulse: Spring1
        var selected: Spring1
        var hover: Spring1 = .init(scalar: 0)
        var appear: Spring1 = .init(scalar: 0)
        var slot: Int
    }

    struct EdgeVis: Hashable {
        var a: String
        var b: String
        var traffic: Spring1 = .init(scalar: 0)
        var travelFwd: Float = 0
        var travelBack: Float = 0
        static func == (l: EdgeVis, r: EdgeVis) -> Bool { l.a == r.a && l.b == r.b }
        func hash(into h: inout Hasher) { h.combine(a); h.combine(b) }
    }

    static let clientID = "__client__"

    private(set) var nodes: [NodeVis] = []
    private(set) var sats: [SatVis] = []
    private(set) var edges: [EdgeVis] = []
    var clientPos = SIMD2<Float>(0, 0)
    var clientRadius: Float = 16
    var clientName = "This device"
    var selection: TopologySelection?
    var hover: TopologySelection?
    var time: Float = 0
    var reduceMotion = false

    // MARK: update from model

    func update(nodes nodeViews: [NodeView], services: [ServiceState], selection: TopologySelection?) {
        self.selection = selection
        let sorted = nodeViews.sorted { a, b in a.anchor != b.anchor ? a.anchor : a.name < b.name }
        let n = sorted.count
        let ringR: Float = n <= 1 ? 280 : 320
        var targets: [String: SIMD2<Float>] = [:]
        for (i, nv) in sorted.enumerated() {
            // Nodes on an arc above the client.
            let span: Float = n <= 2 ? .pi / 3 : min(.pi * 1.1, Float(n - 1) * 0.55)
            let t: Float = n == 1 ? 0 : (Float(i) / Float(n - 1) - 0.5)
            let ang = -Float.pi / 2 + t * span * 2
            targets[nv.name] = SIMD2(cos(ang), sin(ang)) * ringR
        }
        clientPos = SIMD2(0, 40)

        var next: [NodeVis] = []
        for nv in sorted {
            let memGB = Float(nv.metrics?.memTotal ?? 8 << 30) / Float(1 << 30)
            let radius = min(60, 26 + 30 * sqrt(min(memGB, 128) / 64))
            let cpu = Float((nv.metrics?.cpuPct ?? 0) / 100)
            let mem = Float(nv.metrics?.memFraction ?? 0)
            let base = nv.online ? (nv.anchor ? TopologyColor.anchor : TopologyColor.nodeOnline) : TopologyColor.offline
            let isSel = selection == .node(nv.name)
            var v = nodes.first { $0.name == nv.name } ?? NodeVis(
                name: nv.name, anchor: nv.anchor, online: nv.online,
                pos: .init(targets[nv.name] ?? .zero), radius: .init(scalar: radius * 0.4), cpu: .init(scalar: 0),
                mem: .init(scalar: 0), color: .init(base), onlineF: .init(scalar: nv.online ? 1 : 0), selected: .init(scalar: 0))
            v.anchor = nv.anchor
            v.online = nv.online
            v.pos.target = targets[nv.name] ?? .zero
            v.radius.set(radius)
            v.cpu.set(cpu)
            v.mem.set(mem)
            v.color.target = base
            v.onlineF.set(nv.online ? 1 : 0)
            v.selected.set(isSel ? 1 : 0)
            v.appear.set(1)
            v.rx = Float(nv.metrics?.netRxBps ?? 0)
            v.tx = Float(nv.metrics?.netTxBps ?? 0)
            v.cpuPct = nv.metrics?.cpuPct ?? 0
            v.memFraction = nv.metrics?.memFraction ?? 0
            next.append(v)
        }
        nodes = next

        var nextSats: [SatVis] = []
        for node in nodes {
            let svcs = services.filter { $0.node == node.name }.sorted { $0.name < $1.name }
            for (i, s) in svcs.enumerated() {
                let ring = i / 6
                let perRing = min(6, svcs.count - ring * 6)
                let orbit = node.radius.target.x + 30 + Float(ring) * 24
                let memMB = Float(s.memBytes) / 1_048_576
                let size: Float = 6.5 + min(4, log2(max(1, memMB / 64)))
                var v = sats.first { $0.name == s.name } ?? SatVis(
                    name: s.name, node: s.node, state: s.state,
                    angle: Float(i % 6) / Float(max(perRing, 1)) * 2 * .pi + Float(ring) * 0.5 - .pi / 2,
                    speed: 0.10 / Float(ring + 1), orbit: .init(scalar: orbit * 0.6), size: .init(scalar: 0),
                    color: .init(TopologyColor.state(s.state)), pulse: .init(scalar: 0), selected: .init(scalar: 0), slot: i)
                if v.node != s.node || v.slot != i {
                    v.angle = Float(i % 6) / Float(max(perRing, 1)) * 2 * .pi + Float(ring) * 0.5 - .pi / 2
                }
                v.node = s.node
                v.slot = i
                v.state = s.state
                v.orbit.set(orbit)
                v.size.set(size)
                v.color.target = TopologyColor.state(s.state)
                v.pulse.set(s.state == .starting ? 1 : 0)
                v.selected.set(selection == .service(s.name) ? 1 : 0)
                v.appear.set(1)
                nextSats.append(v)
            }
        }
        sats = nextSats

        // Edges: client ↔ every node, plus a mesh between nodes.
        var nextEdges: [EdgeVis] = []
        for nd in nodes {
            var e = edges.first { $0.a == Self.clientID && $0.b == nd.name } ?? EdgeVis(a: Self.clientID, b: nd.name)
            e.traffic.set(nd.online ? Self.normalizedTraffic(nd.rx + nd.tx) : 0)
            nextEdges.append(e)
        }
        for i in nodes.indices {
            for j in nodes.indices where j > i {
                let (a, b) = (nodes[i], nodes[j])
                var e = edges.first { $0.a == a.name && $0.b == b.name } ?? EdgeVis(a: a.name, b: b.name)
                e.traffic.set(a.online && b.online ? Self.normalizedTraffic(min(a.rx + a.tx, b.rx + b.tx) * 0.35) : 0)
                nextEdges.append(e)
            }
        }
        edges = nextEdges
        if reduceMotion { snapAll() }
    }

    static func normalizedTraffic(_ bps: Float) -> Float {
        guard bps > 1 else { return 0 }
        return max(0, min(1, (log10(bps) - 3) / 4))  // 1 KB/s → 0, 10 MB/s → 1
    }

    func setHover(_ h: TopologySelection?) {
        hover = h
        for i in nodes.indices { nodes[i].hover.set(h == .node(nodes[i].name) ? 1 : 0) }
        for i in sats.indices { sats[i].hover.set(h == .service(sats[i].name) ? 1 : 0) }
    }

    // MARK: animation

    /// Advances animations. Returns false when nothing animates (Reduce Motion), so
    /// the view can pause its render loop.
    @discardableResult
    func step(_ dt: Float) -> Bool {
        let dt = min(dt, 1.0 / 15.0)
        time += dt
        if reduceMotion { snapAll(); return false }
        for i in nodes.indices {
            nodes[i].pos.step(dt); nodes[i].radius.step(dt); nodes[i].cpu.step(dt, stiffness: 40, damping: 12)
            nodes[i].mem.step(dt, stiffness: 40, damping: 12); nodes[i].color.step(dt); nodes[i].onlineF.step(dt)
            nodes[i].selected.step(dt, stiffness: 140, damping: 20); nodes[i].hover.step(dt, stiffness: 200, damping: 24)
            nodes[i].appear.step(dt, stiffness: 60, damping: 11)
        }
        for i in sats.indices {
            sats[i].angle += sats[i].speed * dt
            if sats[i].angle > 2 * .pi { sats[i].angle -= 2 * .pi }
            sats[i].orbit.step(dt); sats[i].size.step(dt, stiffness: 120, damping: 12); sats[i].color.step(dt)
            sats[i].pulse.step(dt); sats[i].selected.step(dt, stiffness: 140, damping: 20)
            sats[i].hover.step(dt, stiffness: 200, damping: 24); sats[i].appear.step(dt, stiffness: 70, damping: 10)
        }
        for i in edges.indices {
            edges[i].traffic.step(dt, stiffness: 20, damping: 9)
            let t = edges[i].traffic.x
            // Particle speed ∝ traffic (world units per second, normalized by edge length later).
            let speed = 0.05 + t * 0.45
            edges[i].travelFwd = (edges[i].travelFwd + speed * dt).truncatingRemainder(dividingBy: 1)
            edges[i].travelBack = (edges[i].travelBack + speed * 0.8 * dt).truncatingRemainder(dividingBy: 1)
        }
        return true
    }

    private func snapAll() {
        for i in nodes.indices {
            nodes[i].pos.snap(); nodes[i].radius.snap(); nodes[i].cpu.snap(); nodes[i].mem.snap(); nodes[i].color.snap()
            nodes[i].onlineF.snap(); nodes[i].selected.snap(); nodes[i].hover.snap(); nodes[i].appear.snap()
        }
        for i in sats.indices {
            sats[i].orbit.snap(); sats[i].size.snap(); sats[i].color.snap(); sats[i].pulse.snap(); sats[i].selected.snap()
            sats[i].hover.snap(); sats[i].appear.snap()
        }
        for i in edges.indices { edges[i].traffic.snap() }
    }

    // MARK: geometry

    func position(of id: String) -> SIMD2<Float>? {
        id == Self.clientID ? clientPos : nodes.first { $0.name == id }?.pos.value
    }
    func radius(of id: String) -> Float {
        id == Self.clientID ? clientRadius : nodes.first { $0.name == id }?.radius.x ?? 20
    }

    func satellitePosition(_ s: SatVis) -> SIMD2<Float> {
        let center = position(of: s.node) ?? .zero
        return center + SIMD2(cos(s.angle), sin(s.angle)) * s.orbit.x
    }

    /// Bounds of everything (world units).
    func bounds() -> (min: SIMD2<Float>, max: SIMD2<Float>) {
        var lo = clientPos - clientRadius * 3, hi = clientPos + clientRadius * 3
        for n in nodes {
            let r = n.radius.target.x + 30 + 30
            lo = simd_min(lo, n.pos.target - r); hi = simd_max(hi, n.pos.target + r)
        }
        return (lo, hi)
    }

    /// Bounds of one node cluster (node + its orbits).
    func clusterBounds(_ node: String) -> (center: SIMD2<Float>, radius: Float)? {
        guard let n = nodes.first(where: { $0.name == node }) else { return nil }
        let outer = sats.filter { $0.node == node }.map { $0.orbit.target.x + $0.size.target.x }.max() ?? n.radius.target.x
        return (n.pos.target, max(outer, n.radius.target.x) + 36)
    }

    /// Hit test in world space; `slop` is extra tolerance in world units.
    func hitTest(_ p: SIMD2<Float>, slop: Float) -> TopologySelection? {
        var best: (TopologySelection, Float)?
        for s in sats {
            let d = simd_distance(p, satellitePosition(s)) - (s.size.x + slop)
            if d < 0, best == nil || d < best!.1 { best = (.service(s.name), d) }
        }
        if let best { return best.0 }
        for n in nodes {
            let d = simd_distance(p, n.pos.value) - n.radius.x * 1.1 - slop * 0.5
            if d < 0 { return .node(n.name) }
        }
        if simd_distance(p, clientPos) < clientRadius * 1.6 + slop { return .client }
        return nil
    }
}
