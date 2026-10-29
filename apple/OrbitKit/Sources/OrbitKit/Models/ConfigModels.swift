import Foundation

// Mirrors `crates/orbit-core/src/model.rs`.

public enum DeviceKind: String, LenientStringEnum {
    case node, client
    public static var fallback: DeviceKind { .node }
}

public enum Desired: String, LenientStringEnum {
    case running, stopped
    public static var fallback: Desired { .running }
}

public enum RunState: String, LenientStringEnum {
    case running, stopped, starting, failed, unknown
    public static var fallback: RunState { .unknown }
}

public enum Tier: String, LenientStringEnum {
    case quick, work
    public static var fallback: Tier { .quick }
}

/// `#[serde(default)] struct OrbitConfig`
public struct OrbitConfig: Codable, Sendable, Hashable {
    public var ownerKey: String = ""
    public var devices: [String: Device] = [:]
    public var services: [String: ServiceSpec] = [:]
    public var adapters: [String: AdapterConfig] = [:]
    public var models: ModelsConfig = .init()
    public var tasks: [String: TaskSpec] = [:]
    public var grants: [String: Grant] = [:]
    public var push: PushConfig = .init()

    enum CodingKeys: String, CodingKey {
        case ownerKey = "owner_key", devices, services, adapters, models, tasks, grants, push
    }

    public init() {}

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        ownerKey = c.lenient(.ownerKey, "")
        devices = c.lenient(.devices, [:])
        services = c.lenient(.services, [:])
        adapters = c.lenient(.adapters, [:])
        models = c.lenient(.models, .init())
        tasks = c.lenient(.tasks, [:])
        grants = c.lenient(.grants, [:])
        push = c.lenient(.push, .init())
    }

    public var nodes: [(id: String, device: Device)] {
        devices.filter { $0.value.kind == .node && !$0.value.revoked }
            .sorted { $0.value.name < $1.value.name }
            .map { (id: $0.key, device: $0.value) }
    }
    public var anchor: (id: String, device: Device)? { nodes.first { $0.device.anchor } }
}

/// `#[serde(default)] struct Device`
public struct Device: Codable, Sendable, Hashable {
    public var name: String = ""
    public var kind: DeviceKind = .node
    public var addrs: [String] = []
    public var anchor: Bool = false
    public var os: String = ""
    public var enrolledAt: Int64 = 0
    public var enrollmentSig: String = ""
    public var revoked: Bool = false
    public var revocationSig: String = ""
    public var pushToken: String = ""
    public var pushEnv: String = ""

    enum CodingKeys: String, CodingKey {
        case name, kind, addrs, anchor, os
        case enrolledAt = "enrolled_at", enrollmentSig = "enrollment_sig", revoked
        case revocationSig = "revocation_sig", pushToken = "push_token", pushEnv = "push_env"
    }

    public init(name: String = "", kind: DeviceKind = .node, addrs: [String] = [], anchor: Bool = false,
                os: String = "", enrolledAt: Int64 = 0) {
        self.name = name; self.kind = kind; self.addrs = addrs; self.anchor = anchor; self.os = os
        self.enrolledAt = enrolledAt
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = c.lenient(.name, "")
        kind = c.lenient(.kind, .node)
        addrs = c.lenient(.addrs, [])
        anchor = c.lenient(.anchor, false)
        os = c.lenient(.os, "")
        enrolledAt = c.lenient(.enrolledAt, 0)
        enrollmentSig = c.lenient(.enrollmentSig, "")
        revoked = c.lenient(.revoked, false)
        revocationSig = c.lenient(.revocationSig, "")
        pushToken = c.lenient(.pushToken, "")
        pushEnv = c.lenient(.pushEnv, "")
    }
}

/// `#[serde(default)] struct ServiceSpec`
public struct ServiceSpec: Codable, Sendable, Hashable {
    public var name: String = ""
    public var node: String = ""
    public var runtime: Runtime = .default
    public var desired: Desired = .running
    public var webUI: String = ""
    public var adapter: String = ""
    public var healthURL: String = ""
    public var description: String = ""
    public var icon: String = ""

    enum CodingKeys: String, CodingKey {
        case name, node, runtime, desired, webUI = "web_ui", adapter, healthURL = "health_url", description, icon
    }

    public init(name: String, node: String, runtime: Runtime, desired: Desired = .running, webUI: String = "",
                adapter: String = "", healthURL: String = "", description: String = "", icon: String = "") {
        self.name = name; self.node = node; self.runtime = runtime; self.desired = desired; self.webUI = webUI
        self.adapter = adapter; self.healthURL = healthURL; self.description = description; self.icon = icon
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = c.lenient(.name, "")
        node = c.lenient(.node, "")
        runtime = c.lenient(.runtime, .default)
        desired = c.lenient(.desired, .running)
        webUI = c.lenient(.webUI, "")
        adapter = c.lenient(.adapter, "")
        healthURL = c.lenient(.healthURL, "")
        description = c.lenient(.description, "")
        icon = c.lenient(.icon, "")
    }
}

/// `#[serde(tag = "type", rename_all = "snake_case")] enum Runtime`
public enum Runtime: Codable, Sendable, Hashable {
    case docker(container: String, image: String = "", ports: [String] = [], env: [String] = [], volumes: [String] = [])
    case compose(file: String, project: String = "", main: String = "")
    case launchd(label: String, plist: String = "")
    case systemd(unit: String, user: Bool = false)
    case command(start: String, stop: String, status: String = "", logs: String = "", update: String = "")

    public static var `default`: Runtime { .command(start: "", stop: "") }

    public var kind: String {
        switch self {
        case .docker: "docker"
        case .compose: "compose"
        case .launchd: "launchd"
        case .systemd: "systemd"
        case .command: "command"
        }
    }

    enum CodingKeys: String, CodingKey {
        case type, container, image, ports, env, volumes, file, project, main, label, plist, unit, user
        case start, stop, status, logs, update
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let type = try c.decode(String.self, forKey: .type)
        switch type {
        case "docker":
            self = .docker(container: try c.decode(String.self, forKey: .container), image: c.lenient(.image, ""),
                           ports: c.lenient(.ports, []), env: c.lenient(.env, []), volumes: c.lenient(.volumes, []))
        case "compose":
            self = .compose(file: try c.decode(String.self, forKey: .file), project: c.lenient(.project, ""),
                            main: c.lenient(.main, ""))
        case "launchd":
            self = .launchd(label: try c.decode(String.self, forKey: .label), plist: c.lenient(.plist, ""))
        case "systemd":
            self = .systemd(unit: try c.decode(String.self, forKey: .unit), user: c.lenient(.user, false))
        case "command":
            self = .command(start: c.lenient(.start, ""), stop: c.lenient(.stop, ""), status: c.lenient(.status, ""),
                            logs: c.lenient(.logs, ""), update: c.lenient(.update, ""))
        default:
            throw DecodingError.dataCorruptedError(forKey: .type, in: c, debugDescription: "unknown runtime \(type)")
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(kind, forKey: .type)
        switch self {
        case let .docker(container, image, ports, env, volumes):
            try c.encode(container, forKey: .container); try c.encode(image, forKey: .image)
            try c.encode(ports, forKey: .ports); try c.encode(env, forKey: .env); try c.encode(volumes, forKey: .volumes)
        case let .compose(file, project, main):
            try c.encode(file, forKey: .file); try c.encode(project, forKey: .project); try c.encode(main, forKey: .main)
        case let .launchd(label, plist):
            try c.encode(label, forKey: .label); try c.encode(plist, forKey: .plist)
        case let .systemd(unit, user):
            try c.encode(unit, forKey: .unit); try c.encode(user, forKey: .user)
        case let .command(start, stop, status, logs, update):
            try c.encode(start, forKey: .start); try c.encode(stop, forKey: .stop); try c.encode(status, forKey: .status)
            try c.encode(logs, forKey: .logs); try c.encode(update, forKey: .update)
        }
    }

    /// One-line description for the UI.
    public var summary: String {
        switch self {
        case let .docker(container, image, _, _, _): image.isEmpty ? "docker · \(container)" : "docker · \(image)"
        case let .compose(file, project, _): "compose · \(project.isEmpty ? file : project)"
        case let .launchd(label, _): "launchd · \(label)"
        case let .systemd(unit, user): "systemd\(user ? " (user)" : "") · \(unit)"
        case let .command(start, _, _, _, _): "command · \(start)"
        }
    }
}

/// `#[serde(default)] struct AdapterConfig`
public struct AdapterConfig: Codable, Sendable, Hashable {
    public var kind: String = ""
    public var service: String = ""
    public var node: String = ""
    public var settings: JSONValue = .null

    enum CodingKeys: String, CodingKey { case kind, service, node, settings }

    public init(kind: String, service: String = "", node: String = "", settings: JSONValue = .null) {
        self.kind = kind; self.service = service; self.node = node; self.settings = settings
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        kind = c.lenient(.kind, ""); service = c.lenient(.service, ""); node = c.lenient(.node, "")
        settings = c.lenient(.settings, .null)
    }
}

/// `#[serde(default)] struct ModelsConfig`
public struct ModelsConfig: Codable, Sendable, Hashable {
    public var quick = TierConfig(model: "google/gemma-4-26b-a4b", resident: true, context: 32768)
    public var work = TierConfig(model: "qwen/qwen3.8-27b", resident: false, context: 65536)
    public var workIdleUnloadSecs: UInt64 = 600

    enum CodingKeys: String, CodingKey { case quick, work, workIdleUnloadSecs = "work_idle_unload_secs" }

    public init() {}

    public init(from decoder: Decoder) throws {
        let d = ModelsConfig()
        let c = try decoder.container(keyedBy: CodingKeys.self)
        quick = c.lenient(.quick, d.quick); work = c.lenient(.work, d.work)
        workIdleUnloadSecs = c.lenient(.workIdleUnloadSecs, d.workIdleUnloadSecs)
    }
}

/// `#[serde(default)] struct TierConfig`
public struct TierConfig: Codable, Sendable, Hashable {
    public var model: String = ""
    public var resident: Bool = false
    public var context: UInt32 = 0

    enum CodingKeys: String, CodingKey { case model, resident, context }

    public init(model: String = "", resident: Bool = false, context: UInt32 = 0) {
        self.model = model; self.resident = resident; self.context = context
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        model = c.lenient(.model, ""); resident = c.lenient(.resident, false); context = c.lenient(.context, 0)
    }
}

/// `#[serde(default)] struct PushConfig`
public struct PushConfig: Codable, Sendable, Hashable {
    public var apnsTeamID: String = ""
    public var apnsKeyID: String = ""
    public var apnsTopic: String = ""
    public var apnsKeySecret: String = ""

    enum CodingKeys: String, CodingKey {
        case apnsTeamID = "apns_team_id", apnsKeyID = "apns_key_id", apnsTopic = "apns_topic"
        case apnsKeySecret = "apns_key_secret"
    }

    public init() {}

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        apnsTeamID = c.lenient(.apnsTeamID, ""); apnsKeyID = c.lenient(.apnsKeyID, "")
        apnsTopic = c.lenient(.apnsTopic, ""); apnsKeySecret = c.lenient(.apnsKeySecret, "")
    }
}

/// `#[serde(default)] struct ServiceState` — live status of one service.
public struct ServiceState: Codable, Sendable, Hashable, Identifiable {
    public var name: String = ""
    public var node: String = ""
    public var runtime: String = ""
    public var state: RunState = .unknown
    public var desired: Desired = .running
    public var detail: String = ""
    public var cpuPct: Double = 0
    public var memBytes: UInt64 = 0
    public var sinceUnix: Int64 = 0
    public var health: String = ""
    public var webUI: String = ""
    public var adapter: String = ""

    public var id: String { name }

    enum CodingKeys: String, CodingKey {
        case name, node, runtime, state, desired, detail, cpuPct = "cpu_pct", memBytes = "mem_bytes"
        case sinceUnix = "since_unix", health, webUI = "web_ui", adapter
    }

    public init(name: String, node: String, runtime: String, state: RunState, desired: Desired = .running,
                detail: String = "", cpuPct: Double = 0, memBytes: UInt64 = 0, sinceUnix: Int64 = 0,
                health: String = "", webUI: String = "", adapter: String = "") {
        self.name = name; self.node = node; self.runtime = runtime; self.state = state; self.desired = desired
        self.detail = detail; self.cpuPct = cpuPct; self.memBytes = memBytes; self.sinceUnix = sinceUnix
        self.health = health; self.webUI = webUI; self.adapter = adapter
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = c.lenient(.name, ""); node = c.lenient(.node, ""); runtime = c.lenient(.runtime, "")
        state = c.lenient(.state, .unknown); desired = c.lenient(.desired, .running); detail = c.lenient(.detail, "")
        cpuPct = c.lenient(.cpuPct, 0); memBytes = c.lenient(.memBytes, 0); sinceUnix = c.lenient(.sinceUnix, 0)
        health = c.lenient(.health, ""); webUI = c.lenient(.webUI, ""); adapter = c.lenient(.adapter, "")
    }
}
