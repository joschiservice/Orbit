import Foundation

// Config log types from `traits.rs` and the client-side views from the
// "Client API (orbit-ffi → Swift)" section of docs/ARCHITECTURE.md.

/// `#[serde(tag = "op")] enum EditOp`
public enum EditOp: Codable, Sendable, Hashable {
    case set(path: [String], value: JSONValue)
    case delete(path: [String])

    enum CodingKeys: String, CodingKey { case op, path, value }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let op = try c.decode(String.self, forKey: .op)
        switch op {
        case "set": self = .set(path: try c.decode([String].self, forKey: .path), value: c.lenient(.value, .null))
        case "delete": self = .delete(path: try c.decode([String].self, forKey: .path))
        default: throw DecodingError.dataCorruptedError(forKey: .op, in: c, debugDescription: "unknown edit op \(op)")
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case let .set(path, value):
            try c.encode("set", forKey: .op); try c.encode(path, forKey: .path); try c.encode(value, forKey: .value)
        case .delete(let path):
            try c.encode("delete", forKey: .op); try c.encode(path, forKey: .path)
        }
    }

    public var path: [String] {
        switch self { case .set(let p, _), .delete(let p): p }
    }
}

public struct ConfigEdit: Codable, Sendable, Hashable {
    public var ops: [EditOp]
    public var message: String = ""
    enum CodingKeys: String, CodingKey { case ops, message }
    public init(ops: [EditOp], message: String = "") { self.ops = ops; self.message = message }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        ops = c.lenient(.ops, []); message = c.lenient(.message, "")
    }
}

public struct Conflict: Codable, Sendable, Hashable, Identifiable {
    public var path: [String]
    public var winner: JSONValue
    public var candidates: [ConflictValue]
    public var id: String { path.joined(separator: ".") }
    enum CodingKeys: String, CodingKey { case path, winner, candidates }
    public init(path: [String], winner: JSONValue, candidates: [ConflictValue]) {
        self.path = path; self.winner = winner; self.candidates = candidates
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        path = c.lenient(.path, []); winner = c.lenient(.winner, .null); candidates = c.lenient(.candidates, [])
    }
}

public struct ConflictValue: Codable, Sendable, Hashable {
    public var value: JSONValue
    public var author: String
    public init(value: JSONValue, author: String) { self.value = value; self.author = author }
}

public struct ChangeInfo: Codable, Sendable, Hashable, Identifiable {
    public var hash: String
    public var author: String
    public var authorName: String
    public var tsMs: Int64
    public var message: String
    public var id: String { hash }
    enum CodingKeys: String, CodingKey { case hash, author, authorName = "author_name", tsMs = "ts_ms", message }
    public init(hash: String, author: String, authorName: String, tsMs: Int64, message: String) {
        self.hash = hash; self.author = author; self.authorName = authorName; self.tsMs = tsMs; self.message = message
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        hash = c.lenient(.hash, ""); author = c.lenient(.author, ""); authorName = c.lenient(.authorName, "")
        tsMs = c.lenient(.tsMs, 0); message = c.lenient(.message, "")
    }
}

// MARK: - Client views

/// `NodeView { device_id, name, anchor, online, addrs[], os, latency_ms, version, metrics: MetricsView? }`
public struct NodeView: Codable, Sendable, Hashable, Identifiable {
    public var deviceID: String = ""
    public var name: String = ""
    public var anchor: Bool = false
    public var online: Bool = false
    public var addrs: [String] = []
    public var os: String = ""
    public var latencyMs: Double?
    public var version: String = ""
    public var metrics: MetricsView?

    public var id: String { deviceID.isEmpty ? name : deviceID }

    enum CodingKeys: String, CodingKey {
        case deviceID = "device_id", name, anchor, online, addrs, os, latencyMs = "latency_ms", version, metrics
    }

    public init(deviceID: String, name: String, anchor: Bool, online: Bool, addrs: [String], os: String,
                latencyMs: Double?, version: String, metrics: MetricsView?) {
        self.deviceID = deviceID; self.name = name; self.anchor = anchor; self.online = online; self.addrs = addrs
        self.os = os; self.latencyMs = latencyMs; self.version = version; self.metrics = metrics
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        deviceID = c.lenient(.deviceID, ""); name = c.lenient(.name, ""); anchor = c.lenient(.anchor, false)
        online = c.lenient(.online, false); addrs = c.lenient(.addrs, []); os = c.lenient(.os, "")
        latencyMs = c.optional(.latencyMs); version = c.lenient(.version, ""); metrics = c.optional(.metrics)
    }

    /// Host part of the first address ("100.64.0.2:7443" → "100.64.0.2", "[fd7a::1]:7443" → "fd7a::1").
    public var primaryHost: String? {
        guard let addr = addrs.first, !addr.isEmpty else { return nil }
        return NodeView.host(of: addr)
    }

    public static func host(of addr: String) -> String {
        if addr.hasPrefix("[") , let end = addr.firstIndex(of: "]") {
            return String(addr[addr.index(after: addr.startIndex)..<end])
        }
        let colons = addr.filter { $0 == ":" }.count
        if colons == 1, let idx = addr.lastIndex(of: ":") { return String(addr[..<idx]) }
        return addr
    }
}

/// `MetricsView` (payload of `metrics.sample`).
public struct MetricsView: Codable, Sendable, Hashable {
    public var node: String = ""
    public var tsMs: Int64 = 0
    public var cpuPct: Double = 0
    public var memUsed: UInt64 = 0
    public var memTotal: UInt64 = 0
    public var load1: Double = 0
    public var diskUsed: UInt64 = 0
    public var diskTotal: UInt64 = 0
    public var netRxBps: Double = 0
    public var netTxBps: Double = 0
    public var uptimeSecs: UInt64 = 0
    public var services: [ServiceMetricsView] = []

    enum CodingKeys: String, CodingKey {
        case node, tsMs = "ts_ms", cpuPct = "cpu_pct", memUsed = "mem_used", memTotal = "mem_total", load1
        case diskUsed = "disk_used", diskTotal = "disk_total", netRxBps = "net_rx_bps", netTxBps = "net_tx_bps"
        case uptimeSecs = "uptime_secs", services
    }

    public init(node: String, tsMs: Int64, cpuPct: Double, memUsed: UInt64, memTotal: UInt64, load1: Double,
                diskUsed: UInt64, diskTotal: UInt64, netRxBps: Double, netTxBps: Double, uptimeSecs: UInt64,
                services: [ServiceMetricsView]) {
        self.node = node; self.tsMs = tsMs; self.cpuPct = cpuPct; self.memUsed = memUsed; self.memTotal = memTotal
        self.load1 = load1; self.diskUsed = diskUsed; self.diskTotal = diskTotal; self.netRxBps = netRxBps
        self.netTxBps = netTxBps; self.uptimeSecs = uptimeSecs; self.services = services
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        node = c.lenient(.node, ""); tsMs = c.lenient(.tsMs, 0); cpuPct = c.lenient(.cpuPct, 0)
        memUsed = c.lenient(.memUsed, 0); memTotal = c.lenient(.memTotal, 0); load1 = c.lenient(.load1, 0)
        diskUsed = c.lenient(.diskUsed, 0); diskTotal = c.lenient(.diskTotal, 0); netRxBps = c.lenient(.netRxBps, 0)
        netTxBps = c.lenient(.netTxBps, 0); uptimeSecs = c.lenient(.uptimeSecs, 0); services = c.lenient(.services, [])
    }

    public var memFraction: Double { memTotal == 0 ? 0 : Double(memUsed) / Double(memTotal) }
    public var diskFraction: Double { diskTotal == 0 ? 0 : Double(diskUsed) / Double(diskTotal) }
}

public struct ServiceMetricsView: Codable, Sendable, Hashable {
    public var name: String = ""
    public var cpuPct: Double = 0
    public var memBytes: UInt64 = 0
    public var netRxBps: Double = 0
    public var netTxBps: Double = 0

    enum CodingKeys: String, CodingKey {
        case name, cpuPct = "cpu_pct", memBytes = "mem_bytes", netRxBps = "net_rx_bps", netTxBps = "net_tx_bps"
    }

    public init(name: String, cpuPct: Double, memBytes: UInt64, netRxBps: Double, netTxBps: Double) {
        self.name = name; self.cpuPct = cpuPct; self.memBytes = memBytes; self.netRxBps = netRxBps; self.netTxBps = netTxBps
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = c.lenient(.name, ""); cpuPct = c.lenient(.cpuPct, 0); memBytes = c.lenient(.memBytes, 0)
        netRxBps = c.lenient(.netRxBps, 0); netTxBps = c.lenient(.netTxBps, 0)
    }
}

/// `LogLineView { service, ts_ms, stream, line }`
public struct LogLineView: Codable, Sendable, Hashable {
    public var service: String = ""
    public var tsMs: Int64 = 0
    /// stdout | stderr | system
    public var stream: String = "stdout"
    public var line: String = ""

    enum CodingKeys: String, CodingKey { case service, tsMs = "ts_ms", stream, line }

    public init(service: String, tsMs: Int64, stream: String, line: String) {
        self.service = service; self.tsMs = tsMs; self.stream = stream; self.line = line
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        service = c.lenient(.service, ""); tsMs = c.lenient(.tsMs, 0); stream = c.lenient(.stream, "stdout")
        line = c.lenient(.line, "")
    }
}

/// `node.info` result.
public struct NodeInfo: Codable, Sendable, Hashable {
    public var name: String = ""
    public var deviceID: String = ""
    public var anchor: Bool = false
    public var addrs: [String] = []
    public var os: String = ""
    public var arch: String = ""
    public var version: String = ""
    public var uptimeSecs: UInt64 = 0

    enum CodingKeys: String, CodingKey {
        case name, deviceID = "device_id", anchor, addrs, os, arch, version, uptimeSecs = "uptime_secs"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = c.lenient(.name, ""); deviceID = c.lenient(.deviceID, ""); anchor = c.lenient(.anchor, false)
        addrs = c.lenient(.addrs, []); os = c.lenient(.os, ""); arch = c.lenient(.arch, "")
        version = c.lenient(.version, ""); uptimeSecs = c.lenient(.uptimeSecs, 0)
    }
}

/// `models.status` result: `{quick:{available,node,model}, work:{...}}`
public struct ModelsStatus: Codable, Sendable, Hashable {
    public struct TierStatus: Codable, Sendable, Hashable {
        public var available: Bool = false
        public var node: String = ""
        public var model: String = ""
        enum CodingKeys: String, CodingKey { case available, node, model }
        public init(available: Bool, node: String, model: String) {
            self.available = available; self.node = node; self.model = model
        }
        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            available = c.lenient(.available, false); node = c.lenient(.node, ""); model = c.lenient(.model, "")
        }
    }
    public var quick: TierStatus
    public var work: TierStatus
    public init(quick: TierStatus, work: TierStatus) { self.quick = quick; self.work = work }
}

public struct ActionResult: Codable, Sendable, Hashable {
    public var ok: Bool
    public var message: String
    enum CodingKeys: String, CodingKey { case ok, message }
    public init(ok: Bool, message: String) { self.ok = ok; self.message = message }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        ok = c.lenient(.ok, false); message = c.lenient(.message, "")
    }
}

public struct CaptureResult: Codable, Sendable, Hashable {
    public var taskID: String
    enum CodingKeys: String, CodingKey { case taskID = "task_id" }
    public init(taskID: String) { self.taskID = taskID }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        taskID = c.lenient(.taskID, "")
    }
}

public struct ConfigSyncResult: Codable, Sendable, Hashable {
    public var pulled: Int = 0
    public var pushed: Int = 0
    enum CodingKeys: String, CodingKey { case pulled, pushed }
    public init(pulled: Int, pushed: Int) { self.pulled = pulled; self.pushed = pushed }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        pulled = c.lenient(.pulled, 0); pushed = c.lenient(.pushed, 0)
    }
}

/// `enroll.create_token` result.
public struct EnrollToken: Codable, Sendable, Hashable {
    public var token: String
    public var expiresMs: Int64
    public var ownerKey: String
    enum CodingKeys: String, CodingKey { case token, expiresMs = "expires_ms", ownerKey = "owner_key" }
    public init(token: String, expiresMs: Int64, ownerKey: String) {
        self.token = token; self.expiresMs = expiresMs; self.ownerKey = ownerKey
    }
}

// MARK: - Adapter payloads (paperless / lmstudio intents)

/// A document in `paperless.search` output (`{count, documents:[...]}`).
public struct PaperlessDocument: Codable, Sendable, Hashable, Identifiable {
    public var id: Int64 = 0
    public var title: String = ""
    public var created: String = ""
    public var correspondent: String = ""
    public var tags: [String] = []
    public var snippet: String = ""
    public var url: String = ""

    enum CodingKeys: String, CodingKey { case id, title, created, correspondent, tags, snippet, url }

    public init(id: Int64, title: String, created: String, correspondent: String, tags: [String], snippet: String,
                url: String) {
        self.id = id; self.title = title; self.created = created; self.correspondent = correspondent
        self.tags = tags; self.snippet = snippet; self.url = url
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = c.lenient(.id, 0); title = c.lenient(.title, ""); created = c.lenient(.created, "")
        correspondent = c.lenient(.correspondent, ""); tags = c.lenient(.tags, []); snippet = c.lenient(.snippet, "")
        url = c.lenient(.url, "")
    }
}

public struct PaperlessSearchResult: Codable, Sendable, Hashable {
    public var count: Int = 0
    public var documents: [PaperlessDocument] = []
    enum CodingKeys: String, CodingKey { case count, documents }
    public init(count: Int, documents: [PaperlessDocument]) { self.count = count; self.documents = documents }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        count = c.lenient(.count, 0); documents = c.lenient(.documents, [])
    }
}

/// An entry of `lmstudio.list_models` output (`{models:[...]}`); tolerant of extra fields.
public struct LMStudioModel: Codable, Sendable, Hashable, Identifiable {
    public var key: String = ""
    public var displayName: String = ""
    public var type: String = "llm"
    public var sizeBytes: UInt64 = 0
    public var loaded: Bool = false
    public var tier: Tier?

    public var id: String { key }

    enum CodingKeys: String, CodingKey {
        case key, displayName = "display_name", type, sizeBytes = "size_bytes", loaded, tier
    }

    public init(key: String, displayName: String, type: String = "llm", sizeBytes: UInt64, loaded: Bool, tier: Tier? = nil) {
        self.key = key; self.displayName = displayName; self.type = type; self.sizeBytes = sizeBytes
        self.loaded = loaded; self.tier = tier
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        key = c.lenient(.key, ""); displayName = c.lenient(.displayName, key); type = c.lenient(.type, "llm")
        sizeBytes = c.lenient(.sizeBytes, 0); loaded = c.lenient(.loaded, false); tier = c.optional(.tier)
    }
}
