import Foundation

extension MockWorld {
    // MARK: events

    mutating func emit(_ name: String, node: String, _ payload: JSONValue) {
        outbox.append(OrbitEvent(name: name, node: node, payload: payload))
    }

    mutating func emitState(_ i: Int) {
        let s = serviceState(services[i])
        emit("orbit.service.state_changed", node: s.node, (try? JSONValue(encoding: s)) ?? [:])
    }

    mutating func log(_ service: String, _ stream: String, _ line: String) {
        var l = logs[service] ?? []
        l.append(LogLineView(service: service, tsMs: Clock.nowMs, stream: stream, line: line))
        if l.count > 600 { l.removeFirst(l.count - 600) }
        logs[service] = l
    }

    mutating func recordAudit(caller: String, intent: String, permission: Permission, input: JSONValue, outcome: String,
                              detail: String, approvalID: String = "", node: String) {
        nextAuditID += 1
        audit.insert(AuditEntry(id: nextAuditID, tsMs: Clock.nowMs, caller: caller, intent: intent, permission: permission,
                                input: input, outcome: outcome, detail: detail, approvalID: approvalID, node: node), at: 0)
    }

    // MARK: simulation tick (every 2 s)

    mutating func step() {
        tick += 1
        let now = Clock.nowMs
        for i in services.indices where services[i].state == .running {
            var s = services[i]
            let burst = Double.random(in: 0...1) < 0.08 ? Double.random(in: 2...6) : 1
            s.cpu = max(0.1, s.cpuBase * burst * Double.random(in: 0.7...1.3))
            s.mem = max(10_000_000, s.mem * Double.random(in: 0.995...1.006))
            s.rx = max(0, (s.rx * 0.7) + Double.random(in: 0...1) * 0.3 * (s.spec.name == "caddy" ? 260_000 : 80_000))
            s.tx = max(0, (s.tx * 0.7) + Double.random(in: 0...1) * 0.3 * (s.spec.name == "paperless" ? 220_000 : 70_000))
            services[i] = s
            if Double.random(in: 0...1) < 0.35 {
                log(s.spec.name, Double.random(in: 0...1) < 0.06 ? "stderr" : "stdout",
                    MockWorld.logLine(for: s.spec.name, state: s.state, seed: tick &* 31 &+ i))
            }
        }
        for i in nodes.indices where nodes[i].online {
            var n = nodes[i]
            let svcCPU = services.filter { $0.spec.node == n.name && $0.state == .running }.reduce(0) { $0 + $1.cpu }
            n.cpu = min(99, max(1, n.cpuBase * Double.random(in: 0.75...1.25) + svcCPU * 0.6))
            let target = Double(n.memTotal) * (n.name == "luma" ? 0.62 : 0.42)
            n.memUsed = n.memUsed + (target - n.memUsed) * 0.05 + Double(n.memTotal) * Double.random(in: -0.004...0.004)
            n.rx = max(2_000, n.rx * 0.6 + n.rxBase * Double.random(in: 0.2...0.8) * (Double.random(in: 0...1) < 0.1 ? 5 : 1))
            n.tx = max(2_000, n.tx * 0.6 + n.txBase * Double.random(in: 0.2...0.8) * (Double.random(in: 0...1) < 0.1 ? 4 : 1))
            n.load1 = max(0.05, n.load1 * 0.8 + n.cpu / 100 * (n.name == "luma" ? 12 : 2) * 0.2)
            n.latencyMs = max(0.8, n.latencyMs * 0.8 + (n.name == "luma" ? 3.0 : 24.0) * Double.random(in: 0.15...0.3))
            nodes[i] = n
            if let m = metrics(n) { emit("metrics.sample", node: n.name, (try? JSONValue(encoding: m)) ?? [:]) }
        }
        // Background task activity.
        if tick % 23 == 0, tasks["watch-hetzner"]?.state == .armed {
            let run = TaskRun(taskID: "watch-hetzner", tsMs: now, outcome: "no_match", detail: "hash unchanged (\(MockBackend.hex(2))…)")
            runs["watch-hetzner", default: []].insert(run, at: 0)
            recordAudit(caller: "task:watch-hetzner", intent: "web.fetch", permission: .read,
                        input: ["url": "https://status.hetzner.com"], outcome: "ok", detail: "200 · cached", node: "vps")
            emit("tasks.run", node: "vps", (try? JSONValue(encoding: run)) ?? [:])
        }
        for (id, t) in tasks where t.state == .armed && t.createdMs > now - 3_600_000 && tick % 11 == 0 {
            let run = TaskRun(taskID: id, tsMs: now, outcome: "no_match", detail: "condition not met yet")
            runs[id, default: []].insert(run, at: 0)
            emit("tasks.run", node: "vps", (try? JSONValue(encoding: run)) ?? [:])
        }
    }

    // MARK: views

    func metrics(_ n: NodeSim) -> MetricsView? {
        guard n.online else { return nil }
        let svcs = services.filter { $0.spec.node == n.name }.map {
            ServiceMetricsView(name: $0.spec.name, cpuPct: $0.state == .running ? $0.cpu : 0,
                               memBytes: $0.state == .running ? UInt64($0.mem) : 0, netRxBps: $0.rx, netTxBps: $0.tx)
        }
        return MetricsView(node: n.name, tsMs: Clock.nowMs, cpuPct: n.cpu, memUsed: UInt64(max(0, n.memUsed)),
                           memTotal: n.memTotal, load1: n.load1, diskUsed: n.diskUsed, diskTotal: n.diskTotal,
                           netRxBps: n.rx, netTxBps: n.tx, uptimeSecs: UInt64((Clock.nowMs - n.bootMs) / 1000), services: svcs)
    }

    func nodeViews() -> [NodeView] {
        nodes.map {
            NodeView(deviceID: $0.deviceID, name: $0.name, anchor: $0.anchor, online: $0.online, addrs: $0.addrs, os: $0.os,
                     latencyMs: $0.online ? ($0.latencyMs * 10).rounded() / 10 : nil, version: $0.version, metrics: metrics($0))
        }
    }

    func serviceState(_ s: ServiceSim) -> ServiceState {
        ServiceState(name: s.spec.name, node: s.spec.node, runtime: s.spec.runtime.kind, state: s.state, desired: s.spec.desired,
                     detail: s.detail, cpuPct: s.state == .running ? s.cpu : 0, memBytes: s.state == .running ? UInt64(s.mem) : 0,
                     sinceUnix: s.since, health: s.health, webUI: s.spec.webUI, adapter: s.spec.adapter)
    }

    func serviceStates() -> [ServiceState] { services.map(serviceState) }

    func glances() -> [Glance] {
        var out: [Glance] = []
        if let p = services.first(where: { $0.spec.name == "paperless" }) {
            let today = String(ISO8601DateFormatter().string(from: Date()).prefix(10))
            let added = documents.filter { $0.created == today }.count
            out.append(Glance(service: "paperless", adapter: "paperless", title: "Paperless",
                              summary: p.state == .running ? "\(1272 + documents.count) documents · \(inbox) in inbox" : "Paperless is \(p.state.rawValue)",
                              metrics: [GlanceMetric(label: "Documents", value: (1272 + documents.count).formatted()),
                                        GlanceMetric(label: "Inbox", value: "\(inbox)"),
                                        GlanceMetric(label: "Added today", value: "\(added)")],
                              level: p.state == .running ? (inbox > 5 ? "warn" : "ok") : "error"))
        }
        if let l = services.first(where: { $0.spec.name == "lmstudio" }) {
            let loaded = models.filter { $0.loaded && $0.type == "llm" }
            let vram = Double(loaded.reduce(0) { $0 + $1.sizeBytes }) / 1e9 + 1.4
            out.append(Glance(service: "lmstudio", adapter: "lmstudio", title: "LM Studio",
                              summary: l.state == .running
                                  ? (loaded.isEmpty ? "No model loaded" : loaded.map(\.displayName).joined(separator: " + ") + " loaded")
                                  : "LM Studio is \(l.state.rawValue)",
                              metrics: [GlanceMetric(label: "Loaded", value: "\(loaded.count)/\(models.filter { $0.type == "llm" }.count)"),
                                        GlanceMetric(label: "VRAM", value: String(format: "%.1f GB", vram)),
                                        GlanceMetric(label: "Speed", value: "\(Int.random(in: 48...57)) tok/s")],
                              level: l.state == .running ? "ok" : "error"))
        }
        return out
    }

    func intents() -> [IntentDef] {
        let obj: (([String: JSONValue], [String]) -> JSONValue) = { props, req in
            ["type": "object", "properties": .object(props), "required": .array(req.map { .string($0) })]
        }
        let svc: JSONValue = ["type": "string", "description": "Service name",
                              "enum": .array(services.map { .string($0.spec.name) })]
        var defs: [IntentDef] = []
        for n in nodes {
            defs += [
                IntentDef(name: "orbit.services.list", title: "List services", description: "Services on \(n.name) with live state",
                          permission: .read, inputSchema: obj([:], []), node: n.name),
                IntentDef(name: "orbit.metrics.node", title: "Node metrics", description: "CPU, memory, disk and network of \(n.name)",
                          permission: .read, inputSchema: obj([:], []), node: n.name),
                IntentDef(name: "orbit.logs.tail", title: "Tail logs", description: "Recent log lines of a service",
                          permission: .read, inputSchema: obj(["service": svc, "lines": ["type": "integer", "default": 100, "minimum": 1]], ["service"]),
                          node: n.name),
            ]
            for verb in ["start", "stop", "restart", "update"] {
                defs.append(IntentDef(name: "orbit.service.\(verb)", title: "\(verb.capitalized) service",
                                      description: "\(verb.capitalized) a service on \(n.name)", permission: .write,
                                      inputSchema: obj(["service": svc], ["service"]), node: n.name))
            }
        }
        defs.append(IntentDef(name: "orbit.notify", title: "Send notification", description: "Push a notification to your devices",
                              permission: .read,
                              inputSchema: obj(["title": ["type": "string"], "body": ["type": "string"], "url": ["type": "string", "format": "uri"]], ["title"]),
                              node: "vps"))
        defs += [
            IntentDef(name: "paperless.search", title: "Search documents", description: "Full-text search in paperless-ngx",
                      permission: .read, inputSchema: obj(["query": ["type": "string", "description": "Search text"],
                                                           "limit": ["type": "integer", "default": 10]], ["query"]),
                      node: "vps", adapter: "paperless"),
            IntentDef(name: "paperless.get_document", title: "Get document", description: "Read a document's text",
                      permission: .read, inputSchema: obj(["id": ["type": "integer"], "max_chars": ["type": "integer", "default": 4000]], ["id"]),
                      node: "vps", adapter: "paperless"),
            IntentDef(name: "paperless.upload", title: "Upload document", description: "Add a file to paperless",
                      permission: .write, inputSchema: obj(["filename": ["type": "string"], "content_base64": ["type": "string"],
                                                            "title": ["type": "string"], "tags": ["type": "array", "items": ["type": "string"]]],
                                                           ["filename", "content_base64"]),
                      node: "vps", adapter: "paperless", internal: true),
            IntentDef(name: "paperless.tag_document", title: "Tag document", description: "Add tags to a document",
                      permission: .write, inputSchema: obj(["id": ["type": "integer"], "tags": ["type": "array", "items": ["type": "string"]]], ["id", "tags"]),
                      node: "vps", adapter: "paperless"),
            IntentDef(name: "paperless.list_tags", title: "List tags", description: "All paperless tags", permission: .read,
                      inputSchema: obj([:], []), node: "vps", adapter: "paperless"),
            IntentDef(name: "paperless.delete_document", title: "Delete document", description: "Permanently delete a document",
                      permission: .destructive, inputSchema: obj(["id": ["type": "integer"]], ["id"]), node: "vps", adapter: "paperless"),
            IntentDef(name: "lmstudio.status", title: "LM Studio status", description: "Server state and loaded models",
                      permission: .read, inputSchema: obj([:], []), node: "luma", adapter: "lmstudio"),
            IntentDef(name: "lmstudio.list_models", title: "List models", description: "Downloaded models", permission: .read,
                      inputSchema: obj([:], []), node: "luma", adapter: "lmstudio"),
            IntentDef(name: "lmstudio.load_model", title: "Load model", description: "Load a model into memory", permission: .write,
                      inputSchema: obj(["model": ["type": "string", "enum": .array(models.map { .string($0.key) })]], ["model"]),
                      node: "luma", adapter: "lmstudio"),
            IntentDef(name: "lmstudio.unload_model", title: "Unload model", description: "Free a model's memory", permission: .write,
                      inputSchema: obj(["model": ["type": "string", "enum": .array(models.map { .string($0.key) })]], ["model"]),
                      node: "luma", adapter: "lmstudio"),
            IntentDef(name: "llm.chat", title: "Chat completion", description: "Internal LLM plumbing", permission: .read,
                      node: "luma", adapter: "lmstudio", internal: true),
            IntentDef(name: "web.fetch", title: "Fetch web page", description: "Fetch a page (cached 15 min, robots.txt respected)",
                      permission: .read, inputSchema: obj(["url": ["type": "string", "format": "uri"], "selector": ["type": "string"],
                                                           "render": ["type": "boolean", "default": false]], ["url"]),
                      node: "vps", adapter: "web"),
        ]
        defs += nasaIntents()
        return defs
    }

    // MARK: search

    static func keywords(_ text: String) -> [String] {
        let stop: Set<String> = ["what", "did", "i", "pay", "for", "the", "a", "an", "my", "is", "was", "when", "last", "year",
                                 "show", "me", "find", "where", "how", "much", "of", "in", "on", "to", "and", "about", "do",
                                 "have", "summarize", "summarise", "explain", "please", "can", "you", "der", "die", "das", "mein", "meine"]
        let synonyms: [String: String] = ["electricity": "strom", "power": "strom", "rent": "miet", "lease": "miet",
                                          "insurance": "versicherung", "car": "kfz", "tax": "steuer", "taxes": "steuer",
                                          "doctor": "arzt", "phone": "telekom", "internet": "telekom", "bank": "konto",
                                          "invoice": "rechnung", "invoices": "rechnung", "bill": "rechnung", "warranty": "garantie"]
        return text.lowercased()
            .components(separatedBy: CharacterSet.alphanumerics.inverted)
            .filter { $0.count > 1 && !stop.contains($0) }
            .map { synonyms[$0] ?? $0 }
    }

    func matchDocuments(_ query: String) -> [PaperlessDocument] {
        let words = Self.keywords(query)
        guard !words.isEmpty else { return Array(documents.prefix(10)) }
        let scored = documents.map { d -> (PaperlessDocument, Int) in
            let hay = ([d.title, d.correspondent, d.snippet] + d.tags).joined(separator: " ").lowercased()
            return (d, words.reduce(0) { $0 + (hay.contains($1) ? ($1.count > 3 ? 2 : 1) : 0) })
        }
        return scored.filter { $0.1 > 0 }.sorted { $0.1 > $1.1 }.map(\.0)
    }

    func search(_ query: String, limit: Int) -> [SearchHit] {
        let q = query.lowercased().trimmingCharacters(in: .whitespaces)
        guard !q.isEmpty else { return [] }
        var hits: [SearchHit] = []
        for (rank, d) in matchDocuments(q).prefix(8).enumerated() {
            hits.append(SearchHit(id: "doc-\(d.id)", title: d.title, snippet: "\(d.correspondent) · \(d.created) — \(d.snippet)",
                                  kind: "document", service: "paperless", node: "vps", url: d.url, score: 0.9 - Double(rank) * 0.05,
                                  openIntent: "paperless.get_document", openInput: ["id": .number(Double(d.id))]))
        }
        for s in services where s.spec.name.contains(q) || s.spec.description.lowercased().contains(q) {
            hits.append(SearchHit(id: "svc-\(s.spec.name)", title: s.spec.name, snippet: "\(s.state.rawValue) on \(s.spec.node) · \(s.spec.description)",
                                  kind: "service", service: s.spec.name, node: s.spec.node,
                                  url: s.spec.webUI.replacingOccurrences(of: "{host}", with: NodeView.host(of: nodes.first { $0.name == s.spec.node }?.addrs.first ?? "")),
                                  score: s.spec.name.hasPrefix(q) ? 1.0 : 0.7))
        }
        for m in models where m.key.lowercased().contains(q) || m.displayName.lowercased().contains(q) {
            hits.append(SearchHit(id: "model-\(m.key)", title: m.displayName, snippet: "\(m.key) · \(m.loaded ? "loaded" : "not loaded")",
                                  kind: "model", service: "lmstudio", node: "luma", score: 0.6,
                                  openIntent: m.loaded ? "lmstudio.unload_model" : "lmstudio.load_model", openInput: ["model": .string(m.key)]))
        }
        for t in tasks.values where t.title.lowercased().contains(q) {
            hits.append(SearchHit(id: "task-\(t.id)", title: t.title, snippet: t.explanation, kind: "task", node: "vps",
                                  url: "orbit://tasks/\(t.id)", score: 0.65))
        }
        return Array(hits.sorted { $0.score > $1.score }.prefix(limit))
    }

    // MARK: config

    mutating func apply(_ edit: ConfigEdit, author: String, authorName: String) throws {
        var json = try JSONValue(encoding: config)
        for op in edit.ops {
            switch op {
            case let .set(path, value): json = Self.setting(json, path[...], value)
            case .delete(let path): json = Self.setting(json, path[...], nil)
            }
        }
        config = try json.decode()
        for (name, spec) in config.services {
            if let i = services.firstIndex(where: { $0.spec.name == name }) {
                let wasDesired = services[i].spec.desired
                services[i].spec = spec
                if wasDesired != spec.desired {
                    services[i].state = spec.desired == .running ? .running : .stopped
                    services[i].detail = spec.desired == .running ? "running" : "stopped"
                    emitState(i)
                }
            }
        }
        for (id, t) in config.tasks { tasks[id] = t }
        history.insert(ChangeInfo(hash: MockBackend.hex(8), author: author, authorName: authorName, tsMs: Clock.nowMs,
                                  message: edit.message.isEmpty ? edit.ops.map { $0.path.joined(separator: ".") }.joined(separator: ", ") : edit.message),
                       at: 0)
        emit("config.changed", node: "vps", [:])
    }

    static func setting(_ v: JSONValue, _ path: ArraySlice<String>, _ value: JSONValue?) -> JSONValue {
        guard let key = path.first else { return value ?? .null }
        var obj = v.objectValue ?? [:]
        if path.count == 1 {
            if let value { obj[key] = value } else { obj.removeValue(forKey: key) }
        } else {
            obj[key] = setting(obj[key] ?? .object([:]), path.dropFirst(), value)
        }
        return .object(obj)
    }

    // MARK: task compilation (fake LLM)

    static func draftTask(for request: String, by device: String) -> TaskSpec {
        let lower = request.lowercased()
        let id = "task-\(MockBackend.hex(3))"
        let now = Clock.nowMs
        if lower.contains("http") || lower.contains("page") || lower.contains("website") || lower.contains("site") {
            let url = request.split(separator: " ").first { $0.hasPrefix("http") }.map(String.init) ?? "https://status.hetzner.com"
            var t = TaskSpec(id: id, title: "Watch \(URL(string: url)?.host ?? url)", request: request, explanation: "",
                             trigger: .interval(everySecs: 900),
                             check: Check(intent: "web.fetch", input: ["url": .string(url)], condition: .changed(path: "result.hash")),
                             fuzzy: FuzzyCheck(question: "Does the change match what the user asked for: “\(request)”?"),
                             action: .notify(title: "Change on \(URL(string: url)?.host ?? "the page")", body: "{{fuzzy.reason}}", url: url),
                             end: .afterFirstMatch, state: .draft, createdMs: now, createdBy: device)
            t.explanation = explain(t)
            return t
        }
        let kws = keywords(lower).filter { !["tell", "notify", "let", "know", "remind", "alert", "arrives", "arrive", "comes", "shows", "up", "new"].contains($0) }
        let query = kws.prefix(3).joined(separator: " ")
        let subject = query.isEmpty ? "a new document" : "“\(query)”"
        var t = TaskSpec(id: id, title: "Tell me when \(subject) arrives", request: request, explanation: "",
                         trigger: .event(name: "paperless.document_added",
                                         filter: query.isEmpty ? nil : .contains(path: "event.payload.title", needle: kws.first ?? query)),
                         check: Check(),
                         fuzzy: query.isEmpty ? nil : FuzzyCheck(question: "Is this document what the user meant by “\(request)”?", tier: .quick),
                         action: .notify(title: "\(query.isEmpty ? "New document" : query.capitalized) arrived",
                                         body: "{{event.payload.title}}", url: "{{event.payload.url}}"),
                         end: .afterFirstMatch, state: .draft, createdMs: now, createdBy: device)
        t.explanation = explain(t)
        return t
    }

    static func explain(_ t: TaskSpec) -> String { t.plainWords }
}
