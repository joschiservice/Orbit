import Foundation

// Mirrors `crates/orbit-core/src/intent.rs`.

public enum Permission: String, LenientStringEnum, Comparable {
    case read, write, destructive
    public static var fallback: Permission { .destructive }
    private var rank: Int { switch self { case .read: 0; case .write: 1; case .destructive: 2 } }
    public static func < (a: Permission, b: Permission) -> Bool { a.rank < b.rank }
}

public struct IntentDef: Codable, Sendable, Hashable, Identifiable {
    public var name: String
    public var title: String
    public var description: String
    public var permission: Permission
    public var inputSchema: JSONValue
    public var outputSchema: JSONValue
    public var node: String = ""
    public var adapter: String = ""
    public var `internal`: Bool = false

    public var id: String { node.isEmpty ? name : "\(node)/\(name)" }

    enum CodingKeys: String, CodingKey {
        case name, title, description, permission, inputSchema = "input_schema", outputSchema = "output_schema"
        case node, adapter, `internal`
    }

    public init(name: String, title: String, description: String, permission: Permission,
                inputSchema: JSONValue = ["type": "object", "properties": [:]], outputSchema: JSONValue = .null,
                node: String = "", adapter: String = "", internal: Bool = false) {
        self.name = name; self.title = title; self.description = description; self.permission = permission
        self.inputSchema = inputSchema; self.outputSchema = outputSchema; self.node = node; self.adapter = adapter
        self.internal = `internal`
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = try c.decode(String.self, forKey: .name)
        title = c.lenient(.title, name)
        description = c.lenient(.description, "")
        permission = c.lenient(.permission, .destructive)
        inputSchema = c.lenient(.inputSchema, .null)
        outputSchema = c.lenient(.outputSchema, .null)
        node = c.lenient(.node, ""); adapter = c.lenient(.adapter, ""); `internal` = c.lenient(.internal, false)
    }
}

public struct EventDef: Codable, Sendable, Hashable {
    public var name: String
    public var description: String
    public var payloadSchema: JSONValue
    public var node: String = ""

    enum CodingKeys: String, CodingKey { case name, description, payloadSchema = "payload_schema", node }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = try c.decode(String.self, forKey: .name)
        description = c.lenient(.description, ""); payloadSchema = c.lenient(.payloadSchema, .null)
        node = c.lenient(.node, "")
    }
}

/// `orbit_core::Event` as delivered to `subscribe` listeners.
public struct OrbitEvent: Codable, Sendable, Hashable, Identifiable {
    public var id: String
    public var name: String
    public var node: String
    public var tsMs: Int64
    public var payload: JSONValue

    enum CodingKeys: String, CodingKey { case id, name, node, tsMs = "ts_ms", payload }

    public init(id: String = UUID().uuidString, name: String, node: String, tsMs: Int64 = Clock.nowMs,
                payload: JSONValue) {
        self.id = id; self.name = name; self.node = node; self.tsMs = tsMs; self.payload = payload
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = c.lenient(.id, UUID().uuidString)
        name = try c.decode(String.self, forKey: .name)
        node = c.lenient(.node, ""); tsMs = c.lenient(.tsMs, 0); payload = c.lenient(.payload, .null)
    }

    /// Glob match with `*` and `?` (same semantics as `orbit_core::glob_match`).
    public static func glob(_ pattern: String, _ text: String) -> Bool {
        let p = Array(pattern.utf8), t = Array(text.utf8)
        func rec(_ i: Int, _ j: Int) -> Bool {
            if i == p.count { return j == t.count }
            if p[i] == UInt8(ascii: "*") { return rec(i + 1, j) || (j < t.count && rec(i, j + 1)) }
            guard j < t.count else { return false }
            if p[i] == UInt8(ascii: "?") || p[i] == t[j] { return rec(i + 1, j + 1) }
            return false
        }
        return rec(0, 0)
    }
}

/// `#[serde(tag = "type", rename_all = "snake_case")] enum Caller`
public enum Caller: Codable, Sendable, Hashable {
    case user(device: String)
    case assistant(device: String, conversationID: String)
    case task(taskID: String)
    case mcp(device: String, client: String)
    case system

    enum CodingKeys: String, CodingKey { case type, device, conversationID = "conversation_id", taskID = "task_id", client }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let type = try c.decode(String.self, forKey: .type)
        switch type {
        case "user": self = .user(device: try c.decode(String.self, forKey: .device))
        case "assistant":
            self = .assistant(device: try c.decode(String.self, forKey: .device),
                              conversationID: try c.decode(String.self, forKey: .conversationID))
        case "task": self = .task(taskID: try c.decode(String.self, forKey: .taskID))
        case "mcp":
            self = .mcp(device: try c.decode(String.self, forKey: .device), client: try c.decode(String.self, forKey: .client))
        case "system": self = .system
        default:
            throw DecodingError.dataCorruptedError(forKey: .type, in: c, debugDescription: "unknown caller \(type)")
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .user(let device):
            try c.encode("user", forKey: .type); try c.encode(device, forKey: .device)
        case let .assistant(device, conversationID):
            try c.encode("assistant", forKey: .type); try c.encode(device, forKey: .device)
            try c.encode(conversationID, forKey: .conversationID)
        case .task(let taskID):
            try c.encode("task", forKey: .type); try c.encode(taskID, forKey: .taskID)
        case let .mcp(device, client):
            try c.encode("mcp", forKey: .type); try c.encode(device, forKey: .device); try c.encode(client, forKey: .client)
        case .system:
            try c.encode("system", forKey: .type)
        }
    }

    /// Same as `Caller::label()`.
    public var label: String {
        switch self {
        case .user(let d): "user:\(d.prefix(8))"
        case .assistant(_, let conv): "assistant:\(conv)"
        case .task(let t): "task:\(t)"
        case .mcp(_, let client): "mcp:\(client)"
        case .system: "system"
        }
    }
}

/// `#[serde(default)] struct Glance` — a live card for a service.
public struct Glance: Codable, Sendable, Hashable, Identifiable {
    public var service: String = ""
    public var adapter: String = ""
    public var title: String = ""
    public var summary: String = ""
    public var metrics: [GlanceMetric] = []
    public var level: String = "ok"
    public var updatedMs: Int64 = 0

    public var id: String { "\(service)/\(adapter)" }

    enum CodingKeys: String, CodingKey { case service, adapter, title, summary, metrics, level, updatedMs = "updated_ms" }

    public init(service: String, adapter: String, title: String, summary: String, metrics: [GlanceMetric] = [],
                level: String = "ok", updatedMs: Int64 = Clock.nowMs) {
        self.service = service; self.adapter = adapter; self.title = title; self.summary = summary
        self.metrics = metrics; self.level = level; self.updatedMs = updatedMs
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        service = c.lenient(.service, ""); adapter = c.lenient(.adapter, ""); title = c.lenient(.title, "")
        summary = c.lenient(.summary, ""); metrics = c.lenient(.metrics, []); level = c.lenient(.level, "ok")
        updatedMs = c.lenient(.updatedMs, 0)
    }
}

public struct GlanceMetric: Codable, Sendable, Hashable {
    public var label: String
    public var value: String
    public init(label: String, value: String) { self.label = label; self.value = value }
}

/// `#[serde(default)] struct SearchHit` (command palette).
public struct SearchHit: Codable, Sendable, Hashable, Identifiable {
    public var id: String = ""
    public var title: String = ""
    public var snippet: String = ""
    public var kind: String = ""
    public var service: String = ""
    public var node: String = ""
    public var url: String = ""
    public var score: Double = 0
    public var openIntent: String = ""
    public var openInput: JSONValue = .null

    enum CodingKeys: String, CodingKey {
        case id, title, snippet, kind, service, node, url, score, openIntent = "open_intent", openInput = "open_input"
    }

    public init(id: String, title: String, snippet: String = "", kind: String, service: String = "", node: String = "",
                url: String = "", score: Double = 0, openIntent: String = "", openInput: JSONValue = .null) {
        self.id = id; self.title = title; self.snippet = snippet; self.kind = kind; self.service = service
        self.node = node; self.url = url; self.score = score; self.openIntent = openIntent; self.openInput = openInput
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = c.lenient(.id, ""); title = c.lenient(.title, ""); snippet = c.lenient(.snippet, "")
        kind = c.lenient(.kind, ""); service = c.lenient(.service, ""); node = c.lenient(.node, "")
        url = c.lenient(.url, ""); score = c.lenient(.score, 0); openIntent = c.lenient(.openIntent, "")
        openInput = c.lenient(.openInput, .null)
    }
}

/// `#[serde(default)] struct Notification`
public struct OrbitNotification: Codable, Sendable, Hashable {
    public var title: String = ""
    public var body: String = ""
    public var url: String = ""
    public var taskID: String = ""
    public var thread: String = ""

    enum CodingKeys: String, CodingKey { case title, body, url, taskID = "task_id", thread }

    public init(title: String, body: String, url: String = "", taskID: String = "", thread: String = "") {
        self.title = title; self.body = body; self.url = url; self.taskID = taskID; self.thread = thread
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        title = c.lenient(.title, ""); body = c.lenient(.body, ""); url = c.lenient(.url, "")
        taskID = c.lenient(.taskID, ""); thread = c.lenient(.thread, "")
    }
}

public enum Clock {
    public static var nowMs: Int64 { Int64(Date().timeIntervalSince1970 * 1000) }
}
