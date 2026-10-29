import Foundation

// Ambient mode (docs/ARCHITECTURE.md, "Ambient mode"): the `ambient.feed` Rpc and the
// `nasa` adapter intents. Every field decodes tolerantly; a newer anchor never breaks
// the screen.

/// `NasaImage { id, source, date, title, credit, explanation, fact, width, height, bytes, sha256 }`
public struct NasaImage: Codable, Sendable, Hashable, Identifiable {
    public var id: String = ""
    /// `"apod"` or `"library"` (kept as a string; unknown sources are fine).
    public var source: String = ""
    /// `YYYY-MM-DD`
    public var date: String = ""
    public var title: String = ""
    /// Always non-empty on the wire ("NASA" minimum); defaulted here too.
    public var credit: String = "NASA"
    public var explanation: String = ""
    /// One sentence for the "About this image" item.
    public var fact: String = ""
    public var width: Int = 0
    public var height: Int = 0
    public var bytes: Int64 = 0
    public var sha256: String = ""

    enum CodingKeys: String, CodingKey {
        case id, source, date, title, credit, explanation, fact, width, height, bytes, sha256
    }

    public init(id: String, source: String, date: String, title: String, credit: String, explanation: String,
                fact: String, width: Int, height: Int, bytes: Int64, sha256: String) {
        self.id = id; self.source = source; self.date = date; self.title = title
        self.credit = credit.isEmpty ? "NASA" : credit
        self.explanation = explanation; self.fact = fact; self.width = width; self.height = height
        self.bytes = bytes; self.sha256 = sha256
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = c.lenient(.id, ""); source = c.lenient(.source, ""); date = c.lenient(.date, "")
        title = c.lenient(.title, "")
        let credit: String = c.lenient(.credit, "")
        self.credit = credit.isEmpty ? "NASA" : credit
        explanation = c.lenient(.explanation, ""); fact = c.lenient(.fact, "")
        width = c.lenient(.width, 0); height = c.lenient(.height, 0)
        bytes = c.lenient(.bytes, 0); sha256 = c.lenient(.sha256, "")
    }

    /// The fact, or the first sentence of the explanation when the adapter sent none.
    public var displayFact: String {
        if !fact.isEmpty { return fact }
        guard let end = explanation.firstIndex(where: { $0 == "." || $0 == "!" || $0 == "?" }) else { return explanation }
        return String(explanation[...end])
    }
}

/// `nasa.rotation` → `{images: [NasaImage]}` (newest first).
public struct NasaRotation: Codable, Sendable, Hashable {
    public var images: [NasaImage] = []
    public init(images: [NasaImage]) { self.images = images }
    public init(from decoder: Decoder) throws {
        // Accept the documented object and a bare array.
        if let list = try? decoder.singleValueContainer().decode([NasaImage].self) { images = list; return }
        let c = try decoder.container(keyedBy: CodingKeys.self)
        images = c.lenient(.images, [])
    }
    enum CodingKeys: String, CodingKey { case images }
}

/// `nasa.image` → `{id, mime: "image/jpeg", width, height, content_base64}`.
public struct NasaImageData: Codable, Sendable, Hashable {
    public var id: String = ""
    public var mime: String = "image/jpeg"
    public var width: Int = 0
    public var height: Int = 0
    public var contentBase64: String = ""

    enum CodingKeys: String, CodingKey { case id, mime, width, height, contentBase64 = "content_base64" }

    public init(id: String, mime: String = "image/jpeg", width: Int, height: Int, contentBase64: String) {
        self.id = id; self.mime = mime; self.width = width; self.height = height; self.contentBase64 = contentBase64
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = c.lenient(.id, ""); mime = c.lenient(.mime, "image/jpeg")
        width = c.lenient(.width, 0); height = c.lenient(.height, 0)
        contentBase64 = c.lenient(.contentBase64, "")
    }

    /// Decoded JPEG bytes (tolerates line breaks in the base64).
    public var data: Data? { Data(base64Encoded: contentBase64, options: .ignoreUnknownCharacters) }
}

/// `AmbientItem.kind`
public enum AmbientItemKind: String, LenientStringEnum {
    case approval, notification, upcoming, fact, status, unknown
    public static var fallback: AmbientItemKind { .unknown }
}

/// `AmbientItem.actions[].kind`
public enum AmbientActionKind: String, LenientStringEnum {
    case approve, deny
    case openURL = "open_url"
    case openTask = "open_task"
    case openApproval = "open_approval"
    case unknown
    public static var fallback: AmbientActionKind { .unknown }
}

/// `AmbientItem.source { service?, node?, task_id?, approval_id? }`
public struct AmbientSource: Codable, Sendable, Hashable {
    public var service: String?
    public var node: String?
    public var taskID: String?
    public var approvalID: String?

    enum CodingKeys: String, CodingKey { case service, node, taskID = "task_id", approvalID = "approval_id" }

    public init(service: String? = nil, node: String? = nil, taskID: String? = nil, approvalID: String? = nil) {
        self.service = service; self.node = node; self.taskID = taskID; self.approvalID = approvalID
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        service = c.optional(.service).flatMap { (s: String) in s.isEmpty ? nil : s }
        node = c.optional(.node).flatMap { (s: String) in s.isEmpty ? nil : s }
        taskID = c.optional(.taskID).flatMap { (s: String) in s.isEmpty ? nil : s }
        approvalID = c.optional(.approvalID).flatMap { (s: String) in s.isEmpty ? nil : s }
    }
}

/// `{ label, kind, url?, approval_id?, task_id? }`
public struct AmbientAction: Codable, Sendable, Hashable {
    public var label: String = ""
    public var kind: AmbientActionKind = .unknown
    public var url: String?
    public var approvalID: String?
    public var taskID: String?

    enum CodingKeys: String, CodingKey { case label, kind, url, approvalID = "approval_id", taskID = "task_id" }

    public init(label: String, kind: AmbientActionKind, url: String? = nil, approvalID: String? = nil, taskID: String? = nil) {
        self.label = label; self.kind = kind; self.url = url; self.approvalID = approvalID; self.taskID = taskID
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        label = c.lenient(.label, ""); kind = c.lenient(.kind, .unknown)
        url = c.optional(.url).flatMap { (s: String) in s.isEmpty ? nil : s }
        approvalID = c.optional(.approvalID).flatMap { (s: String) in s.isEmpty ? nil : s }
        taskID = c.optional(.taskID).flatMap { (s: String) in s.isEmpty ? nil : s }
    }
}

/// One thing the assistant wants to tell you, in plain sentences.
public struct AmbientItem: Codable, Sendable, Hashable, Identifiable {
    public var id: String = ""
    public var kind: AmbientItemKind = .unknown
    /// Short context line, e.g. "Paperless · 20:54", "Waiting for you".
    public var kicker: String = ""
    /// One or two sentences, written for a person.
    public var text: String = ""
    public var tsMs: Int64 = 0
    public var source: AmbientSource = .init()
    public var actions: [AmbientAction] = []
    /// Optional 3–5 word label (not in the contract yet; derived from `text` when absent).
    public var label: String?

    enum CodingKeys: String, CodingKey { case id, kind, kicker, text, tsMs = "ts_ms", source, actions, label }

    public init(id: String, kind: AmbientItemKind, kicker: String, text: String, tsMs: Int64,
                source: AmbientSource = .init(), actions: [AmbientAction] = [], label: String? = nil) {
        self.id = id; self.kind = kind; self.kicker = kicker; self.text = text; self.tsMs = tsMs
        self.source = source; self.actions = actions; self.label = label
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        kind = c.lenient(.kind, .unknown); kicker = c.lenient(.kicker, ""); text = c.lenient(.text, "")
        tsMs = c.lenient(.tsMs, 0); source = c.lenient(.source, AmbientSource())
        // Drop actions that this client doesn't understand or can't perform.
        let raw: [AmbientAction] = c.lenient(.actions, [])
        actions = raw.filter { $0.kind != .unknown && !$0.label.isEmpty }
        let id: String = c.lenient(.id, "")
        self.id = id.isEmpty ? "\(kind.rawValue)-\(tsMs)-\(text.prefix(24))" : id
        label = c.optional(.label).flatMap { (s: String) in s.trimmingCharacters(in: .whitespaces).isEmpty ? nil : s }
    }

    /// A 3–5 word label for callouts: the feed's `label`, else the first clause of `text`, without a
    /// leading article, cut cleanly at a word boundary ("Bond refund page changed").
    public var shortLabel: String { label ?? Self.shortLabel(from: text) }

    public static func shortLabel(from text: String, maxWords: Int = 5) -> String {
        let breaks = CharacterSet(charactersIn: ".!?;:—–,(")
        let clause = text.components(separatedBy: breaks).first { !$0.trimmingCharacters(in: .whitespaces).isEmpty } ?? text
        var words = clause.split(whereSeparator: \.isWhitespace).map(String.init)
        if words.count > 2, ["the", "a", "an"].contains(words[0].lowercased()) {
            words.removeFirst()
            words[0] = words[0].prefix(1).uppercased() + words[0].dropFirst()
        }
        guard words.count > maxWords else { return words.joined(separator: " ") }
        var cut = Array(words.prefix(maxWords))
        let weak: Set<String> = ["the", "a", "an", "of", "to", "for", "from", "with", "in", "on", "at", "as", "and", "or",
                                 "this", "that", "your", "my", "our", "is", "are", "was", "by"]
        while cut.count > 2, let last = cut.last, weak.contains(last.lowercased()) { cut.removeLast() }
        return cut.joined(separator: " ") + "…"
    }

    /// The approval this item is about (action or source).
    public var approvalID: String? {
        source.approvalID ?? actions.lazy.compactMap(\.approvalID).first
    }
}

/// `status.nodes[]`
public struct AmbientNodeStatus: Codable, Sendable, Hashable, Identifiable {
    public var name: String = ""
    public var online: Bool = false
    public var cpuPct: Double = 0
    public var memPct: Double = 0
    public var id: String { name }

    enum CodingKeys: String, CodingKey { case name, online, cpuPct = "cpu_pct", memPct = "mem_pct" }

    public init(name: String, online: Bool, cpuPct: Double, memPct: Double) {
        self.name = name; self.online = online; self.cpuPct = cpuPct; self.memPct = memPct
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = c.lenient(.name, ""); online = c.lenient(.online, false)
        cpuPct = c.lenient(.cpuPct, 0); memPct = c.lenient(.memPct, 0)
    }
}

/// `status { nodes_online, nodes_total, approvals_pending, quick_model_available, nodes }`
public struct AmbientStatus: Codable, Sendable, Hashable {
    public var nodesOnline: Int = 0
    public var nodesTotal: Int = 0
    public var approvalsPending: Int = 0
    public var quickModelAvailable: Bool = false
    public var nodes: [AmbientNodeStatus] = []

    enum CodingKeys: String, CodingKey {
        case nodesOnline = "nodes_online", nodesTotal = "nodes_total", approvalsPending = "approvals_pending"
        case quickModelAvailable = "quick_model_available", nodes
    }

    public init(nodesOnline: Int = 0, nodesTotal: Int = 0, approvalsPending: Int = 0, quickModelAvailable: Bool = false,
                nodes: [AmbientNodeStatus] = []) {
        self.nodesOnline = nodesOnline; self.nodesTotal = nodesTotal; self.approvalsPending = approvalsPending
        self.quickModelAvailable = quickModelAvailable; self.nodes = nodes
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        nodes = c.lenient(.nodes, [])
        nodesOnline = c.lenient(.nodesOnline, nodes.filter(\.online).count)
        nodesTotal = c.lenient(.nodesTotal, nodes.count)
        approvalsPending = c.lenient(.approvalsPending, 0)
        quickModelAvailable = c.lenient(.quickModelAvailable, false)
    }
}

/// `ambient.feed` → `AmbientFeed { generated_ms, items, status, image? }`
public struct AmbientFeed: Codable, Sendable, Hashable {
    public var generatedMs: Int64 = 0
    /// Ordered by importance; the client rotates through them.
    public var items: [AmbientItem] = []
    public var status: AmbientStatus = .init()
    /// `nasa.today` when the nasa adapter is present.
    public var image: NasaImage?

    enum CodingKeys: String, CodingKey { case generatedMs = "generated_ms", items, status, image }

    public init(generatedMs: Int64, items: [AmbientItem], status: AmbientStatus, image: NasaImage? = nil) {
        self.generatedMs = generatedMs; self.items = items; self.status = status; self.image = image
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        generatedMs = c.lenient(.generatedMs, 0)
        // Decode items one by one so a single malformed item doesn't drop the feed.
        if let raw: [JSONValue] = c.optional(.items) {
            items = raw.compactMap { try? $0.decode(as: AmbientItem.self) }.filter { !$0.text.isEmpty }
        }
        status = c.lenient(.status, AmbientStatus())
        image = c.optional(.image).flatMap { (img: NasaImage) in img.id.isEmpty ? nil : img }
    }
}
