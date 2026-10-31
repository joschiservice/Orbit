import Foundation
import Synchronization

/// A rich, self-running simulation of an Orbit so the app is demoable without the
/// Rust core: live metrics (`metrics.sample` every 2 s), service transitions, logs,
/// search, assistant conversations with steps/approvals/draft tasks, tasks, audit and
/// a config conflict. Thread-safe; all state lives behind a `Mutex`.
public final class MockBackend: OrbitBackend {
    private let world: Mutex<MockWorld>
    private let subs = Mutex<[UInt64: Subscription]>([:])
    private let nextSub = Atomic<UInt64>(1)
    private let ticker = Mutex<Task<Void, Never>?>(nil)
    /// Multiplier for simulated delays (tests use 0.05).
    public let speed: Double

    public let deviceId: String

    struct Subscription: Sendable {
        var patterns: [String]
        var handler: @Sendable (String) -> Void
    }

    public init(enrolled: Bool = true, tick: Bool = true, speed: Double = 1.0, deviceName: String? = nil) {
        let id = "cLiEnT0mOcK" + String(repeating: "x", count: 0) + "9sQ4uZ7aB2nV5kW8eR1tY3iO6pL0dF"
        self.deviceId = id
        self.speed = speed
        #if os(iOS)
        let name = deviceName ?? "Joschua's iPhone (app)"
        #else
        let name = deviceName ?? "Joschua's Mac (app)"
        #endif
        world = Mutex(MockWorld(enrolled: enrolled, clientID: id, clientName: name))
        if tick { startTicker() }
    }

    deinit {
        ticker.withLock { $0?.cancel() }
    }

    public var isEnrolled: Bool { world.withLock { $0.enrolled } }

    // MARK: OrbitBackend

    public func join(token: String, deviceName: String) async throws {
        let t = token.trimmingCharacters(in: .whitespacesAndNewlines)
        guard t.count >= 8 else { throw OrbitError(.invalidInput, "That doesn't look like a join token.") }
        try await sleep(0.9)
        mutate { w in
            w.enrolled = true
            w.clientName = deviceName
            w.config.devices[w.clientID]?.name = deviceName
            w.history.insert(ChangeInfo(hash: Self.hex(8), author: MockWorld.lumaID, authorName: "luma",
                                        tsMs: Clock.nowMs, message: "enroll \(deviceName) (client)"), at: 0)
            w.emit("config.changed", node: "luma", [:])
        }
    }

    public func call(_ method: String, _ paramsJSON: String) async throws -> String {
        let params = (try? JSONValue(parsing: paramsJSON.isEmpty ? "{}" : paramsJSON)) ?? [:]
        try await sleep(Double.random(in: 0.03...0.12))
        let result = try await handle(method, params)
        return result.compactString
    }

    public func subscribe(_ patterns: [String], _ onEvent: @escaping @Sendable (String) -> Void) -> UInt64 {
        let id = nextSub.add(1, ordering: .relaxed).oldValue
        subs.withLock { $0[id] = Subscription(patterns: patterns, handler: onEvent) }
        return id
    }

    public func unsubscribe(_ id: UInt64) {
        _ = subs.withLock { $0.removeValue(forKey: id) }
    }

    // MARK: plumbing

    @discardableResult
    func mutate<R: Sendable>(_ body: (inout MockWorld) throws -> R) rethrows -> R {
        let (result, events) = try world.withLock { w -> (R, [OrbitEvent]) in
            let r = try body(&w)
            let out = w.outbox
            w.outbox = []
            return (r, out)
        }
        dispatch(events)
        return result
    }

    private func dispatch(_ events: [OrbitEvent]) {
        guard !events.isEmpty else { return }
        let current = subs.withLock { Array($0.values) }
        for ev in events {
            guard let json = try? JSONCoding.string(ev) else { continue }
            for s in current where s.patterns.contains(where: { OrbitEvent.glob($0, ev.name) }) {
                s.handler(json)
            }
        }
    }

    private func sleep(_ seconds: Double) async throws {
        let s = seconds * speed
        if s > 0 { try await Task.sleep(nanoseconds: UInt64(s * 1_000_000_000)) }
    }

    func later(_ seconds: Double, _ body: @escaping @Sendable (inout MockWorld) -> Void) {
        let delay = UInt64(max(0, seconds * speed) * 1_000_000_000)
        Task { [weak self] in
            try? await Task.sleep(nanoseconds: delay)
            self?.mutate(body)
        }
    }

    static func hex(_ bytes: Int) -> String {
        (0..<bytes).map { _ in String(format: "%02x", UInt8.random(in: 0...255)) }.joined()
    }

    private func requireEnrolled(_ method: String) throws {
        let open: Set<String> = ["config.get", "enroll.join"]
        if !isEnrolled && !open.contains(method) {
            throw OrbitError(.unauthenticated, "This device is not enrolled yet. Paste a join token in Settings.")
        }
    }

    // MARK: ticker (metrics, logs, background activity)

    private func startTicker() {
        let task = Task.detached(priority: .utility) { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 2_000_000_000)
                guard let self else { return }
                self.mutate { $0.step() }
            }
        }
        ticker.withLock { $0 = task }
    }

    /// Advance the simulation one 2-second tick (also used by tests).
    public func advance() { mutate { $0.step() } }

    // MARK: method dispatch

    private func handle(_ method: String, _ p: JSONValue) async throws -> JSONValue {
        try requireEnrolled(method)
        switch method {
        case "nodes.list": return try mutate { try JSONValue(encoding: $0.nodeViews()) }
        case "services.list": return try mutate { try JSONValue(encoding: $0.serviceStates()) }
        case "node.info":
            return try mutate { w in
                let n = w.nodes[w.nodes.firstIndex { $0.anchor } ?? 0]
                return ["name": .string(n.name), "device_id": .string(n.deviceID), "anchor": .bool(n.anchor),
                        "addrs": try JSONValue(encoding: n.addrs), "os": .string(n.os), "arch": "x86_64",
                        "version": .string(n.version), "uptime_secs": .number(Double((Clock.nowMs - n.bootMs) / 1000))]
            }
        case "service.action":
            let name = p["service"].stringValue ?? "", action = p["action"].stringValue ?? ""
            return try JSONValue(encoding: try serviceAction(name, action, caller: "user:\(deviceId.prefix(8))"))
        case "logs.tail":
            let name = p["service"].stringValue ?? "", n = p["lines"].intValue ?? 200
            return try mutate { w in
                guard w.services.contains(where: { $0.spec.name == name }) else { throw OrbitError.notFound("service \(name)") }
                return try JSONValue(encoding: Array((w.logs[name] ?? []).suffix(n)))
            }
        case "glances.list": return try mutate { try JSONValue(encoding: $0.glances()) }
        case "intents.list": return try mutate { try JSONValue(encoding: $0.intents().filter { !$0.internal }) }
        case "intent.invoke":
            return try await invoke(p["name"].stringValue ?? "", p["input"], caller: "user:\(deviceId.prefix(8))")
        case "search":
            let q = p["query"].stringValue ?? "", limit = p["limit"].intValue ?? 20
            return try mutate { try JSONValue(encoding: $0.search(q, limit: limit)) }
        case "capture":
            return try capture(p)
        case "models.status":
            return mutate { w in
                let lm = w.services.first { $0.spec.name == "lmstudio" }
                let up = lm?.state == .running && (w.nodes.first { $0.name == "luma" }?.online ?? false)
                let workLoaded = w.models.first { $0.tier == .work }?.loaded ?? false
                return ["quick": ["available": .bool(up), "node": "luma", "model": .string(w.config.models.quick.model)],
                        "work": ["available": .bool(up && workLoaded), "node": "luma", "model": .string(w.config.models.work.model)]]
            }
        case "push.register":
            mutate { w in
                w.pushRegistered = true
                w.config.devices[w.clientID]?.pushToken = p["token"].stringValue ?? ""
                w.config.devices[w.clientID]?.pushEnv = p["env"].stringValue ?? "sandbox"
            }
            return [:]

        // config (local replica)
        case "config.get": return try mutate { try JSONValue(encoding: $0.config) }
        case "config.edit":
            let edit: ConfigEdit = try p.decode()
            try mutate { w in try w.apply(edit, author: w.clientID, authorName: w.clientName) }
            return [:]
        case "config.conflicts": return try mutate { try JSONValue(encoding: $0.conflicts) }
        case "config.resolve":
            let path: [String] = try p["path"].decode()
            let value = p["value"]
            try mutate { w in
                try w.apply(ConfigEdit(ops: [.set(path: path, value: value)], message: "resolve \(path.joined(separator: "."))"),
                            author: w.clientID, authorName: w.clientName)
                w.conflicts.removeAll { $0.path == path }
            }
            return [:]
        case "config.history":
            let limit = p["limit"].intValue ?? 50
            return try mutate { try JSONValue(encoding: Array($0.history.prefix(limit))) }
        case "config.sync":
            return ["pulled": .number(Double(Int.random(in: 0...3))), "pushed": 0]

        // enrollment
        case "enroll.create_token":
            let name = p["name"].stringValue ?? "device"
            return ["token": .string("orbit1-\(name.lowercased().replacingOccurrences(of: " ", with: "-"))-\(Self.hex(12))"),
                    "expires_ms": .number(Double(Clock.nowMs + 15 * 60_000)), "owner_key": .string(MockWorld.lumaID)]
        case "enroll.revoke":
            let id = p["device_id"].stringValue ?? ""
            try mutate { w in
                guard w.config.devices[id] != nil else { throw OrbitError.notFound("device \(id)") }
                guard id != w.clientID else { throw OrbitError(.invalidInput, "You can't revoke the device you're using.") }
                w.config.devices[id]?.revoked = true
                w.config.devices[id]?.revocationSig = "sig"
                w.history.insert(ChangeInfo(hash: Self.hex(8), author: MockWorld.lumaID, authorName: "luma", tsMs: Clock.nowMs,
                                            message: "revoke \(w.config.devices[id]?.name ?? id)"), at: 0)
                w.emit("config.changed", node: "luma", [:])
            }
            return [:]

        // assistant
        case "assistant.ask":
            return try JSONValue(encoding: ask(p["text"].stringValue ?? "", conversationID: p["conversation_id"].stringValue,
                                               model: p["model"].stringValue))
        case "assistant.models":
            return try mutate { w in
                let auto = AssistantModels.Auto(quick: w.models.first { $0.tier == .quick }?.key ?? "",
                                                work: w.models.first { $0.tier == .work }?.key ?? "")
                let models = w.models.filter { !$0.type.contains("embed") }
                    .map { AssistantModels.Model(id: $0.key, title: $0.displayName, loaded: $0.loaded, sizeBytes: $0.sizeBytes) }
                return try JSONValue(encoding: AssistantModels(auto: auto, models: models))
            }
        case "assistant.get":
            let id = p["id"].stringValue ?? ""
            return try mutate { w in
                guard let c = w.conversations.first(where: { $0.id == id }) else { throw OrbitError.notFound("conversation \(id)") }
                return try JSONValue(encoding: c)
            }
        case "assistant.cancel":
            let id = p["id"].stringValue ?? ""
            return try mutate { w in
                guard let i = w.conversations.firstIndex(where: { $0.id == id }) else { throw OrbitError.notFound("conversation \(id)") }
                if w.conversations[i].status != "done" && w.conversations[i].status != "error" {
                    w.stoppedTurns.insert(id)
                    if let partial = w.liveText.removeValue(forKey: id), !partial.isEmpty {
                        w.conversations[i].messages.append(ChatItem(role: "assistant", text: partial, tier: .quick))
                    }
                    w.conversations[i].messages.append(ChatItem(role: "note", text: "Stopped"))
                    w.conversations[i].status = "done"
                    w.conversations[i].pendingApprovals = []
                    w.conversations[i].updatedMs = Clock.nowMs
                    w.emit("assistant.updated", node: "vps", ["conversation_id": .string(id), "status": "done"])
                }
                return try JSONValue(encoding: w.conversations[i])
            }
        case "assistant.delete":
            let id = p["id"].stringValue ?? ""
            return mutate { w in
                let had = w.conversations.contains { $0.id == id }
                w.conversations.removeAll { $0.id == id }
                w.stoppedTurns.insert(id)
                if had { w.emit("assistant.deleted", node: "vps", ["conversation_id": .string(id)]) }
                return ["deleted": .bool(had)]
            }
        case "assistant.list":
            let limit = p["limit"].intValue ?? 50
            return try mutate { w in
                try JSONValue(encoding: Array(w.conversations.sorted { $0.updatedMs > $1.updatedMs }.prefix(limit)))
            }

        // approvals
        case "approvals.list":
            let state = p["state"].stringValue.flatMap(ApprovalState.init(rawValue:))
            return try mutate { w in
                try JSONValue(encoding: w.approvals.filter { state == nil || $0.state == state }.sorted { $0.createdMs > $1.createdMs })
            }
        case "approvals.decide":
            return try JSONValue(encoding: try decide(p["id"].stringValue ?? "", approve: p["approve"].boolValue ?? false,
                                                      remember: p["remember"].boolValue ?? false))

        // tasks
        case "tasks.list":
            return try mutate { try JSONValue(encoding: $0.tasks.values.sorted { $0.createdMs > $1.createdMs }) }
        case "tasks.arm", "tasks.pause", "tasks.resume":
            let id = p["id"].stringValue ?? ""
            let state: TaskState = method == "tasks.pause" ? .paused : .armed
            return try mutate { w in
                guard var t = w.tasks[id] else { throw OrbitError.notFound("task \(id)") }
                t.state = state
                w.tasks[id] = t
                w.config.tasks[id] = t
                for i in w.conversations.indices where w.conversations[i].draftTask?.id == id {
                    w.conversations[i].draftTask?.state = state
                }
                w.history.insert(ChangeInfo(hash: Self.hex(8), author: w.clientID, authorName: w.clientName, tsMs: Clock.nowMs,
                                            message: "\(method.dropFirst(6)) task “\(t.title)”"), at: 0)
                w.emit("config.changed", node: "vps", [:])
                return try JSONValue(encoding: t)
            }
        case "tasks.delete":
            let id = p["id"].stringValue ?? ""
            mutate { w in
                let title = w.tasks.removeValue(forKey: id)?.title ?? id
                w.config.tasks.removeValue(forKey: id)
                for i in w.conversations.indices where w.conversations[i].draftTask?.id == id {
                    w.conversations[i].draftTask = nil
                }
                w.history.insert(ChangeInfo(hash: Self.hex(8), author: w.clientID, authorName: w.clientName, tsMs: Clock.nowMs,
                                            message: "delete task “\(title)”"), at: 0)
                w.emit("config.changed", node: "vps", [:])
            }
            return [:]
        case "tasks.update":
            let t: TaskSpec = try p.decode()
            return try mutate { w in
                guard w.tasks[t.id] != nil else { throw OrbitError.notFound("task \(t.id)") }
                var t = t
                t.explanation = MockWorld.explain(t)
                w.tasks[t.id] = t
                w.config.tasks[t.id] = t
                w.emit("config.changed", node: "vps", [:])
                return try JSONValue(encoding: t)
            }
        case "tasks.runs":
            let id = p["id"].stringValue ?? "", limit = p["limit"].intValue ?? 20
            return try mutate { w in try JSONValue(encoding: Array((w.runs[id] ?? []).sorted { $0.tsMs > $1.tsMs }.prefix(limit))) }

        // ambient mode (anchor Rpc)
        case _ where method.hasPrefix("apps."):
            return try handleApps(method, p)
        case "ambient.feed":
            return try mutate { try JSONValue(encoding: $0.ambientFeed()) }

        case "audit.list":
            let limit = p["limit"].intValue ?? 100
            let before = p["before_id"].doubleValue.map { Int64($0) }
            return try mutate { w in
                try JSONValue(encoding: Array(w.audit.filter { before == nil || $0.id < before! }.sorted { $0.id > $1.id }.prefix(limit)))
            }

        default:
            throw OrbitError(.notFound, "unknown method \(method)")
        }
    }

    // MARK: services

    private func serviceAction(_ name: String, _ action: String, caller: String) throws -> ActionResult {
        let gen: Int = try mutate { w in
            guard let i = w.services.firstIndex(where: { $0.spec.name == name }) else { throw OrbitError.notFound("service \(name)") }
            let s = w.services[i]
            w.recordAudit(caller: caller, intent: "orbit.service.\(action)", permission: .write, input: ["service": .string(name)],
                          outcome: "ok", detail: "", node: s.spec.node)
            w.services[i].generation += 1
            switch action {
            case "start", "restart", "update":
                w.services[i].state = .starting
                w.services[i].detail = action == "update" ? "pulling latest image…" : (action == "restart" ? "restarting…" : "starting…")
                w.services[i].spec.desired = .running
                w.config.services[name]?.desired = .running
                w.log(name, "system", "orbit: \(action) requested by \(caller)")
                if action == "update" { w.log(name, "stdout", "Pulling \(name)… downloading layers (3/7)") }
            case "stop":
                w.services[i].detail = "stopping…"
                w.services[i].spec.desired = .stopped
                w.config.services[name]?.desired = .stopped
                w.log(name, "system", "orbit: stop requested by \(caller)")
            default:
                throw OrbitError.invalid("unknown action \(action)")
            }
            w.emitState(i)
            return w.services[i].generation
        }
        let delay = action == "update" ? 3.5 : (action == "stop" ? 1.2 : 2.0)
        later(delay) { w in
            guard let i = w.services.firstIndex(where: { $0.spec.name == name }), w.services[i].generation == gen else { return }
            if action == "stop" {
                w.services[i].state = .stopped
                w.services[i].detail = "stopped"
                w.services[i].cpu = 0; w.services[i].mem = 0; w.services[i].rx = 0; w.services[i].tx = 0
                w.log(name, "system", "orbit: \(name) stopped")
            } else if name == "restic-backup" && action != "update" {
                w.services[i].state = .failed
                w.services[i].detail = "exit code 1: repository is already locked"
                w.services[i].health = "failed"
                w.log(name, "stderr", "Fatal: unable to create lock in backend: repository is already locked by PID 4123")
            } else {
                w.services[i].state = .running
                w.services[i].detail = action == "update" ? "updated · running latest" : "running"
                w.services[i].health = "ok"
                w.services[i].cpu = w.services[i].cpuBase
                w.services[i].mem = max(w.services[i].mem, 120_000_000)
                w.log(name, "system", "orbit: \(name) is running")
            }
            w.services[i].since = Clock.nowMs / 1000
            w.emitState(i)
        }
        return ActionResult(ok: true, message: "\(action) \(name) requested")
    }

    // MARK: intents

    private func invoke(_ name: String, _ input: JSONValue, caller: String) async throws -> JSONValue {
        switch name {
        case "orbit.services.list": return try mutate { try JSONValue(encoding: $0.serviceStates()) }
        case "orbit.service.start", "orbit.service.stop", "orbit.service.restart", "orbit.service.update":
            let r = try serviceAction(input["service"].stringValue ?? "", String(name.dropFirst("orbit.service.".count)), caller: caller)
            return ["ok": .bool(r.ok), "message": .string(r.message)]
        case "orbit.logs.tail":
            return try await handle("logs.tail", input)
        case "orbit.metrics.node":
            return try mutate { try JSONValue(encoding: $0.nodeViews().compactMap(\.metrics)) }
        case "orbit.notify":
            return ["delivered": 2, "failed": 0, "errors": []]
        case "mail.accounts":
            return mutate { w in .object(["accounts": .array(w.mailAccounts)]) }
        case "paperless.search":
            let q = input["query"].stringValue ?? "", limit = input["limit"].intValue ?? 10
            return try mutate { w in
                let docs = w.matchDocuments(q).prefix(limit)
                return try JSONValue(encoding: PaperlessSearchResult(count: docs.count, documents: Array(docs)))
            }
        case "paperless.get_document":
            let id = Int64(input["id"].intValue ?? 0)
            return try mutate { w in
                guard let d = w.documents.first(where: { $0.id == id }) else { throw OrbitError.notFound("document \(id)") }
                return ["id": .number(Double(d.id)), "title": .string(d.title), "content": .string(d.snippet + "\n\n(OCR text…)"),
                        "url": .string(d.url), "created": .string(d.created), "correspondent": .string(d.correspondent),
                        "tags": try JSONValue(encoding: d.tags)]
            }
        case "paperless.list_tags":
            return mutate { w in .array(Array(Set(w.documents.flatMap(\.tags))).sorted().map { .string($0) }) }
        case "paperless.tag_document":
            let id = Int64(input["id"].intValue ?? 0)
            let tags: [String] = (try? input["tags"].decode()) ?? []
            mutate { w in
                if let i = w.documents.firstIndex(where: { $0.id == id }) {
                    w.documents[i].tags = Array(Set(w.documents[i].tags + tags)).sorted()
                }
                w.recordAudit(caller: caller, intent: name, permission: .write, input: input, outcome: "ok", detail: "", node: "vps")
            }
            return ["ok": true]
        case "paperless.upload":
            return try capture(input)
        case "paperless.delete_document":
            let id = Int64(input["id"].intValue ?? 0)
            mutate { w in
                w.documents.removeAll { $0.id == id }
                w.recordAudit(caller: caller, intent: name, permission: .destructive, input: input, outcome: "ok", detail: "", node: "vps")
            }
            return ["ok": true]
        case "lmstudio.status":
            return mutate { w in
                ["running": .bool(w.services.first { $0.spec.name == "lmstudio" }?.state == .running),
                 "loaded": .array(w.models.filter(\.loaded).map { .string($0.key) })]
            }
        case "lmstudio.list_models":
            return try mutate { w in ["models": try JSONValue(encoding: w.models)] }
        case "lmstudio.load_model", "lmstudio.unload_model":
            let key = input["model"].stringValue ?? ""
            let load = name == "lmstudio.load_model"
            try mutate { w in
                guard w.models.contains(where: { $0.key == key }) else { throw OrbitError.notFound("model \(key)") }
                w.log("lmstudio", "stdout", load ? "[INFO] Loading model \(key)…" : "[INFO] Unloading model \(key)")
                w.recordAudit(caller: caller, intent: name, permission: .write, input: input, outcome: "ok", detail: "", node: "luma")
            }
            try await sleep(load ? 1.6 : 0.4)
            mutate { w in
                if let i = w.models.firstIndex(where: { $0.key == key }) { w.models[i].loaded = load }
                if load { w.log("lmstudio", "stdout", "[INFO] Model \(key) loaded (ctx 32768, gpu offload max)") }
                w.emit("lmstudio.model_changed", node: "luma", ["model": .string(key), "loaded": .bool(load)])
            }
            return ["ok": true, "model": .string(key), "loaded": .bool(load)]
        case let n where n.hasPrefix("nasa."):
            return try mutate { try $0.nasa(n, input) }
        case "web.fetch":
            let url = input["url"].stringValue ?? ""
            return ["url": .string(url), "status": 200, "title": "Status", "text": "All systems operational.",
                    "region_text": "", "hash": .string(Self.hex(8)), "fetched_ms": .number(Double(Clock.nowMs)), "cached": false]
        default:
            throw OrbitError(.notFound, "no node serves intent \(name)")
        }
    }

    // MARK: capture

    private func capture(_ p: JSONValue) throws -> JSONValue {
        let filename = p["filename"].stringValue ?? "upload.pdf"
        guard let b64 = p["content_base64"].stringValue, let data = Data(base64Encoded: b64) else {
            throw OrbitError.invalid("content_base64 is missing or invalid")
        }
        let title = p["title"].stringValue ?? (filename as NSString).deletingPathExtension
        let tags: [String] = (try? p["tags"].decode()) ?? []
        let taskID = UUID().uuidString.lowercased()
        mutate { w in
            if let i = w.nodes.firstIndex(where: { $0.name == "vps" }) { w.nodes[i].rx += Double(data.count) * 4 }
            w.log("paperless", "stdout", "[webserver] \"POST /api/documents/post_document/ HTTP/1.1\" 200 37 (\(filename), \(data.count) bytes)")
            w.recordAudit(caller: "user:\(w.clientID.prefix(8))", intent: "paperless.upload", permission: .write,
                          input: ["filename": .string(filename), "title": .string(title)], outcome: "ok", detail: "task \(taskID.prefix(8))", node: "vps")
        }
        later(1.0) { w in w.log("paperless", "stdout", "[consumer] Consuming \(filename)") }
        later(3.0) { w in
            let id = w.nextDocID
            w.nextDocID += 1
            w.inbox += 1
            let doc = PaperlessDocument(id: id, title: title, created: String(ISO8601DateFormatter().string(from: Date()).prefix(10)),
                                        correspondent: "", tags: tags + ["inbox"], snippet: "Captured from \(w.clientName)",
                                        url: "http://100.88.3.17:8000/documents/\(id)/details")
            w.documents.insert(doc, at: 0)
            w.log("paperless", "stdout", "[celery] Task documents.tasks.consume_file succeeded: document \(id)")
            w.emit("paperless.document_added", node: "vps",
                   ["id": .number(Double(id)), "title": .string(title), "url": .string(doc.url), "created": .string(doc.created),
                    "correspondent": "", "tags": (try? JSONValue(encoding: doc.tags)) ?? [], "content_excerpt": ""])
        }
        return ["task_id": .string(taskID)]
    }

    // MARK: approvals

    private func decide(_ id: String, approve: Bool, remember: Bool) throws -> Approval {
        let (approval, convID): (Approval, String) = try mutate { w in
            guard let i = w.approvals.firstIndex(where: { $0.id == id }) else { throw OrbitError.notFound("approval \(id)") }
            guard w.approvals[i].state == .pending else { throw OrbitError(.conflict, "approval already decided") }
            w.approvals[i].state = approve ? .approved : .denied
            w.approvals[i].decidedMs = Clock.nowMs
            let a = w.approvals[i]
            if approve && remember && a.permission == .write {
                let g = Grant(id: "g-\(Self.hex(3))", intent: a.intent, taskID: a.taskID, permission: .write, createdMs: Clock.nowMs)
                w.config.grants[g.id] = g
                w.history.insert(ChangeInfo(hash: Self.hex(8), author: w.clientID, authorName: w.clientName, tsMs: Clock.nowMs,
                                            message: "grant \(a.intent)\(a.taskID.isEmpty ? "" : " for task \(a.taskID)")"), at: 0)
            }
            w.recordAudit(caller: a.caller, intent: a.intent, permission: a.permission, input: a.input,
                          outcome: approve ? "ok" : "denied", detail: "approval \(a.id) \(approve ? "approved" : "denied")",
                          approvalID: a.id, node: a.intent.hasPrefix("lmstudio") ? "luma" : "vps")
            if let ci = w.conversations.firstIndex(where: { $0.id == a.conversationID }) {
                w.conversations[ci].pendingApprovals.removeAll { $0 == id }
                w.conversations[ci].status = "thinking"
                w.conversations[ci].updatedMs = Clock.nowMs
                w.emit("assistant.updated", node: "vps", ["conversation_id": .string(a.conversationID), "status": "thinking"])
            }
            if !a.taskID.isEmpty {
                w.runs[a.taskID, default: []].insert(TaskRun(taskID: a.taskID, tsMs: Clock.nowMs, outcome: approve ? "matched" : "no_match",
                                                             detail: approve ? "approved: \(a.summary)" : "denied: \(a.summary)"), at: 0)
            }
            return (a, a.conversationID)
        }
        if approve, approval.intent.hasPrefix("orbit.service.") {
            _ = try? serviceAction(approval.input["service"].stringValue ?? "", String(approval.intent.dropFirst("orbit.service.".count)),
                                   caller: approval.caller)
        }
        if !convID.isEmpty {
            later(1.2) { w in
                guard let ci = w.conversations.firstIndex(where: { $0.id == convID }) else { return }
                if approve {
                    w.conversations[ci].messages.append(ChatItem(role: "step", text: "Ran \(approval.intent)", intent: approval.intent,
                                                                 input: approval.input, output: ["ok": true], tier: .quick))
                    w.conversations[ci].messages.append(ChatItem(role: "assistant", text: "Done — \(approval.summary.prefix(1).lowercased() + approval.summary.dropFirst()).", tier: .quick))
                } else {
                    w.conversations[ci].messages.append(ChatItem(role: "assistant", text: "Okay, I left it alone. Nothing was changed.", tier: .quick))
                }
                w.conversations[ci].status = "done"
                w.conversations[ci].updatedMs = Clock.nowMs
                w.emit("assistant.updated", node: "vps", ["conversation_id": .string(convID), "status": "done"])
            }
        }
        return approval
    }

    // MARK: assistant

    private func ask(_ text: String, conversationID: String?, model: String? = nil) throws -> Conversation {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { throw OrbitError.invalid("empty request") }
        let conv: Conversation = mutate { w in
            let now = Clock.nowMs
            if let id = conversationID, let i = w.conversations.firstIndex(where: { $0.id == id }) {
                w.stoppedTurns.remove(id)
                if let model { w.conversations[i].model = model }
                w.conversations[i].messages.append(ChatItem(role: "user", text: text, tsMs: now))
                w.conversations[i].status = "thinking"
                w.conversations[i].updatedMs = now
                w.emit("assistant.updated", node: "vps", ["conversation_id": .string(id), "status": "thinking"])
                return w.conversations[i]
            }
            let c = Conversation(id: "conv-\(Self.hex(4))", createdMs: now, updatedMs: now, status: "thinking",
                                 messages: [ChatItem(role: "user", text: text, tsMs: now)], model: model ?? "")
            w.conversations.insert(c, at: 0)
            w.emit("assistant.updated", node: "vps", ["conversation_id": .string(c.id), "status": "thinking"])
            return c
        }
        script(for: text, conv: conv.id)
        return conv
    }

    private func script(for text: String, conv id: String) {
        let lower = text.lowercased()
        let update: @Sendable (inout MockWorld, (inout Conversation) -> Void) -> Void = { w, body in
            guard !w.stoppedTurns.contains(id), let i = w.conversations.firstIndex(where: { $0.id == id }) else { return }
            body(&w.conversations[i])
            w.conversations[i].updatedMs = Clock.nowMs
            w.emit("assistant.updated", node: "vps", ["conversation_id": .string(id), "status": .string(w.conversations[i].status)])
        }

        let standing = ["tell me when", "notify me", "let me know", "remind me", "alert me", "watch ", "sag mir", "whenever"]
        if standing.contains(where: { lower.contains($0) }) {
            later(0.9) { w in update(&w) { c in
                c.messages.append(ChatItem(role: "step", text: "Compiling a standing task", intent: "llm.chat",
                                           input: ["tier": "work", "json_schema": "TaskSpec"], output: ["ok": true], tier: .work))
            } }
            later(2.4) { w in
                let task = MockWorld.draftTask(for: text, by: w.clientID)
                w.tasks[task.id] = task
                w.config.tasks[task.id] = task
                update(&w) { c in
                    c.draftTask = task
                    c.messages.append(ChatItem(role: "assistant",
                                               text: "I can keep an eye on that for you. Here's the standing task I'd set up — it runs on vps without the model, except for the final yes/no check. Arm it when it looks right.",
                                               tier: .work))
                    c.status = "done"
                }
            }
            return
        }

        let services = mutate { w in w.services.map(\.spec.name) }
        let verbs = [("restart", "orbit.service.restart"), ("stop", "orbit.service.stop"), ("start", "orbit.service.start"),
                     ("update", "orbit.service.update")]
        if let (verb, intent) = verbs.first(where: { lower.contains($0.0) }),
           let service = services.first(where: { lower.contains($0) || lower.contains($0.replacingOccurrences(of: "-", with: " ")) }) {
            later(0.8) { w in
                let count = w.services.count
                update(&w) { c in
                    c.messages.append(ChatItem(role: "step", text: "Checked \(service) status", intent: "orbit.services.list",
                                               input: [:], output: ["count": .number(Double(count))], tier: .quick))
                }
            }
            later(1.6) { w in
                let apr = Approval(id: "apr-\(Self.hex(2))", intent: intent, input: ["service": .string(service)], permission: .write,
                                   summary: "\(verb.capitalized) \(service) on \(w.services.first { $0.spec.name == service }?.spec.node ?? "?")",
                                   caller: "assistant:\(id)", conversationID: id)
                w.approvals.insert(apr, at: 0)
                w.recordAudit(caller: apr.caller, intent: intent, permission: .write, input: apr.input, outcome: "pending_approval",
                              detail: "approval \(apr.id)", approvalID: apr.id, node: "vps")
                w.emit("approvals.created", node: "vps", (try? JSONValue(encoding: apr)) ?? [:])
                update(&w) { c in
                    c.messages.append(ChatItem(role: "assistant", text: "I need your OK to \(verb) **\(service)** — that's a write action.",
                                               tier: .quick))
                    c.pendingApprovals.append(apr.id)
                    c.status = "waiting_approval"
                }
            }
            return
        }

        if lower.contains("delete") || lower.contains("lösch") {
            later(1.0) { w in
                let doc = w.matchDocuments(lower).first ?? w.documents.last!
                w.conversations.firstIndex(where: { $0.id == id }).map { i in
                    w.conversations[i].messages.append(ChatItem(role: "step", text: "Found “\(doc.title)”", intent: "paperless.search",
                                                                input: ["query": .string(text)], output: ["count": 1], tier: .quick))
                }
                let apr = Approval(id: "apr-\(Self.hex(2))", intent: "paperless.delete_document", input: ["id": .number(Double(doc.id))],
                                   permission: .destructive, summary: "Delete document “\(doc.title)”", caller: "assistant:\(id)",
                                   conversationID: id)
                w.approvals.insert(apr, at: 0)
                w.emit("approvals.created", node: "vps", (try? JSONValue(encoding: apr)) ?? [:])
                update(&w) { c in
                    c.messages.append(ChatItem(role: "assistant", text: "Deleting can't be undone, so I need you to approve it.", tier: .quick))
                    c.pendingApprovals.append(apr.id)
                    c.status = "waiting_approval"
                }
            }
            return
        }

        let needsWork = ["summar", "explain", "compare", "zusammenfass", "analy"].contains { lower.contains($0) }
        let tier: Tier = needsWork ? .work : .quick
        let progress: @Sendable (inout MockWorld, AssistantProgress) -> Void = { w, p in
            guard !w.stoppedTurns.contains(id) else { return }
            if !p.text.isEmpty { w.liveText[id] = p.text }
            w.emit("assistant.progress", node: "vps", (try? JSONValue(encoding: p)) ?? [:])
        }
        let query = MockWorld.keywords(lower).joined(separator: " ")
        // Decide the answer now; it is streamed below.
        let (docs, body): ([PaperlessDocument], String) = mutate { w in
            let docs = Array(w.matchDocuments(lower).prefix(3))
            guard let d = docs.first else {
                return (docs, "I couldn't find anything about that in paperless. Want me to set up a task that tells you when a matching document arrives?")
            }
            let body = needsWork
                ? "Here's the gist of **\(d.title)** (\(d.correspondent), \(d.created)): \(d.snippet). \(docs.count > 1 ? "I also found \(docs.count - 1) related document\(docs.count > 2 ? "s" : "")." : "")"
                : "The best match is **\(d.title)** from \(d.correspondent) (\(d.created)): \(d.snippet)."
            return (docs, body)
        }
        let forced = mutate { w in w.conversations.first { $0.id == id }?.model ?? "" }
        let model = !forced.isEmpty ? forced : needsWork ? "qwen/qwen3.8-27b" : "google/gemma-4-26b-a4b"
        var t = 0.2
        later(t) { w in progress(&w, AssistantProgress(conversationID: id, stage: "starting", label: "Understanding your request", tier: .quick)) }
        t += 0.6
        later(t) { w in progress(&w, AssistantProgress(conversationID: id, stage: "calling", label: "Searching paperless for “\(query)”",
                                                       intent: "paperless.search")) }
        t += 0.8
        later(t) { w in
            update(&w) { c in
                c.messages.append(ChatItem(role: "step", text: "Searched paperless for “\(query)”", intent: "paperless.search",
                                           input: ["query": .string(query), "limit": 5], output: ["count": .number(Double(docs.count))],
                                           tier: .quick))
            }
        }
        if needsWork {
            for step in 0...8 {
                later(t + Double(step) * 0.3) { w in
                    if step == 8, let i = w.models.firstIndex(where: { $0.tier == .work }) { w.models[i].loaded = true }
                    progress(&w, AssistantProgress(conversationID: id, stage: "loading", label: "Loading \(shortModelName(model))", model: model,
                                                   tier: .work, progress: Double(step) / 8))
                }
            }
            t += 2.7
        }
        later(t) { w in progress(&w, AssistantProgress(conversationID: id, stage: "reading", label: "Reading the prompt", model: model, tier: tier)) }
        t += 0.5
        let thoughts = ["The user wants", "The user wants a short answer from their documents.",
                        "The user wants a short answer from their documents. The search found \(docs.count) match\(docs.count == 1 ? "" : "es"); the first one fits best."]
        for (i, r) in thoughts.enumerated() {
            later(t + Double(i) * 0.35) { w in
                progress(&w, AssistantProgress(conversationID: id, stage: "thinking", label: "Thinking", model: model, tier: tier, reasoning: r))
            }
        }
        t += Double(thoughts.count) * 0.35
        let words = body.split(separator: " ", omittingEmptySubsequences: false)
        let chunks = stride(from: 3, through: words.count + 2, by: 3).map { min($0, words.count) }
        for (i, n) in chunks.enumerated() {
            later(t + Double(i) * 0.12) { w in
                progress(&w, AssistantProgress(conversationID: id, stage: "writing", label: "Writing", model: model, tier: tier,
                                               text: words.prefix(n).joined(separator: " ")))
            }
        }
        t += Double(chunks.count) * 0.12 + 0.1
        later(t) { w in
            w.liveText[id] = nil
            update(&w) { c in
                c.messages.append(ChatItem(role: "assistant", text: body, links: docs.map { SourceLink(title: $0.title, url: $0.url) },
                                           tier: tier, model: model))
                c.status = "done"
            }
        }
    }
}
