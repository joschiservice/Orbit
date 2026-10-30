import Foundation

// Mirrors of `crates/orbit-agent/src/apps.rs` (Rpc `apps.*`).

/// Apps the Apps tab offers.
public enum AppID: String, LenientStringEnum, Identifiable {
    case mail, llm, paperless, zettelrobbe, unknown
    public static var fallback: AppID { .unknown }
    public var id: String { rawValue }
    public var title: String {
        switch self {
        case .mail: "Mail"
        case .llm: "Local AI"
        case .paperless: "Paperless-ngx"
        case .zettelrobbe: "Zettelrobbe"
        case .unknown: "App"
        }
    }
    public var symbol: String {
        switch self {
        case .mail: "envelope"
        case .llm: "sparkles"
        case .paperless: "doc.text.magnifyingglass"
        case .zettelrobbe: "wand.and.stars"
        case .unknown: "app"
        }
    }
    public var summary: String {
        switch self {
        case .mail: "Syncs and archives your mailboxes so you can search them and run tasks on new mail."
        case .llm: "Language models for the assistant and your tasks, running on your own hardware."
        case .paperless: "Scans, OCRs and archives your documents so they're searchable and the assistant can file new ones."
        case .zettelrobbe: "Tags, titles and sorts new Paperless documents with AI, and re-OCRs bad scans."
        case .unknown: ""
        }
    }
    /// Adapter kinds that make an app "installed".
    public var adapterKinds: Set<String> {
        switch self {
        case .mail: ["mail"]
        case .llm: ["lmstudio", "ollama"]
        case .paperless: ["paperless"]
        case .zettelrobbe, .unknown: []
        }
    }
    /// Apps without an adapter are installed when this service exists.
    public var serviceName: String? { self == .zettelrobbe ? "zettelrobbe" : nil }
    /// Runs in Docker on its node.
    public var needsDocker: Bool { self == .paperless || self == .zettelrobbe }
}

public enum LLMRuntime: String, LenientStringEnum, Identifiable {
    case lmstudio, ollama
    public static var fallback: LLMRuntime { .lmstudio }
    public var id: String { rawValue }
    public var title: String { self == .lmstudio ? "LM Studio" : "Ollama" }
}

/// `apps.probe` of one node (`apps.list` returns one per online node).
public struct NodeApps: Codable, Sendable, Hashable, Identifiable {
    public struct RuntimeProbe: Codable, Sendable, Hashable {
        public var installed = false
        public var running = false
        /// Ollama only: installed by Orbit into ORBIT_HOME/runtimes.
        public var managed = false
        public var version: String?
        public var path: String?
        /// Ollama only: Orbit can download it for this platform.
        public var downloadable = false
        enum CodingKeys: String, CodingKey { case installed, running, managed, version, path, downloadable }
        public init(installed: Bool = false, running: Bool = false, managed: Bool = false, version: String? = nil,
                    path: String? = nil, downloadable: Bool = false) {
            self.installed = installed; self.running = running; self.managed = managed
            self.version = version; self.path = path; self.downloadable = downloadable
        }
        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            installed = c.lenient(.installed, false); running = c.lenient(.running, false)
            managed = c.lenient(.managed, false); version = c.lenient(.version, nil)
            path = c.lenient(.path, nil); downloadable = c.lenient(.downloadable, false)
        }
    }
    public struct Runtimes: Codable, Sendable, Hashable {
        public var lmstudio = RuntimeProbe()
        public var ollama = RuntimeProbe()
        enum CodingKeys: String, CodingKey { case lmstudio, ollama }
        public init(lmstudio: RuntimeProbe = .init(), ollama: RuntimeProbe = .init()) { self.lmstudio = lmstudio; self.ollama = ollama }
        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            lmstudio = c.lenient(.lmstudio, RuntimeProbe()); ollama = c.lenient(.ollama, RuntimeProbe())
        }
        public subscript(_ r: LLMRuntime) -> RuntimeProbe { r == .lmstudio ? lmstudio : ollama }
    }
    public struct MailProbe: Codable, Sendable, Hashable {
        /// Path of the orbit-mail binary on that node, if any.
        public var binary: String?
        enum CodingKeys: String, CodingKey { case binary }
        public init(binary: String? = nil) { self.binary = binary }
        public init(from decoder: Decoder) throws {
            binary = (try? decoder.container(keyedBy: CodingKeys.self))?.lenient(.binary, nil)
        }
    }

    public var node: String
    public var os: String
    public var arch: String
    public var anchor: Bool
    public var runtimes: Runtimes
    public struct DockerProbe: Codable, Sendable, Hashable {
        public var available = false
        public var version: String?
        enum CodingKeys: String, CodingKey { case available, version }
        public init(available: Bool = false, version: String? = nil) { self.available = available; self.version = version }
        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            available = c.lenient(.available, false); version = c.lenient(.version, nil)
        }
    }

    public var mail: MailProbe
    public var docker: DockerProbe
    public var jobs: [AppJob]
    public var id: String { node }

    enum CodingKeys: String, CodingKey { case node, os, arch, anchor, runtimes, mail, docker, jobs }
    public init(node: String, os: String = "macos", arch: String = "aarch64", anchor: Bool = false,
                runtimes: Runtimes = .init(), mail: MailProbe = .init(), docker: DockerProbe = .init(), jobs: [AppJob] = []) {
        self.node = node; self.os = os; self.arch = arch; self.anchor = anchor
        self.runtimes = runtimes; self.mail = mail; self.docker = docker; self.jobs = jobs
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        node = c.lenient(.node, ""); os = c.lenient(.os, ""); arch = c.lenient(.arch, "")
        anchor = c.lenient(.anchor, false); runtimes = c.lenient(.runtimes, Runtimes())
        mail = c.lenient(.mail, MailProbe()); docker = c.lenient(.docker, DockerProbe()); jobs = c.lenient(.jobs, [])
    }
}

public enum JobState: String, LenientStringEnum {
    case pending, running, done, failed, skipped, cancelled
    public static var fallback: JobState { .pending }
    public var finished: Bool { self == .done || self == .failed || self == .cancelled }
}

/// An install or model update on a node (`apps.job` event payload).
public struct AppJob: Codable, Sendable, Hashable, Identifiable {
    public struct Step: Codable, Sendable, Hashable, Identifiable {
        public var id: String
        public var title: String
        public var state: JobState
        public var detail: String
        public var progress: Double?
        enum CodingKeys: String, CodingKey { case id, title, state, detail, progress }
        public init(id: String, title: String, state: JobState = .pending, detail: String = "", progress: Double? = nil) {
            self.id = id; self.title = title; self.state = state; self.detail = detail; self.progress = progress
        }
        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            id = c.lenient(.id, ""); title = c.lenient(.title, ""); state = c.lenient(.state, .pending)
            detail = c.lenient(.detail, ""); progress = c.lenient(.progress, nil)
        }
    }

    public var id: String
    public var app: AppID
    public var node: String
    public var title: String
    public var state: JobState
    public var steps: [Step]
    public var progress: Double
    public var message: String
    public var startedMs: Int64
    public var updatedMs: Int64
    public var finishedMs: Int64?

    enum CodingKeys: String, CodingKey {
        case id, app, node, title, state, steps, progress, message
        case startedMs = "started_ms", updatedMs = "updated_ms", finishedMs = "finished_ms"
    }
    public init(id: String, app: AppID, node: String, title: String, state: JobState = .running, steps: [Step],
                progress: Double = 0, message: String = "", startedMs: Int64 = 0, updatedMs: Int64 = 0, finishedMs: Int64? = nil) {
        self.id = id; self.app = app; self.node = node; self.title = title; self.state = state; self.steps = steps
        self.progress = progress; self.message = message; self.startedMs = startedMs; self.updatedMs = updatedMs
        self.finishedMs = finishedMs
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = c.lenient(.id, ""); app = c.lenient(.app, .unknown); node = c.lenient(.node, "")
        title = c.lenient(.title, ""); state = c.lenient(.state, .pending); steps = c.lenient(.steps, [])
        progress = c.lenient(.progress, 0); message = c.lenient(.message, "")
        startedMs = c.lenient(.startedMs, 0); updatedMs = c.lenient(.updatedMs, 0); finishedMs = c.lenient(.finishedMs, nil)
    }

    /// The step running now (or the failed one).
    public var current: Step? {
        steps.first { $0.state == .running } ?? steps.first { $0.state == .failed }
    }
}

/// `apps.models`: models of the Local AI runtime on a node.
public struct LocalModels: Codable, Sendable, Hashable {
    public struct Model: Codable, Sendable, Hashable, Identifiable {
        public var id: String
        public var title: String
        public var sizeBytes: UInt64
        public var loaded: Bool
        public var format: String
        enum CodingKeys: String, CodingKey { case id, title, loaded, format, sizeBytes = "size_bytes" }
        public init(id: String, title: String, sizeBytes: UInt64 = 0, loaded: Bool = false, format: String = "") {
            self.id = id; self.title = title; self.sizeBytes = sizeBytes; self.loaded = loaded; self.format = format
        }
        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            id = c.lenient(.id, ""); title = c.lenient(.title, ""); sizeBytes = c.lenient(.sizeBytes, 0)
            loaded = c.lenient(.loaded, false); format = c.lenient(.format, "")
        }
    }
    public struct Suggestion: Codable, Sendable, Hashable, Identifiable {
        public var id: String
        public var title: String
        public var note: String
        enum CodingKeys: String, CodingKey { case id, title, note }
        public init(id: String, title: String, note: String = "") { self.id = id; self.title = title; self.note = note }
        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            id = c.lenient(.id, ""); title = c.lenient(.title, ""); note = c.lenient(.note, "")
        }
    }
    public var runtime: LLMRuntime
    public var reachable: Bool
    public var error: String?
    public var downloaded: [Model]
    public var suggested: [Suggestion]

    enum CodingKeys: String, CodingKey { case runtime, reachable, error, downloaded, suggested }
    public init(runtime: LLMRuntime, reachable: Bool = true, error: String? = nil, downloaded: [Model] = [], suggested: [Suggestion] = []) {
        self.runtime = runtime; self.reachable = reachable; self.error = error; self.downloaded = downloaded; self.suggested = suggested
    }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        runtime = c.lenient(.runtime, .lmstudio); reachable = c.lenient(.reachable, false); error = c.lenient(.error, nil)
        downloaded = c.lenient(.downloaded, []); suggested = c.lenient(.suggested, [])
    }
}

/// First mail account for `apps.install {app: "mail"}`. The password goes only to the
/// node that runs orbit-mail (its secrets.toml), never into the replicated config.
public struct MailAccountInput: Codable, Sendable, Hashable {
    public var email: String
    /// "gmail" | "imap"
    public var provider: String
    public var host: String
    public var port: Int?
    public var starttls: Bool
    public var username: String
    public var password: String
    public var mode: String
    public init(email: String = "", provider: String = "gmail", host: String = "", port: Int? = nil, starttls: Bool = false,
                username: String = "", password: String = "", mode: String = "full") {
        self.email = email; self.provider = provider; self.host = host; self.port = port
        self.starttls = starttls; self.username = username; self.password = password; self.mode = mode
    }
}

/// Paperless-ngx admin account and OCR settings for `apps.install {app: "paperless"}`.
/// The password goes only to the node's `.env` next to the compose file.
public struct PaperlessInput: Codable, Sendable, Hashable {
    public var username: String
    public var password: String
    /// Tesseract languages, e.g. "deu+eng".
    public var ocrLanguage: String
    public var timeZone: String
    enum CodingKeys: String, CodingKey { case username, password, ocrLanguage = "ocr_language", timeZone = "time_zone" }
    public init(username: String = "admin", password: String = "", ocrLanguage: String = "eng", timeZone: String = TimeZone.current.identifier) {
        self.username = username; self.password = password; self.ocrLanguage = ocrLanguage; self.timeZone = timeZone
    }
}
