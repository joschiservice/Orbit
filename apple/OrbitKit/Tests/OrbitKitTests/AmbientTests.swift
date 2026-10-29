import Foundation
import Testing
@testable import OrbitKit
@testable import OrbitUI

@Suite("Ambient mode: JSON contract (docs/ARCHITECTURE.md)")
struct AmbientDecodingTests {
    @Test func feedDecodesItemsStatusAndImage() throws {
        let f = try decode(AmbientFeed.self, "ambient_feed")
        #expect(f.generatedMs == 1_761_773_640_000)
        // The malformed item (text is a number) is dropped; the unknown kind is kept.
        #expect(f.items.map(\.kind) == [.approval, .notification, .upcoming, .status, .unknown, .fact])

        let apr = f.items[0]
        #expect(apr.id == "apr-2c4d")
        #expect(apr.kicker == "Waiting for you")
        #expect(apr.source == AmbientSource(service: "paperless", node: "vps", taskID: "tag-receipts", approvalID: "apr-2c4d"))
        #expect(apr.actions == [AmbientAction(label: "Approve", kind: .approve, approvalID: "apr-2c4d"),
                                AmbientAction(label: "Not now", kind: .deny, approvalID: "apr-2c4d")])
        #expect(apr.approvalID == "apr-2c4d")

        // Unknown action kinds are filtered out.
        let n = f.items[1]
        #expect(n.actions == [AmbientAction(label: "Open document", kind: .openURL, url: "http://100.88.3.17:8000/documents/1291/details")])
        #expect(n.tsMs == 1_761_767_640_000)

        #expect(f.items[2].actions.first?.kind == .openTask)
        #expect(f.items[2].actions.first?.taskID == "landlord-letters")
        #expect(f.items[3].source.service == nil)       // explicit null
        #expect(!f.items[4].id.isEmpty)                  // id synthesised when missing

        #expect(f.status.nodesOnline == 1 && f.status.nodesTotal == 2)
        #expect(f.status.approvalsPending == 2)
        #expect(f.status.quickModelAvailable)
        #expect(f.status.nodes == [AmbientNodeStatus(name: "vps", online: true, cpuPct: 31.2, memPct: 48),
                                   AmbientNodeStatus(name: "luma", online: false, cpuPct: 0, memPct: 0)])

        let img = try #require(f.image)
        #expect(img.id == "apod-2026-10-29" && img.source == "apod" && img.width == 3840 && img.bytes == 1_934_021)
        // No fact: the first sentence of the explanation stands in.
        #expect(img.displayFact == "This landscape of mountains and valleys is the edge of NGC 3324.")
    }

    @Test func shortLabelsForCallouts() throws {
        #expect(AmbientItem.shortLabel(from: "The bond refund page changed: refunds now take 10 days instead of 30.")
            == "Bond refund page changed")
        #expect(AmbientItem.shortLabel(from: "The letter from the tax office arrived. It’s your 2025 assessment.")
            == "Letter from the tax office…")
        #expect(AmbientItem.shortLabel(from: "Tag four receipts from this week as “2026 taxes”?") == "Tag four receipts…")
        #expect(AmbientItem.shortLabel(from: "Backup failed") == "Backup failed")
        // A label from the feed wins; blank labels are ignored.
        let labelled = try JSONCoding.decode(AmbientItem.self, from: #"{"text":"Long sentence here, really.","label":"Tax letter arrived"}"#)
        #expect(labelled.shortLabel == "Tax letter arrived")
        let blank = try JSONCoding.decode(AmbientItem.self, from: #"{"text":"Backup failed on vps.","label":"  "}"#)
        #expect(blank.label == nil && blank.shortLabel == "Backup failed on vps")
    }

    @Test func emptyAndMinimalFeedsDecode() throws {
        let empty = try JSONCoding.decode(AmbientFeed.self, from: "{}")
        #expect(empty.items.isEmpty && empty.image == nil && empty.status == AmbientStatus())
        let minimal = try JSONCoding.decode(AmbientFeed.self, from: #"{"items":[{"text":"Hi"}],"image":null,"status":{"nodes":[{"name":"vps","online":true}]}}"#)
        #expect(minimal.items.count == 1 && minimal.items[0].kind == .unknown)
        // Counts fall back to the node list.
        #expect(minimal.status.nodesOnline == 1 && minimal.status.nodesTotal == 1)
    }

    @Test func rotationAndImagePayloads() throws {
        let r = try decode(NasaRotation.self, "nasa_rotation")
        #expect(r.images.count == 3)
        #expect(r.images[0].sha256.hasPrefix("5b5b08"))
        #expect(r.images[1].credit == "NASA")           // empty credit → "NASA" minimum
        #expect(r.images[1].fact.isEmpty)
        #expect(r.images[1].displayFact == "An aurora seen from the International Space Station.")
        #expect(r.images[2].id.isEmpty)
        // A bare array is accepted too.
        #expect(try JSONCoding.decode(NasaRotation.self, from: #"[{"id":"a"}]"#).images.map(\.id) == ["a"])

        let img = try decode(NasaImageData.self, "nasa_image")
        #expect(img.mime == "image/jpeg" && img.width == 2 && img.height == 1)
        #expect(img.data?.prefix(3) == Data([0xff, 0xd8, 0xff]))   // tolerates the line break
    }
}

@Suite("Ambient mode: mock backend")
struct AmbientMockTests {
    let mock = MockBackend(tick: false, speed: 0.01)
    var api: OrbitAPI { OrbitAPI(backend: mock, kind: .mock) }

    @Test func feedHasTheFiveMockupItems() async throws {
        let f = try await api.ambientFeed()
        #expect(f.items.map(\.kind) == [.notification, .approval, .notification, .upcoming, .fact])
        #expect(f.items[0].kicker.hasPrefix("Paperless · "))
        #expect(f.items[1].text == "Tag four receipts from this week as “2026 taxes”?")
        #expect(f.items[1].actions.map(\.kind) == [.approve, .deny])
        #expect(f.items[3].actions.first?.kind == .openTask)
        #expect(f.items[4].kicker == "About this image")
        #expect(f.status.approvalsPending == 2 && f.status.nodesTotal == 2)
        #expect(f.image?.id == MockNasaAssets.images[0].id)
        // Round trip through the wire format.
        let again = try JSONCoding.decode(AmbientFeed.self, from: try JSONCoding.string(f))
        #expect(again == f)
    }

    @Test func approvingRemovesTheItemAndShowsTheNextApproval() async throws {
        let before = try await api.ambientFeed()
        let id = try #require(before.items[1].approvalID)
        _ = try await api.decide(id, approve: true)
        let after = try await api.ambientFeed()
        #expect(after.status.approvalsPending == 1)
        #expect(after.items.first { $0.kind == .approval }?.approvalID == "apr-7f3a")
        #expect(try await api.tasks().contains { $0.id == "landlord-letters" })
    }

    @Test func nasaIntentsServeTheBundledImages() async throws {
        AmbientImageStore.registerMockProvider()
        let rotation = try await api.nasaRotation()
        #expect(rotation.map(\.id) == MockNasaAssets.images.map(\.id))
        let today = try await api.nasaToday()
        #expect(today.title == "Cosmic Cliffs, Carina Nebula")
        let payload = try await api.nasaImage(id: rotation[1].id, maxDim: 1280)
        let data = try #require(payload.data)
        #expect(AmbientImageStore.sha256Hex(data) == rotation[1].sha256)
        let image = try #require(AmbientImageStore.decode(data, maxDim: 1280))
        #expect(image.width == 1280)
        await #expect(throws: OrbitError.self) { try await api.nasaImage(id: "nope") }
    }

    @Test func bundledPhotosLoadWithPalettes() throws {
        for meta in AmbientImageStore.bundled {
            let p = try #require(AmbientImageStore.loadBundled(meta, maxDim: 1024))
            #expect(p.image.width == 1024)
            #expect(p.field.width > 0)
            #expect(p.palette != .fallback)
        }
    }
}

@Suite("Ambient mode: layout maths")
struct AmbientLayoutTests {
    @Test func photoRectCoversTheScreenThroughoutTheDrift() {
        let screen = CGSize(width: 1512, height: 982)
        for phase in stride(from: 0.0, through: 1.0, by: 0.1) {
            for aspect in [1.727, 1.504, 0.75] {
                let r = AmbientGeometry.photoRect(screen: screen, aspect: aspect, phase: phase)
                #expect(r.minX <= 0 && r.minY <= 0 && r.maxX >= screen.width && r.maxY >= screen.height)
                #expect(abs(r.width / r.height - aspect) < 0.001)
            }
        }
    }

    @Test func glassMetricsAreStableAcrossMinutes() {
        let a = GlassClockMetrics(text: "11:11", fontSize: 200)
        let b = GlassClockMetrics(text: "20:58", fontSize: 200)
        #expect(a.textSize == b.textSize)        // tabular digits: no layout jumps
        #expect(a.size.width > a.textSize.width && a.pad > 0)
    }

    @Test func nightWindowWrapsMidnight() {
        let night = { (h: Int) in AmbientSettings.isNight(hour: h, start: 22, end: 7) }
        #expect(night(23) && night(3) && night(22) && !night(7) && !night(12))
        #expect(AmbientSettings.isNight(hour: 14, start: 13, end: 15) && !AmbientSettings.isNight(hour: 15, start: 13, end: 15))
        #expect(!AmbientSettings.isNight(hour: 3, start: 5, end: 5))
    }

    @Test func scrimReachesContrastOnBrightPhotos() {
        // A uniformly bright photo forces the scrim up until the text region reaches AA.
        let bright = ImageSample(width: 64, height: 40, pixels: .init(repeating: RGB(0.85, 0.8, 0.7), count: 64 * 40))
        let palette = AmbientPalette(accent: RGB(hex: 0xe8a462), deep: RGB(hex: 0x1b1009), mid: RGB(hex: 0xb8743a))
        let screen = CGSize(width: 1000, height: 600)
        let spec = ScrimSpec.adapted(palette: palette, sample: bright, photoRect: CGRect(origin: .zero, size: screen), screen: screen,
                                     textRegions: [CGRect(x: 0.06, y: 0.7, width: 0.3, height: 0.2)])
        #expect(spec.leftMid > ScrimSpec(color: palette.deep).leftMid)
        #expect(spec.bottom0 >= ScrimSpec(color: palette.deep).bottom0)
    }
}
