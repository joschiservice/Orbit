import Foundation

/// The simulated Orbit behind `MockBackend`: a Mac node "luma" running LM Studio and a
/// VPS anchor "vps" running paperless-ngx, plus a few supporting services.
struct MockWorld: Sendable {
    struct NodeSim: Sendable {
        var deviceID: String
        var name: String
        var anchor: Bool
        var online: Bool
        var addrs: [String]
        var os: String
        var version: String
        var latencyMs: Double
        var cpu: Double
        var cpuBase: Double
        var memTotal: UInt64
        var memUsed: Double
        var diskTotal: UInt64
        var diskUsed: UInt64
        var rx: Double
        var tx: Double
        var rxBase: Double
        var txBase: Double
        var load1: Double
        var bootMs: Int64
    }

    struct ServiceSim: Sendable {
        var spec: ServiceSpec
        var state: RunState
        var detail: String
        var cpu: Double
        var cpuBase: Double
        var mem: Double
        var rx: Double
        var tx: Double
        var since: Int64
        var health: String
        var generation: Int = 0
    }

    var enrolled: Bool
    var clientID: String
    var clientName: String
    var nodes: [NodeSim]
    var services: [ServiceSim]
    var documents: [PaperlessDocument]
    var nextDocID: Int64 = 1400
    var inbox = 3
    var models: [LMStudioModel]
    var logs: [String: [LogLineView]] = [:]
    var config: OrbitConfig = .init()
    var conflicts: [Conflict] = []
    var history: [ChangeInfo] = []
    var tasks: [String: TaskSpec] = [:]
    var runs: [String: [TaskRun]] = [:]
    var approvals: [Approval] = []
    var audit: [AuditEntry] = []
    var nextAuditID: Int64 = 1000
    var conversations: [Conversation] = []
    /// Turns stopped with `assistant.cancel` (their scripted steps are skipped).
    var stoppedTurns: Set<String> = []
    /// The answer streamed so far per conversation.
    var liveText: [String: String] = [:]
    var pushRegistered = false
    var tick = 0
    var outbox: [OrbitEvent] = []
    /// `apps.*` simulation (MockBackend+Apps.swift).
    var appJobs: [String: AppJob] = [:]
    var mailAccounts: [JSONValue] = []

    static let lumaID = "lUmA7cQ2v9X0b3kN8pRfT1sWyZ4eHjM6oAiDgVqLxEu"
    static let vpsID = "vPs3Hk9QmA2tZx7LcR5nW0yE8fJbU4oGdIiSaK1pVeM"
    static let phoneID = "pHoN3iQ8wE5rT2yU7iO4pA1sD6fG9hJ0kL3zX8cV5bN"

    init(enrolled: Bool, clientID: String, clientName: String) {
        self.enrolled = enrolled
        self.clientID = clientID
        self.clientName = clientName
        let now = Clock.nowMs
        nodes = [
            NodeSim(deviceID: Self.lumaID, name: "luma", anchor: false, online: true,
                    addrs: ["100.101.12.4:7443", "luma.tail0e1.ts.net:7443"], os: "macos 26.1 (arm64)",
                    version: "0.1.0", latencyMs: 3.2, cpu: 18, cpuBase: 18, memTotal: 64 << 30, memUsed: 39.5 * 1_073_741_824,
                    diskTotal: 2_000_000_000_000, diskUsed: 1_210_000_000_000, rx: 180_000, tx: 95_000,
                    rxBase: 180_000, txBase: 95_000, load1: 2.4, bootMs: now - 6 * 86_400_000 - 3_600_000 * 5),
            NodeSim(deviceID: Self.vpsID, name: "vps", anchor: true, online: true,
                    addrs: ["100.88.3.17:7443", "vps.tail0e1.ts.net:7443"], os: "linux ubuntu 24.04 (x86_64)",
                    version: "0.1.0", latencyMs: 24.8, cpu: 9, cpuBase: 9, memTotal: 8 << 30, memUsed: 3.4 * 1_073_741_824,
                    diskTotal: 160_000_000_000, diskUsed: 71_000_000_000, rx: 420_000, tx: 260_000,
                    rxBase: 420_000, txBase: 260_000, load1: 0.42, bootMs: now - 41 * 86_400_000),
        ]
        let gb = 1_073_741_824.0
        services = [
            ServiceSim(spec: ServiceSpec(name: "lmstudio", node: "luma",
                                         runtime: .command(start: "lms server start", stop: "lms server stop",
                                                           status: "lms status", logs: "lms log stream", update: ""),
                                         webUI: "http://{host}:1234/v1/models", adapter: "lmstudio",
                                         healthURL: "http://{host}:1234/v1/models",
                                         description: "Local LLM server (quick + work tiers)", icon: "cpu"),
                       state: .running, detail: "server on :1234 · 1 model loaded", cpu: 9, cpuBase: 9, mem: 19.2 * gb,
                       rx: 40_000, tx: 60_000, since: now / 1000 - 86_400 * 2, health: "ok"),
            ServiceSim(spec: ServiceSpec(name: "syncthing", node: "luma",
                                         runtime: .launchd(label: "dev.orbit.syncthing", plist: "~/Library/LaunchAgents/dev.orbit.syncthing.plist"),
                                         webUI: "http://{host}:8384", description: "File sync", icon: "arrow.triangle.2.circlepath"),
                       state: .running, detail: "3 folders up to date", cpu: 1.2, cpuBase: 1.2, mem: 0.21 * gb,
                       rx: 30_000, tx: 12_000, since: now / 1000 - 86_400 * 6, health: "ok"),
            ServiceSim(spec: ServiceSpec(name: "paperless", node: "vps",
                                         runtime: .compose(file: "/srv/paperless/docker-compose.yml", project: "paperless", main: "webserver"),
                                         webUI: "http://{host}:8000", adapter: "paperless",
                                         healthURL: "http://{host}:8000/api/", description: "paperless-ngx document archive",
                                         icon: "doc.text.magnifyingglass"),
                       state: .running, detail: "4 containers up", cpu: 4.5, cpuBase: 4.5, mem: 1.1 * gb,
                       rx: 150_000, tx: 210_000, since: now / 1000 - 86_400 * 12, health: "ok"),
            ServiceSim(spec: ServiceSpec(name: "caddy", node: "vps", runtime: .systemd(unit: "caddy.service", user: false),
                                         description: "Reverse proxy + TLS", icon: "network"),
                       state: .running, detail: "active (running)", cpu: 0.6, cpuBase: 0.6, mem: 0.05 * gb,
                       rx: 220_000, tx: 40_000, since: now / 1000 - 86_400 * 41, health: "ok"),
            ServiceSim(spec: ServiceSpec(name: "uptime-kuma", node: "vps",
                                         runtime: .docker(container: "uptime-kuma", image: "louislam/uptime-kuma:1",
                                                          ports: ["3001:3001"], env: [], volumes: ["uptime-kuma:/app/data"]),
                                         desired: .stopped, webUI: "http://{host}:3001", description: "Status monitoring",
                                         icon: "waveform.path.ecg"),
                       state: .stopped, detail: "exited (0) 2 days ago", cpu: 0, cpuBase: 2, mem: 0, rx: 0, tx: 0,
                       since: now / 1000 - 86_400 * 2, health: ""),
            ServiceSim(spec: ServiceSpec(name: "restic-backup", node: "vps",
                                         runtime: .systemd(unit: "restic-backup.service", user: false),
                                         description: "Nightly backup to B2", icon: "externaldrive.badge.timemachine"),
                       state: .failed, detail: "exit code 1: unable to create lock in backend: repository is already locked",
                       cpu: 0, cpuBase: 3, mem: 0, rx: 0, tx: 0, since: now / 1000 - 3600 * 7, health: "failed"),
        ]
        documents = MockWorld.seedDocuments()
        models = [
            LMStudioModel(key: "google/gemma-4-26b-a4b", displayName: "Gemma 4 26B A4B", sizeBytes: 16_400_000_000, loaded: true, tier: .quick),
            LMStudioModel(key: "qwen/qwen3.8-27b", displayName: "Qwen 3.8 27B", sizeBytes: 17_900_000_000, loaded: false, tier: .work),
            LMStudioModel(key: "mistralai/ministral-8b", displayName: "Ministral 8B", sizeBytes: 5_100_000_000, loaded: false),
            LMStudioModel(key: "nomic-ai/nomic-embed-text-v2", displayName: "Nomic Embed v2", type: "embedding", sizeBytes: 540_000_000, loaded: true),
            LMStudioModel(key: "openai/gpt-oss-20b", displayName: "gpt-oss 20B", sizeBytes: 12_100_000_000, loaded: false),
        ]
        seedConfig(now: now)
        seedTasksAndApprovals(now: now)
        seedLogs(now: now)
        seedConversation(now: now)
        seedAmbient(now: now)
    }

    // MARK: seeding

    static func seedDocuments() -> [PaperlessDocument] {
        let raw: [(String, String, String, [String], String)] = [
            ("Stromrechnung 2025 – Jahresabrechnung", "2026-01-14", "Stadtwerke Kiel", ["invoices", "utilities", "Steuer 2025"],
             "Jahresverbrauch 2.814 kWh · Gesamtbetrag 1.046,82 € · Abschlag ab März 84,00 €"),
            ("Rechnung Telekom Oktober 2026", "2026-10-03", "Telekom", ["invoices", "internet"],
             "MagentaZuhause L · Rechnungsbetrag 54,95 € · fällig am 17.10.2026"),
            ("Mietvertrag Holtenauer Str. 112", "2023-08-01", "Wohnbau Nord GmbH", ["contracts", "home"],
             "Kaltmiete 980,00 € · Nebenkosten 210,00 € · Kündigungsfrist drei Monate"),
            ("Kfz-Versicherung Beitragsrechnung 2026", "2025-12-02", "HUK-COBURG", ["insurance", "car"],
             "Haftpflicht + Teilkasko · Jahresbeitrag 612,40 € · SF-Klasse 12"),
            ("Lohnsteuerbescheinigung 2025", "2026-02-10", "Orbit Labs GmbH", ["Steuer 2025", "income"],
             "Bruttoarbeitslohn · einbehaltene Lohnsteuer · Solidaritätszuschlag"),
            ("Arztrechnung Dr. Petersen", "2026-09-18", "Praxis Dr. Petersen", ["health", "invoices"],
             "GOÄ-Rechnung · Behandlung vom 04.09.2026 · Betrag 86,13 €"),
            ("Hetzner Cloud Invoice 2026-09", "2026-10-01", "Hetzner Online GmbH", ["invoices", "infrastructure"],
             "CX32 vps · Backups · Primary IPs · Total 9,51 €"),
            ("Kontoauszug September 2026", "2026-10-02", "DKB", ["bank"],
             "Saldo 4.312,77 € · 38 Buchungen"),
            ("Garantie MacBook Pro", "2025-11-20", "Apple", ["warranty", "hardware"],
             "AppleCare+ bis 20.11.2028 · Seriennummer C02…"),
            ("Nebenkostenabrechnung 2025", "2026-06-30", "Wohnbau Nord GmbH", ["home", "utilities", "Steuer 2025"],
             "Nachzahlung 143,20 € · Heizkosten · Wasser · Müll"),
            ("Rundfunkbeitrag Festsetzung", "2026-04-15", "ARD ZDF Deutschlandradio Beitragsservice", ["invoices"],
             "Quartalsbetrag 55,08 € · Beitragsnummer 123 456 789"),
            ("Steuerberatung Honorar 2025", "2026-05-22", "StB Hansen", ["Steuer 2025", "invoices"],
             "Erstellung Einkommensteuererklärung 2025 · 420,00 €"),
        ]
        return raw.enumerated().map { i, d in
            let id = Int64(1284 - i * 37)
            return PaperlessDocument(id: id, title: d.0, created: d.1, correspondent: d.2, tags: d.3, snippet: d.4,
                                     url: "http://100.88.3.17:8000/documents/\(id)/details")
        }
    }

    mutating func seedConfig(now: Int64) {
        var cfg = OrbitConfig()
        cfg.ownerKey = Self.lumaID
        for n in nodes {
            var d = Device(name: n.name, kind: .node, addrs: n.addrs, anchor: n.anchor, os: n.os, enrolledAt: now - 30 * 86_400_000)
            d.enrollmentSig = "sig"
            cfg.devices[n.deviceID] = d
        }
        cfg.devices[clientID] = Device(name: clientName, kind: .client, os: Self.platformOS, enrolledAt: now - 20 * 86_400_000)
        var phone = Device(name: "Joschua's iPhone", kind: .client, os: "ios 26.1", enrolledAt: now - 19 * 86_400_000)
        phone.pushToken = "a3f1…"; phone.pushEnv = "production"
        cfg.devices[Self.phoneID] = phone
        for s in services { cfg.services[s.spec.name] = s.spec }
        cfg.adapters["paperless"] = AdapterConfig(kind: "paperless", service: "paperless", node: "vps",
                                                  settings: ["base_url": "http://127.0.0.1:8000", "token_secret": "paperless_token"])
        cfg.adapters["lmstudio"] = AdapterConfig(kind: "lmstudio", service: "lmstudio", node: "luma",
                                                 settings: ["base_url": "http://127.0.0.1:1234"])
        cfg.adapters["web"] = AdapterConfig(kind: "web", node: "vps")
        cfg.push.apnsTopic = "dev.orbit.ios"
        config = cfg

        conflicts = [
            Conflict(path: ["services", "uptime-kuma", "desired"], winner: "stopped",
                     candidates: [ConflictValue(value: "stopped", author: "luma"),
                                  ConflictValue(value: "running", author: "Joschua's iPhone")]),
        ]
        let msgs: [(String, String, Int64)] = [
            ("vps", "restic-backup: failed (recorded by reconcile)", 7 * 3600_000),
            ("Joschua's iPhone", "start uptime-kuma", 2 * 86_400_000 + 600_000),
            ("luma", "stop uptime-kuma", 2 * 86_400_000 + 540_000),
            (clientName, "arm task “Watch Hetzner status page”", 3 * 86_400_000),
            ("Joschua's iPhone", "grant paperless.tag_document for task tag-invoices", 4 * 86_400_000),
            ("luma", "models.quick = google/gemma-4-26b-a4b", 9 * 86_400_000),
            ("luma", "enroll Joschua's iPhone (client)", 19 * 86_400_000),
            ("luma", "enroll vps (node, anchor)", 30 * 86_400_000),
            ("luma", "genesis", 30 * 86_400_000 + 60_000),
        ]
        history = msgs.enumerated().map { i, m in
            let author = m.0 == "vps" ? Self.vpsID : m.0 == "luma" ? Self.lumaID : m.0 == clientName ? clientID : Self.phoneID
            return ChangeInfo(hash: String(format: "%08x%08x", 0x9a3c_0000 + i * 7919, 0x1f2e_0000 &+ i * 104_729),
                              author: author, authorName: m.0, tsMs: now - m.2, message: m.1)
        }
    }

    mutating func seedTasksAndApprovals(now: Int64) {
        let hetzner = TaskSpec(
            id: "watch-hetzner", title: "Watch Hetzner status page",
            request: "Let me know when there's a new incident on the Hetzner status page",
            explanation: "Every 15 minutes, fetch status.hetzner.com (the incidents list). If it changed since last time, send you a notification with the new text. Runs until you delete it.",
            trigger: .interval(everySecs: 900),
            check: Check(intent: "web.fetch", input: ["url": "https://status.hetzner.com", "selector": ".incident-list"],
                         condition: .changed(path: "result.hash")),
            action: .notify(title: "Hetzner status changed", body: "{{diff}}", url: "https://status.hetzner.com"),
            end: .never, state: .armed, createdMs: now - 3 * 86_400_000, createdBy: clientID)
        let tag = TaskSpec(
            id: "tag-invoices", title: "Tag new invoices",
            request: "When a new invoice lands in paperless, tag it as invoices",
            explanation: "Whenever paperless adds a document whose title contains “Rechnung” or “Invoice”, ask you before tagging it with “invoices”. Runs until you delete it.",
            trigger: .event(name: "paperless.document_added",
                            filter: .or(any: [.contains(path: "event.payload.title", needle: "Rechnung"),
                                              .contains(path: "event.payload.title", needle: "Invoice")])),
            check: Check(),
            action: .askFirst(intent: "paperless.tag_document", input: ["id": "{{event.payload.id}}", "tags": ["invoices"]],
                              prompt: "Tag “{{event.payload.title}}” as invoices?"),
            end: .never, state: .armed, createdMs: now - 4 * 86_400_000, createdBy: Self.phoneID)
        let tax = TaskSpec(
            id: "tax-notice", title: "Tell me when the tax notice arrives",
            request: "Tell me when the Steuerbescheid for 2025 shows up",
            explanation: "Every hour, search paperless for “Steuerbescheid 2025”. If something is found and the quick model agrees it is the 2025 income tax notice, notify you once and stop.",
            trigger: .interval(everySecs: 3600),
            check: Check(intent: "paperless.search", input: ["query": "Steuerbescheid 2025", "limit": 5],
                         condition: .compare(path: "result.count", cmp: .gt, value: 0)),
            fuzzy: FuzzyCheck(question: "Is one of these documents the 2025 income tax assessment (Einkommensteuerbescheid)?", tier: .quick),
            action: .notify(title: "Your tax notice arrived", body: "{{result.documents.0.title}} — {{fuzzy.reason}}",
                            url: "{{result.documents.0.url}}"),
            end: .afterFirstMatch, state: .paused, createdMs: now - 8 * 86_400_000, createdBy: clientID)
        for t in [hetzner, tag, tax] { tasks[t.id] = t; config.tasks[t.id] = t }

        var hetznerRuns: [TaskRun] = []
        for i in 0..<12 {
            let ts: Int64 = now - Int64(i) * 900_000 - 120_000
            var outcome = "no_match", detail = "hash unchanged (a91c…)"
            if i == 5 { outcome = "matched"; detail = "Incident “Network maintenance FSN1” added → notified" }
            if i == 9 { outcome = "rate_limited"; detail = "web.fetch served from cache (15 min window)" }
            hetznerRuns.append(TaskRun(taskID: "watch-hetzner", tsMs: ts, outcome: outcome, detail: detail))
        }
        runs["watch-hetzner"] = hetznerRuns
        runs["tag-invoices"] = [
            TaskRun(taskID: "tag-invoices", tsMs: now - 40 * 60_000, outcome: "matched",
                    detail: "“Rechnung Telekom Oktober 2026” → approval requested"),
            TaskRun(taskID: "tag-invoices", tsMs: now - 26 * 3600_000, outcome: "no_match", detail: "“Kontoauszug September 2026” did not match filter"),
            TaskRun(taskID: "tag-invoices", tsMs: now - 28 * 3600_000, outcome: "matched", detail: "“Hetzner Cloud Invoice 2026-09” tagged (grant)"),
        ]
        runs["tax-notice"] = [
            TaskRun(taskID: "tax-notice", tsMs: now - 2 * 86_400_000, outcome: "waiting_model", detail: "quick tier unavailable (luma asleep)"),
            TaskRun(taskID: "tax-notice", tsMs: now - 2 * 86_400_000 - 3600_000, outcome: "no_match", detail: "0 documents"),
        ]

        approvals = [
            Approval(id: "apr-7f3a", intent: "paperless.tag_document", input: ["id": 1247, "tags": ["invoices"]],
                     permission: .write, summary: "Tag “Rechnung Telekom Oktober 2026” as invoices",
                     caller: "task:tag-invoices", taskID: "tag-invoices", state: .pending, createdMs: now - 40 * 60_000),
            Approval(id: "apr-51c0", intent: "orbit.service.restart", input: ["service": "paperless"], permission: .write,
                     summary: "Restart paperless on vps", caller: "assistant:conv-seed", conversationID: "conv-seed",
                     state: .approved, createdMs: now - 3 * 86_400_000, decidedMs: now - 3 * 86_400_000 + 9_000),
            Approval(id: "apr-0b9e", intent: "paperless.delete_document", input: ["id": 1102], permission: .destructive,
                     summary: "Delete document “Scan 2026-08-14 (blank page)”", caller: "assistant:conv-old",
                     conversationID: "conv-old", state: .denied, createdMs: now - 6 * 86_400_000, decidedMs: now - 6 * 86_400_000 + 30_000),
        ]

        let entries: [(Int64, String, String, Permission, JSONValue, String, String, String)] = [
            (40 * 60_000, "task:tag-invoices", "paperless.tag_document", .write, ["id": 1247, "tags": ["invoices"]], "pending_approval", "approval apr-7f3a", "vps"),
            (42 * 60_000, "system", "paperless.document_added", .read, ["id": 1247], "ok", "event", "vps"),
            (3 * 3600_000, "user:\(clientID.prefix(8))", "orbit.service.restart", .write, ["service": "syncthing"], "ok", "restarted in 1.8 s", "luma"),
            (5 * 3600_000, "task:watch-hetzner", "web.fetch", .read, ["url": "https://status.hetzner.com"], "ok", "200 · 18 KB", "vps"),
            (7 * 3600_000, "system", "orbit.service.start", .write, ["service": "restic-backup"], "error", "repository is already locked", "vps"),
            (26 * 3600_000, "assistant:conv-seed", "paperless.search", .read, ["query": "strom 2025"], "ok", "3 documents", "vps"),
            (26 * 3600_000 + 5000, "assistant:conv-seed", "llm.chat", .read, ["tier": "quick"], "ok", "412 tokens · 1.9 s", "luma"),
            (28 * 3600_000, "task:tag-invoices", "paperless.tag_document", .write, ["id": 1210, "tags": ["invoices"]], "ok", "grant g-tag", "vps"),
            (3 * 86_400_000, "assistant:conv-seed", "orbit.service.restart", .write, ["service": "paperless"], "ok", "approval apr-51c0", "vps"),
            (4 * 86_400_000, "mcp:claude-desktop", "paperless.search", .read, ["query": "mietvertrag"], "ok", "1 document", "vps"),
            (5 * 86_400_000, "mcp:claude-desktop", "paperless.delete_document", .destructive, ["id": 1102], "denied", "destructive needs approval", "vps"),
            (6 * 86_400_000, "assistant:conv-old", "paperless.delete_document", .destructive, ["id": 1102], "denied", "approval apr-0b9e denied", "vps"),
            (6 * 86_400_000 + 60_000, "user:\(Self.phoneID.prefix(8))", "lmstudio.load_model", .write, ["model": "qwen/qwen3.8-27b"], "ok", "loaded in 11.2 s", "luma"),
        ]
        audit = entries.enumerated().map { i, e in
            AuditEntry(id: Int64(999 - i), tsMs: now - e.0, caller: e.1, intent: e.2, permission: e.3, input: e.4,
                       outcome: e.5, detail: e.6, approvalID: e.6.hasPrefix("approval ") ? String(e.6.dropFirst(9)) : "", node: e.7)
        }
    }

    mutating func seedLogs(now: Int64) {
        for s in services {
            var lines: [LogLineView] = []
            for i in 0..<60 {
                let ts = now - Int64(60 - i) * 47_000
                lines.append(LogLineView(service: s.spec.name, tsMs: ts, stream: i % 17 == 0 ? "stderr" : "stdout",
                                         line: Self.logLine(for: s.spec.name, state: s.state, seed: i)))
            }
            if s.state == .failed {
                lines.append(LogLineView(service: s.spec.name, tsMs: now - 7 * 3600_000, stream: "stderr",
                                         line: "Fatal: unable to create lock in backend: repository is already locked by PID 4123 on vps"))
                lines.append(LogLineView(service: s.spec.name, tsMs: now - 7 * 3600_000 + 200, stream: "system",
                                         line: "restic-backup.service: Main process exited, code=exited, status=1/FAILURE"))
            }
            logs[s.spec.name] = lines
        }
    }

    mutating func seedConversation(now: Int64) {
        let docs = documents.filter { $0.tags.contains("utilities") }
        let conv = Conversation(
            id: "conv-seed", createdMs: now - 26 * 3600_000, updatedMs: now - 26 * 3600_000 + 6_000, status: "done",
            messages: [
                ChatItem(role: "user", text: "What did I pay for electricity last year?", tsMs: now - 26 * 3600_000),
                ChatItem(role: "step", text: "Searched paperless for “strom 2025”", tsMs: now - 26 * 3600_000 + 1_200,
                         intent: "paperless.search", input: ["query": "strom 2025", "limit": 5],
                         output: ["count": .number(Double(docs.count))], tier: .quick),
                ChatItem(role: "assistant",
                         text: "Your 2025 annual electricity bill from Stadtwerke Kiel came to **1,046.82 €** for 2,814 kWh. The new monthly installment from March is 84.00 €. The Nebenkostenabrechnung adds a 143.20 € back-payment, but that covers heating and water, not electricity.",
                         tsMs: now - 26 * 3600_000 + 6_000,
                         links: docs.map { SourceLink(title: $0.title, url: $0.url) }, tier: .quick),
            ])
        conversations = [conv]
    }

    static var platformOS: String {
        #if os(iOS)
        "ios 26.1"
        #else
        "macos 26.1"
        #endif
    }

    // MARK: log text

    static func logLine(for service: String, state: RunState, seed: Int) -> String {
        let pick = { (xs: [String]) in xs[((seed &* 2_654_435_761) & 0x7fff_ffff) % xs.count] }
        switch service {
        case "lmstudio":
            return pick([
                "[LM STUDIO SERVER] POST /v1/chat/completions model=google/gemma-4-26b-a4b",
                "[LM STUDIO SERVER] Generated 412 tokens in 7.61s (54.1 tok/s)",
                "[LM STUDIO SERVER] Prompt processing 1.2k tokens at 812 tok/s",
                "[LM STUDIO SERVER] GET /v1/models 200",
                "[INFO] JIT model ttl check: qwen/qwen3.8-27b idle 312s (unload after 600s)",
                "[LM STUDIO SERVER] POST /v1/embeddings model=nomic-ai/nomic-embed-text-v2 (24 inputs)",
            ])
        case "paperless":
            return pick([
                "[webserver] \"GET /api/documents/?query=rechnung HTTP/1.1\" 200 8123",
                "[consumer] Consuming scan_20261029_0912.pdf",
                "[celery] Task documents.tasks.consume_file succeeded in 6.42s",
                "[webserver] \"GET /api/ui_settings/ HTTP/1.1\" 200 1840",
                "[celery] Running OCR (deu+eng) on 2 pages",
                "[classifier] Updated automatic matching model (1,284 documents)",
                "[webserver] \"POST /api/documents/post_document/ HTTP/1.1\" 200 37",
            ])
        case "syncthing":
            return pick([
                "INFO: Completed initial scan of sendreceive folder \"Documents\" (docs-x7k2q)",
                "INFO: Device PHONE-7Q2 client is \"syncthing v1.30.0\" named \"iPhone\"",
                "INFO: Established secure connection to PHONE-7Q2 at 100.64.0.9:22000-100.101.12.4:22000/quic",
                "INFO: Puller (folder \"Photos\"): pulled 12 files (48.3 MiB)",
            ])
        case "caddy":
            return pick([
                "{\"level\":\"info\",\"logger\":\"http.log.access\",\"msg\":\"handled request\",\"status\":200,\"uri\":\"/\"}",
                "{\"level\":\"info\",\"logger\":\"tls\",\"msg\":\"certificate is valid\",\"remaining\":\"62d\"}",
                "{\"level\":\"info\",\"logger\":\"http.log.access\",\"msg\":\"handled request\",\"status\":304,\"uri\":\"/static/app.js\"}",
            ])
        case "uptime-kuma":
            return pick([
                "[MONITOR] INFO: Monitor #3 'paperless' is UP (142 ms)",
                "[MONITOR] INFO: Monitor #1 'blog' is UP (61 ms)",
                "[SERVER] INFO: Listening on 3001",
            ])
        case "restic-backup":
            return pick([
                "using parent snapshot 4f1a2c9e",
                "Files: 214 new, 1,912 changed, 81,344 unmodified",
                "Added to the repository: 1.203 GiB (912.4 MiB stored)",
                "snapshot 8c2d77b1 saved",
            ])
        default:
            return "ok"
        }
    }
}
