import Foundation
import ImageIO
import Metal
import Testing
import UniformTypeIdentifiers
@testable import OrbitKit
@testable import OrbitUI

@MainActor
@Suite("Topology layout + renderer")
struct TopologyTests {
    func liveData() async throws -> ([NodeView], [ServiceState]) {
        let api = OrbitAPI(backend: MockBackend(tick: false, speed: 0.02), kind: .mock)
        return (try await api.nodes(), try await api.services())
    }

    @Test func layoutAndHitTesting() async throws {
        let (nodes, services) = try await liveData()
        let scene = TopologyScene()
        scene.reduceMotion = true
        scene.update(nodes: nodes, services: services, selection: nil)
        #expect(scene.nodes.count == 2)
        #expect(scene.sats.count == services.count)
        #expect(scene.edges.count == 3)  // client↔luma, client↔vps, luma↔vps
        let vps = try #require(scene.nodes.first { $0.name == "vps" })
        #expect(scene.hitTest(vps.pos.value, slop: 0) == .node("vps"))
        let sat = try #require(scene.sats.first { $0.name == "paperless" })
        #expect(scene.hitTest(scene.satellitePosition(sat), slop: 0) == .service("paperless"))
        #expect(scene.hitTest(scene.clientPos, slop: 0) == .client)
        #expect(scene.hitTest(SIMD2(5000, 5000), slop: 0) == nil)
        // Bigger memory → bigger orb.
        #expect(scene.nodes.first { $0.name == "luma" }!.radius.x > vps.radius.x)
    }

    @Test func instanceLayoutsMatchShader() {
        #expect(MemoryLayout<TopologyInstance>.stride == 48)
        #expect(MemoryLayout<TopologyUniforms>.stride == 48)
    }

    /// Renders the topology offscreen and writes /tmp/orbit-topology*.png for inspection.
    @Test func offscreenRender() async throws {
        guard MTLCreateSystemDefaultDevice() != nil else { return }
        let (nodes, services) = try await liveData()
        for (name, selection) in [("", nil), ("-selected", TopologySelection.node("vps"))] as [(String, TopologySelection?)] {
            let r = try #require(TopologyRenderer.make())
            r.trailingInset = selection == nil ? 0 : 360
            r.viewSize = SIMD2(1100, 760)
            r.scene.update(nodes: nodes, services: services, selection: selection)
            let img = try #require(r.snapshot(size: SIMD2(1100, 760), scale: 1))
            #expect(img.width == 1100)
            let url = URL(fileURLWithPath: "/tmp/orbit-topology\(name).png")
            let dest = try #require(CGImageDestinationCreateWithURL(url as CFURL, UTType.png.identifier as CFString, 1, nil))
            CGImageDestinationAddImage(dest, img, nil)
            #expect(CGImageDestinationFinalize(dest))
        }
    }
}
