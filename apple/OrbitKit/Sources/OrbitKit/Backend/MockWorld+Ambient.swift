import Foundation
import Synchronization

/// JPEG bytes for the mock `nasa` adapter. The sample photos ship in OrbitUI's resources
/// (OrbitKit is also linked by the extensions and stays image-free), so OrbitUI registers a
/// provider at launch; without one `nasa.image` reports `unavailable` and clients fall back.
public enum MockNasaAssets {
    public typealias Provider = @Sendable (_ id: String) -> Data?
    private static let provider = Mutex<Provider?>(nil)

    public static func register(_ p: @escaping Provider) { provider.withLock { $0 = p } }
    static func data(for id: String) -> Data? { provider.withLock { $0 }?(id) }

    /// The two bundled sample images (ids match OrbitUI's bundled files).
    public static let images: [NasaImage] = [
        NasaImage(id: "webb-carina-cosmic-cliffs", source: "library", date: "2022-07-12",
                  title: "Cosmic Cliffs, Carina Nebula", credit: "NASA, ESA, CSA, STScI",
                  explanation: "This landscape of “mountains” and “valleys” speckled with glittering stars is actually the edge of a nearby, young, star-forming region called NGC 3324 in the Carina Nebula. Captured in infrared light by NASA’s James Webb Space Telescope, it reveals previously obscured areas of star birth.",
                  fact: "The ridge is the edge of a cavity carved out by radiation from young, hot stars, about 7,600 light-years away.",
                  width: 1280, height: 741, bytes: 196_879,
                  sha256: "5b5b08536d9aefdf828242810b8ed5a9579fdfd5fc85fc6455e988f9576e2d27"),
        NasaImage(id: "iss-aurora-expedition-40", source: "library", date: "2014-07-15",
                  title: "Aurora from the ISS", credit: "NASA, Expedition 40",
                  explanation: "An Expedition 40 crew member aboard the International Space Station photographed this aurora over the Earth. Auroras are caused by charged particles from the Sun striking the upper atmosphere.",
                  fact: "From 400 km up, the crew sees auroras from above: curtains of oxygen glowing green about 100 km over the ground.",
                  width: 1280, height: 851, bytes: 57_905,
                  sha256: "b68cad45d250de12d06ee5bfce7f6257c921411a68607325535be1fef15a684e"),
    ]
}

extension MockWorld {
    static let receiptsApprovalID = "apr-2c4d"
    static let landlordTaskID = "landlord-letters"

    /// Ambient-only seed data: the receipts approval and the landlord check.
    mutating func seedAmbient(now: Int64) {
        approvals.insert(
            Approval(id: Self.receiptsApprovalID, intent: "paperless.tag_document",
                     input: ["ids": [1291, 1293, 1294, 1296], "tags": ["2026 taxes"]], permission: .write,
                     summary: "Tag four receipts from this week as “2026 taxes”", caller: "task:tag-receipts",
                     state: .pending, createdMs: now - 12 * 60_000),
            at: 0)
        let landlord = TaskSpec(
            id: Self.landlordTaskID, title: "Check for landlord letters",
            request: "Every weekday morning, check paperless for anything new from my landlord",
            explanation: "Weekdays at 08:00, search paperless for new documents from Wohnbau Nord GmbH. If something new arrived, send you a notification with its title.",
            trigger: .cron(expr: "0 8 * * 1-5", tz: "Europe/Berlin"),
            check: Check(intent: "paperless.search", input: ["query": "correspondent:\"Wohnbau Nord GmbH\"", "limit": 5],
                         condition: .changed(path: "result.count")),
            action: .notify(title: "New letter from your landlord", body: "{{result.documents.0.title}}",
                            url: "{{result.documents.0.url}}"),
            end: .never, state: .armed, createdMs: now - 11 * 86_400_000, createdBy: clientID)
        tasks[landlord.id] = landlord
        config.tasks[landlord.id] = landlord
        config.adapters["nasa"] = AdapterConfig(kind: "nasa", node: "vps",
                                                settings: ["api_key_secret": "nasa_api_key", "rotation_size": 12])
    }

    static func clock(_ ms: Int64) -> String {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "HH:mm"
        return f.string(from: Date(timeIntervalSince1970: Double(ms) / 1000))
    }

    /// Next weekday 08:00 local time after `now`.
    static func nextWeekdayMorning(after now: Date) -> Date {
        let cal = Calendar.current
        var day = cal.startOfDay(for: now)
        for _ in 0..<8 {
            if let at = cal.date(bySettingHour: 8, minute: 0, second: 0, of: day), at > now,
               !cal.isDateInWeekend(at) { return at }
            day = cal.date(byAdding: .day, value: 1, to: day) ?? day.addingTimeInterval(86_400)
        }
        return now.addingTimeInterval(86_400)
    }

    /// `ambient.feed`: the five items from the design mockup, derived from live mock state.
    func ambientFeed(now: Int64 = Clock.nowMs) -> AmbientFeed {
        var items: [AmbientItem] = []
        let taxTs = now - 97 * 60_000
        items.append(AmbientItem(
            id: "notif-tax-letter", kind: .notification, kicker: "Paperless · \(Self.clock(taxTs))",
            text: "The letter from the tax office arrived. It’s your 2025 assessment.", tsMs: taxTs,
            source: AmbientSource(service: "paperless", node: "vps", taskID: "tax-notice"),
            actions: [AmbientAction(label: "Open document", kind: .openURL, url: "http://100.88.3.17:8000/documents/1291/details")]))

        if let a = approvals.filter({ $0.state == .pending }).max(by: { $0.createdMs < $1.createdMs }) {
            items.append(AmbientItem(
                id: "approval-\(a.id)", kind: .approval, kicker: "Waiting for you",
                text: a.summary.hasSuffix("?") ? a.summary : a.summary + "?", tsMs: a.createdMs,
                source: AmbientSource(service: a.intent.hasPrefix("paperless") ? "paperless" : nil, node: "vps",
                                      taskID: a.taskID.isEmpty ? nil : a.taskID, approvalID: a.id),
                actions: [AmbientAction(label: "Approve", kind: .approve, approvalID: a.id),
                          AmbientAction(label: "Not now", kind: .deny, approvalID: a.id)]))
        }

        let webTs = now - 3 * 3600_000 - 41 * 60_000
        items.append(AmbientItem(
            id: "notif-bond-refund", kind: .notification, kicker: "Web watch · \(Self.clock(webTs))",
            text: "The bond refund page changed: refunds now take 10 days instead of 30.", tsMs: webTs,
            source: AmbientSource(service: "caddy", node: "vps"),
            actions: [AmbientAction(label: "See the change", kind: .openURL, url: "https://status.hetzner.com")]))

        let nowDate = Date(timeIntervalSince1970: Double(now) / 1000)
        let next = Self.nextWeekdayMorning(after: nowDate)
        let day = Calendar.current.isDateInToday(next) ? "Today" : Calendar.current.isDateInTomorrow(next) ? "Tomorrow" : {
            let f = DateFormatter(); f.locale = Locale(identifier: "en_US_POSIX"); f.dateFormat = "EEEE"
            return f.string(from: next)
        }()
        let nextMs = Int64(next.timeIntervalSince1970 * 1000)
        if tasks[Self.landlordTaskID]?.state == .armed {
            items.append(AmbientItem(
                id: "upcoming-landlord", kind: .upcoming, kicker: "\(day) · \(Self.clock(nextMs))",
                text: "I’ll check paperless for anything new from your landlord.", tsMs: nextMs,
                source: AmbientSource(service: "paperless", node: "vps", taskID: Self.landlordTaskID),
                actions: [AmbientAction(label: "Edit task", kind: .openTask, taskID: Self.landlordTaskID)]))
        }

        if let failing = services.first(where: { $0.state == .failed }), items.count < 4 {
            items.append(AmbientItem(
                id: "status-\(failing.spec.name)", kind: .status, kicker: "Needs attention",
                text: "\(failing.spec.name) on \(failing.spec.node) has stopped working.", tsMs: failing.since * 1000,
                source: AmbientSource(service: failing.spec.name, node: failing.spec.node)))
        }

        let image = MockNasaAssets.images[0]
        items.append(AmbientItem(
            id: "fact-\(image.id)", kind: .fact, kicker: "About this image", text: image.displayFact, tsMs: now,
            source: AmbientSource(node: "vps")))

        let lmUp = services.first { $0.spec.name == "lmstudio" }?.state == .running && (nodes.first { $0.name == "luma" }?.online ?? false)
        let status = AmbientStatus(
            nodesOnline: nodes.filter(\.online).count, nodesTotal: nodes.count,
            approvalsPending: approvals.filter { $0.state == .pending }.count, quickModelAvailable: lmUp,
            nodes: nodes.map { n in
                AmbientNodeStatus(name: n.name, online: n.online, cpuPct: (n.cpu * 10).rounded() / 10,
                                  memPct: n.memTotal == 0 ? 0 : (n.memUsed / Double(n.memTotal) * 1000).rounded() / 10)
            })
        return AmbientFeed(generatedMs: now, items: items, status: status, image: image)
    }

    /// `nasa.*` intents of the mock adapter.
    func nasa(_ name: String, _ input: JSONValue) throws -> JSONValue {
        switch name {
        case "nasa.today":
            return try JSONValue(encoding: MockNasaAssets.images[0])
        case "nasa.rotation":
            let limit = max(1, input["limit"].intValue ?? 12)
            return try JSONValue(encoding: NasaRotation(images: Array(MockNasaAssets.images.prefix(limit))))
        case "nasa.image":
            let id = input["id"].stringValue ?? ""
            guard let meta = MockNasaAssets.images.first(where: { $0.id == id }) else { throw OrbitError.notFound("image \(id)") }
            guard let data = MockNasaAssets.data(for: id) else {
                throw OrbitError(.unavailable, "the image cache is not available on this node")
            }
            return try JSONValue(encoding: NasaImageData(id: id, width: meta.width, height: meta.height,
                                                         contentBase64: data.base64EncodedString()))
        case "nasa.refresh":
            return ["added": 0]
        default:
            throw OrbitError(.notFound, "no node serves intent \(name)")
        }
    }

    func nasaIntents() -> [IntentDef] {
        let obj: (([String: JSONValue], [String]) -> JSONValue) = { props, req in
            ["type": "object", "properties": .object(props), "required": .array(req.map { .string($0) })]
        }
        return [
            IntentDef(name: "nasa.today", title: "Today's NASA image", description: "Astronomy Picture of the Day or the newest library pick",
                      permission: .read, inputSchema: obj([:], []), node: "vps", adapter: "nasa"),
            IntentDef(name: "nasa.rotation", title: "NASA image rotation", description: "Cached images for ambient mode, newest first",
                      permission: .read, inputSchema: obj(["limit": ["type": "integer", "default": 12]], []), node: "vps", adapter: "nasa"),
            IntentDef(name: "nasa.image", title: "NASA image", description: "JPEG bytes of a cached image", permission: .read,
                      inputSchema: obj(["id": ["type": "string"], "max_dim": ["type": "integer"]], ["id"]), node: "vps",
                      adapter: "nasa", internal: true),
            IntentDef(name: "nasa.refresh", title: "Refresh NASA images", description: "Fetch today's picture now", permission: .write,
                      inputSchema: obj([:], []), node: "vps", adapter: "nasa"),
        ]
    }
}
