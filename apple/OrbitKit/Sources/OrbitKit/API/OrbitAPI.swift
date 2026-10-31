import Foundation

/// Typed layer over `OrbitBackend.call`: encodes params, decodes results into the
/// Codable mirrors of `orbit-core` types.
public final class OrbitAPI: Sendable {
    public let backend: OrbitBackend
    public let kind: BackendKind

    public init(backend: OrbitBackend, kind: BackendKind) {
        self.backend = backend
        self.kind = kind
    }

    public var deviceID: String { backend.deviceId }
    public var isEnrolled: Bool { backend.isEnrolled }

    // MARK: generic

    public func call<R: Decodable>(_ method: String, _ params: JSONValue = [:], as: R.Type = R.self) async throws -> R {
        let raw = try await backend.call(method, params.compactString)
        do {
            return try JSONCoding.decode(R.self, from: raw.isEmpty ? "null" : raw)
        } catch {
            throw OrbitError(.internal, "Could not decode \(method) result: \(error)")
        }
    }

    public func call<P: Encodable, R: Decodable>(_ method: String, encoding params: P, as: R.Type = R.self) async throws -> R {
        try await call(method, try JSONValue(encoding: params), as: R.self)
    }

    /// Fire-and-forget style methods returning `{}`.
    public func perform(_ method: String, _ params: JSONValue = [:]) async throws {
        _ = try await backend.call(method, params.compactString)
    }

    // MARK: enrollment

    public func join(token: String, deviceName: String) async throws {
        try await backend.join(token: token, deviceName: deviceName)
    }
    public func createEnrollToken(name: String, kind: DeviceKind) async throws -> EnrollToken {
        try await call("enroll.create_token", ["name": .string(name), "kind": .string(kind.rawValue)])
    }
    public func revoke(deviceID: String) async throws {
        try await perform("enroll.revoke", ["device_id": .string(deviceID)])
    }

    // MARK: nodes & services

    public func nodes() async throws -> [NodeView] { try await call("nodes.list") }
    public func services() async throws -> [ServiceState] { try await call("services.list") }
    public func serviceAction(_ service: String, _ action: String) async throws -> ActionResult {
        try await call("service.action", ["service": .string(service), "action": .string(action)])
    }
    public func logs(_ service: String, lines: Int = 200) async throws -> [LogLineView] {
        try await call("logs.tail", ["service": .string(service), "lines": .number(Double(lines))])
    }
    public func glances() async throws -> [Glance] { try await call("glances.list") }
    public func modelsStatus() async throws -> ModelsStatus { try await call("models.status") }

    // MARK: intents & search

    public func intents() async throws -> [IntentDef] { try await call("intents.list") }
    public func invoke(_ name: String, _ input: JSONValue = [:]) async throws -> JSONValue {
        try await call("intent.invoke", ["name": .string(name), "input": input])
    }
    public func search(_ query: String, limit: Int = 20) async throws -> [SearchHit] {
        try await call("search", ["query": .string(query), "limit": .number(Double(limit))])
    }
    public func capture(filename: String, data: Data, title: String? = nil, tags: [String] = []) async throws -> CaptureResult {
        var params: [String: JSONValue] = [
            "filename": .string(filename), "content_base64": .string(data.base64EncodedString()),
        ]
        if let title, !title.isEmpty { params["title"] = .string(title) }
        if !tags.isEmpty { params["tags"] = .array(tags.map { .string($0) }) }
        return try await call("capture", .object(params))
    }

    // MARK: config

    public func config() async throws -> OrbitConfig { try await call("config.get") }
    public func editConfig(_ edit: ConfigEdit) async throws { _ = try await call("config.edit", encoding: edit, as: JSONValue.self) }
    public func conflicts() async throws -> [Conflict] { try await call("config.conflicts") }
    public func resolve(path: [String], value: JSONValue) async throws {
        try await perform("config.resolve", ["path": .array(path.map { .string($0) }), "value": value])
    }
    public func history(limit: Int = 50) async throws -> [ChangeInfo] {
        try await call("config.history", ["limit": .number(Double(limit))])
    }
    public func sync() async throws -> ConfigSyncResult { try await call("config.sync") }

    // MARK: assistant

    /// `model`: "" = Auto, an id forces that model, nil keeps the conversation's choice.
    public func ask(_ text: String, conversationID: String? = nil, model: String? = nil) async throws -> Conversation {
        var p: [String: JSONValue] = ["text": .string(text)]
        if let conversationID { p["conversation_id"] = .string(conversationID) }
        if let model { p["model"] = .string(model) }
        return try await call("assistant.ask", .object(p))
    }
    public func conversation(_ id: String) async throws -> Conversation { try await call("assistant.get", ["id": .string(id)]) }
    public func conversations(limit: Int = 50) async throws -> [Conversation] {
        try await call("assistant.list", ["limit": .number(Double(limit))])
    }
    public func assistantModels() async throws -> AssistantModels { try await call("assistant.models") }
    /// Stop the running turn; what was streamed of the answer is kept.
    @discardableResult
    public func cancelConversation(_ id: String) async throws -> Conversation { try await call("assistant.cancel", ["id": .string(id)]) }
    public func deleteConversation(_ id: String) async throws {
        let _: JSONValue = try await call("assistant.delete", ["id": .string(id)])
    }

    // MARK: approvals

    public func approvals(state: ApprovalState? = nil) async throws -> [Approval] {
        var p: [String: JSONValue] = [:]
        if let state { p["state"] = .string(state.rawValue) }
        return try await call("approvals.list", .object(p))
    }
    public func decide(_ id: String, approve: Bool, remember: Bool = false) async throws -> Approval {
        try await call("approvals.decide", ["id": .string(id), "approve": .bool(approve), "remember": .bool(remember)])
    }

    // MARK: tasks

    public func tasks() async throws -> [TaskSpec] { try await call("tasks.list") }
    public func arm(_ id: String) async throws -> TaskSpec { try await call("tasks.arm", ["id": .string(id)]) }
    public func pause(_ id: String) async throws -> TaskSpec { try await call("tasks.pause", ["id": .string(id)]) }
    public func resume(_ id: String) async throws -> TaskSpec { try await call("tasks.resume", ["id": .string(id)]) }
    public func deleteTask(_ id: String) async throws { try await perform("tasks.delete", ["id": .string(id)]) }
    public func update(_ task: TaskSpec) async throws -> TaskSpec { try await call("tasks.update", encoding: task) }
    public func runs(_ id: String, limit: Int = 20) async throws -> [TaskRun] {
        try await call("tasks.runs", ["id": .string(id), "limit": .number(Double(limit))])
    }

    // MARK: audit & push

    public func audit(limit: Int = 100, beforeID: Int64? = nil) async throws -> [AuditEntry] {
        var p: [String: JSONValue] = ["limit": .number(Double(limit))]
        if let beforeID { p["before_id"] = .number(Double(beforeID)) }
        return try await call("audit.list", .object(p))
    }
    public func registerPush(token: Data, production: Bool) async throws {
        let hex = token.map { String(format: "%02x", $0) }.joined()
        try await perform("push.register", ["token": .string(hex), "env": .string(production ? "production" : "sandbox")])
    }

    // MARK: adapters

    public func paperlessSearch(_ query: String, limit: Int = 25) async throws -> PaperlessSearchResult {
        try await invoke("paperless.search", ["query": .string(query), "limit": .number(Double(limit))]).decode()
    }
    public func lmstudioModels() async throws -> [LMStudioModel] {
        let out = try await invoke("lmstudio.list_models")
        if let list = out["models"].arrayValue { return try JSONValue.array(list).decode() }
        return try out.decode()
    }

    // MARK: apps

    /// `apps.probe` of every online node (runtimes found, orbit-mail binary, jobs).
    public func apps() async throws -> [NodeApps] { try await call("apps.list") }
    /// Install Mail on `node`, optionally with a first account.
    public func installMail(node: String, account: MailAccountInput?) async throws -> AppJob {
        var p: [String: JSONValue] = ["app": "mail", "node": .string(node)]
        if let account { p["account"] = try JSONValue(encoding: account) }
        return try await call("apps.install", .object(p))
    }
    /// Install Local AI on `node` with `runtime`; empty models keep the configured ones.
    public func installLocalAI(node: String, runtime: LLMRuntime, quick: String = "", work: String = "") async throws -> AppJob {
        try await call("apps.install", ["app": "llm", "node": .string(node), "runtime": .string(runtime.rawValue),
                                        "models": ["quick": .string(quick), "work": .string(work)]])
    }
    /// Install Paperless-ngx (Docker) on `node` with an admin account.
    public func installPaperless(node: String, _ input: PaperlessInput) async throws -> AppJob {
        try await call("apps.install", ["app": "paperless", "node": .string(node), "paperless": try JSONValue(encoding: input)])
    }
    /// Install Zettelrobbe next to Paperless-ngx (connected to it and to Local AI).
    public func installZettelrobbe(node: String) async throws -> AppJob {
        try await call("apps.install", ["app": "zettelrobbe", "node": .string(node)])
    }
    /// Connect another mailbox to the installed Mail app.
    public func addMailAccount(_ account: MailAccountInput) async throws -> AppJob {
        try await call("apps.add_account", ["app": "mail", "account": try JSONValue(encoding: account)])
    }
    /// Downloaded and suggested models of the Local AI runtime (on its node, or `node`).
    public func localModels(node: String? = nil, runtime: LLMRuntime? = nil) async throws -> LocalModels {
        var p: [String: JSONValue] = ["app": "llm"]
        if let node { p["node"] = .string(node) }
        if let runtime { p["runtime"] = .string(runtime.rawValue) }
        return try await call("apps.models", .object(p))
    }
    /// Download (if needed) and switch the tier models.
    public func setModels(quick: String, work: String) async throws -> AppJob {
        try await call("apps.set_models", ["app": "llm", "quick": .string(quick), "work": .string(work)])
    }
    public func removeApp(_ app: AppID) async throws {
        try await perform("apps.remove", ["app": .string(app.rawValue)])
    }
    public func cancelJob(_ job: AppJob) async throws {
        try await perform("apps.cancel", ["node": .string(job.node), "job": .string(job.id)])
    }

    // MARK: ambient mode

    /// `ambient.feed` Rpc on the anchor.
    public func ambientFeed() async throws -> AmbientFeed { try await call("ambient.feed") }
    /// `nasa.today` intent.
    public func nasaToday() async throws -> NasaImage { try await invoke("nasa.today").decode() }
    /// `nasa.rotation {limit?}` intent, newest first.
    public func nasaRotation(limit: Int? = nil) async throws -> [NasaImage] {
        var p: [String: JSONValue] = [:]
        if let limit { p["limit"] = .number(Double(limit)) }
        let rotation: NasaRotation = try await invoke("nasa.rotation", .object(p)).decode()
        return rotation.images.filter { !$0.id.isEmpty }
    }
    /// `nasa.image {id, max_dim?}` intent (JPEG, downscaled on request).
    public func nasaImage(id: String, maxDim: Int? = nil) async throws -> NasaImageData {
        var p: [String: JSONValue] = ["id": .string(id)]
        if let maxDim { p["max_dim"] = .number(Double(maxDim)) }
        return try await invoke("nasa.image", .object(p)).decode()
    }

    // MARK: events

    /// Typed event stream; cancelling the consuming task unsubscribes.
    public func events(_ patterns: [String]) -> AsyncStream<OrbitEvent> {
        AsyncStream { continuation in
            let id = backend.subscribe(patterns) { json in
                if let ev = try? JSONCoding.decode(OrbitEvent.self, from: json) { continuation.yield(ev) }
            }
            let backend = self.backend
            continuation.onTermination = { _ in backend.unsubscribe(id) }
        }
    }
}
