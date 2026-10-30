import Foundation

/// `apps.*` simulation: probes per node and install jobs that advance step by step,
/// emitting `apps.job` like the agent does.
extension MockBackend {
    func handleApps(_ method: String, _ p: JSONValue) throws -> JSONValue {
        switch method {
        case "apps.list":
            return try mutate { try JSONValue(encoding: $0.appsProbe()) }
        case "apps.jobs":
            return try mutate { w in try JSONValue(encoding: w.appJobs.values.sorted { $0.startedMs > $1.startedMs }) }
        case "apps.install":
            let node = p["node"].stringValue ?? "vps"
            switch AppID(rawValue: p["app"].stringValue ?? "") ?? .unknown {
            case .mail: return try installMail(node: node, account: p["account"])
            case .llm:
                let runtime = LLMRuntime(rawValue: p["runtime"].stringValue ?? "") ?? .lmstudio
                return try installLocalAI(node: node, runtime: runtime,
                                          quick: p["models"]["quick"].stringValue ?? "", work: p["models"]["work"].stringValue ?? "")
            case .paperless: return try installCompose(.paperless, node: node, user: p["paperless"]["username"].stringValue ?? "admin")
            case .zettelrobbe: return try installCompose(.zettelrobbe, node: node, user: "")
            case .unknown: throw OrbitError.invalid("unknown app")
            }
        case "apps.add_account":
            let email = p["account"]["email"].stringValue ?? ""
            guard email.contains("@") else { throw OrbitError.invalid("\"\(email)\" is not an email address") }
            let node = mutate { $0.config.adapters["mail"]?.node } ?? "vps"
            let job = try startJob(.mail, node: node, title: "Adding \(email)", steps: [("account", "Connect \(email)")])
            run(job, plan: [.init("account", 2.5, done: "Syncing 1,200 of 9,800 messages")]) { w in
                w.addMailAccount(email)
                return "\(email): Syncing"
            }
            return try JSONValue(encoding: job)
        case "apps.models":
            return try mutate { w in
                let runtime = LLMRuntime(rawValue: p["runtime"].stringValue ?? "")
                    ?? LLMRuntime(rawValue: w.localAIAdapter?.kind ?? "") ?? .lmstudio
                let downloaded = runtime == .lmstudio
                    ? w.models.filter { $0.type == "llm" }.map {
                        LocalModels.Model(id: $0.key, title: $0.displayName, sizeBytes: $0.sizeBytes, loaded: $0.loaded, format: "MLX")
                    }
                    : []
                return try JSONValue(encoding: LocalModels(runtime: runtime, downloaded: downloaded, suggested: MockWorld.suggestions(runtime)))
            }
        case "apps.set_models":
            let quick = p["quick"].stringValue ?? "", work = p["work"].stringValue ?? ""
            let node = mutate { $0.localAIAdapter?.node } ?? "luma"
            var steps: [(String, String)] = [("model-quick", quick)]
            if work != quick { steps.append(("model-work", work)) }
            let have = mutate { w in Set(w.models.map(\.key)) }
            let job = try startJob(.llm, node: node, title: "Updating models", steps: steps)
            run(job, plan: steps.map { s in
                have.contains(s.1) ? .init(s.0, 0.6, done: "Already downloaded") : .init(s.0, 6, download: 9_600_000_000, title: "Download \(s.1)")
            }) { w in
                w.config.models.quick.model = quick
                w.config.models.work.model = work
                w.emit("config.changed", node: node, [:])
                return "Quick: \(quick) · Work: \(work)"
            }
            return try JSONValue(encoding: job)
        case "apps.remove":
            let app = AppID(rawValue: p["app"].stringValue ?? "") ?? .unknown
            mutate { w in w.removeApp(app) }
            return ["removed": .string(app.rawValue)]
        case "apps.cancel":
            let id = p["job"].stringValue ?? ""
            return try mutate { w in
                guard var job = w.appJobs[id] else { throw OrbitError.notFound("no job \(id)") }
                if !job.state.finished {
                    job.state = .cancelled
                    job.message = "Cancelled"
                    for i in job.steps.indices where job.steps[i].state == .running { job.steps[i].state = .cancelled }
                    job.finishedMs = Clock.nowMs
                    w.putJob(job)
                }
                return try JSONValue(encoding: job)
            }
        default:
            throw OrbitError(.notFound, "unknown method \(method)")
        }
    }

    private func installMail(node: String, account: JSONValue) throws -> JSONValue {
        let email = account["email"].stringValue ?? ""
        let linux = mutate { w in w.nodes.first { $0.name == node }?.os.hasPrefix("linux") ?? false }
        var steps = [("binary", "Find orbit-mail"), ("service", linux ? "Install as a systemd service" : "Install as a launchd job"),
                     ("health", "Start and check health"), ("register", "Register Mail")]
        if !email.isEmpty { steps.append(("account", "Connect \(email)")) }
        let job = try startJob(.mail, node: node, title: "Installing Mail", steps: steps)
        var plan: [Plan] = [
            .init("binary", 0.6, done: "/usr/local/bin/orbit-mail"),
            .init("service", 1.0, done: linux ? "/etc/systemd/system/orbit-mail.service" : "~/Library/LaunchAgents/dev.orbit.mail.plist"),
            .init("health", 1.2, done: "Listening on 127.0.0.1:7480"),
            .init("register", 0.6, done: "Service and adapter `mail`"),
        ]
        if !email.isEmpty { plan.append(.init("account", 2.5, done: "Syncing 2,400 of 48,210 messages")) }
        run(job, plan: plan) { w in
            w.installMailService(node: node, linux: linux)
            if !email.isEmpty { w.addMailAccount(email) }
            return email.isEmpty ? "Add an account to start syncing." : "\(email): Syncing 2,400 of 48,210 messages"
        }
        return try JSONValue(encoding: job)
    }

    private func installCompose(_ app: AppID, node: String, user: String) throws -> JSONValue {
        if app == .paperless, mutate({ $0.config.adapters.values.contains { $0.kind == "paperless" } }) {
            throw OrbitError.invalid("Paperless-ngx is already set up in this Orbit")
        }
        if app == .zettelrobbe {
            guard let pn = mutate({ w in w.config.adapters.values.first { $0.kind == "paperless" }?.node }) else {
                throw OrbitError.notFound("Zettelrobbe needs Paperless-ngx: install it first")
            }
            if pn != node { throw OrbitError.invalid("Zettelrobbe runs next to Paperless-ngx, on \(pn)") }
        }
        var steps = [("docker", "Check Docker"), ("files", "Write compose file"),
                     ("pull", app == .paperless ? "Pull images" : "Pull image"), ("start", "Start containers"),
                     ("health", "Wait for \(app.title)")]
        if app == .paperless { steps.append(("token", "Create an API token")) }
        steps.append(("register", "Register \(app.title)"))
        let job = try startJob(app, node: node, title: "Installing \(app.title)", steps: steps)
        var plan: [Plan] = [.init("docker", 0.4, done: "Docker 28.5.1"), .init("files", 0.3, done: "~/.orbit/apps/\(app.rawValue)"),
                            .init("pull", 5, download: app == .paperless ? 820_000_000 : 610_000_000),
                            .init("start", 1.2, done: "Compose project orbit-\(app.rawValue)"),
                            .init("health", 2.5, done: "Answering on 127.0.0.1:\(app == .paperless ? 8000 : 3000)")]
        if app == .paperless { plan.append(.init("token", 0.6, done: "Stored as secret `paperless_token`")) }
        plan.append(.init("register", 0.4, done: "Service `\(app.rawValue)`"))
        run(job, plan: plan) { w in
            w.installComposeApp(app, node: node)
            return app == .paperless ? "Sign in at http://\(node):8000 as \(user)"
                                     : "Finish the setup at http://\(node):3000. Paperless-ngx and Local AI are already connected."
        }
        return try JSONValue(encoding: job)
    }

    private func installLocalAI(node: String, runtime: LLMRuntime, quick: String, work: String) throws -> JSONValue {
        let q = quick.isEmpty ? (runtime == .ollama ? "gemma4" : "google/gemma-4-26b-a4b") : quick
        let wk = work.isEmpty ? (runtime == .ollama ? "qwen3.8" : "qwen/qwen3.8-27b") : work
        var steps: [(String, String)] = runtime == .lmstudio
            ? [("runtime", "Find LM Studio"), ("start", "Start the LM Studio server")]
            : [("download", "Download Ollama"), ("service", "Install as a launchd job"), ("start", "Start Ollama")]
        steps.append(("register", "Register Local AI"))
        steps.append(("model-quick", "Get \(q)"))
        if wk != q { steps.append(("model-work", "Get \(wk)")) }
        let job = try startJob(.llm, node: node, title: "Installing Local AI (\(runtime.title))", steps: steps)
        let have = mutate { w in runtime == .lmstudio ? Set(w.models.map(\.key)) : [] }
        var plan: [Plan] = runtime == .lmstudio
            ? [.init("runtime", 0.5, done: "LM Studio 0.4.26"), .init("start", 1.0, done: "Already running on 127.0.0.1:1234")]
            : [.init("download", 5, download: 186_000_000), .init("service", 0.8, done: "~/Library/LaunchAgents/dev.orbit.ollama.plist"),
               .init("start", 1.5, done: "Ollama 0.40.13 on 127.0.0.1:11434")]
        plan.append(.init("register", 0.5, done: "Service `llm`, adapter `\(runtime.rawValue)`"))
        for (id, m) in [("model-quick", q), ("model-work", wk)] where id == "model-quick" || wk != q {
            plan.append(have.contains(m) ? .init(id, 0.5, done: "Already downloaded", title: m)
                                         : .init(id, 8, download: 9_600_000_000, title: "Download \(m)"))
        }
        run(job, plan: plan) { w in
            w.installLocalAI(node: node, runtime: runtime)
            w.config.models.quick.model = q
            w.config.models.work.model = wk
            w.emit("config.changed", node: node, [:])
            return "Quick: \(q) · Work: \(wk)"
        }
        return try JSONValue(encoding: job)
    }

    // MARK: job simulation

    struct Plan: Sendable {
        var step: String
        var seconds: Double
        var done: String = ""
        var download: UInt64?
        var title: String?
        init(_ step: String, _ seconds: Double, done: String = "", download: UInt64? = nil, title: String? = nil) {
            self.step = step; self.seconds = seconds; self.done = done; self.download = download; self.title = title
        }
    }

    private func startJob(_ app: AppID, node: String, title: String, steps: [(String, String)]) throws -> AppJob {
        try mutate { w in
            if let j = w.appJobs.values.first(where: { $0.app == app && !$0.state.finished }) {
                throw OrbitError(.conflict, "\(app.title) is already being set up on \(j.node) (\(j.title))")
            }
            let now = Clock.nowMs
            let job = AppJob(id: "job_" + Self.hex(6), app: app, node: node, title: title,
                             steps: steps.map { AppJob.Step(id: $0.0, title: $0.1) }, startedMs: now, updatedMs: now)
            w.putJob(job)
            return job
        }
    }

    private func run(_ job: AppJob, plan: [Plan], finish: @escaping @Sendable (inout MockWorld) -> String) {
        let speed = self.speed
        Task.detached { [weak self] in
            func pause(_ s: Double) async { try? await Task.sleep(nanoseconds: UInt64(max(0, s * speed) * 1_000_000_000)) }
            for item in plan {
                guard let self, self.mutate({ $0.appJobs[job.id]?.state == .running }) else { return }
                self.mutate { $0.updateStep(job.id, item.step) { s in
                    s.state = .running
                    if let t = item.title { s.title = t }
                } }
                if let total = item.download {
                    for i in 1...12 {
                        await pause(item.seconds / 12)
                        let done = total / 12 * UInt64(i)
                        let left = Int(item.seconds * Double(12 - i) / 12)
                        self.mutate { $0.updateStep(job.id, item.step) { s in
                            s.progress = Double(i) / 12
                            s.detail = "\(MockWorld.gb(done)) of \(MockWorld.gb(total))" + (left > 0 ? " · \(left) s left" : "")
                        } }
                    }
                } else {
                    await pause(item.seconds)
                }
                self.mutate { $0.updateStep(job.id, item.step) { s in
                    s.state = .done; s.progress = nil
                    s.detail = item.download != nil ? "Downloaded" : item.done
                } }
            }
            self?.mutate { w in
                guard var j = w.appJobs[job.id], j.state == .running else { return }
                j.message = finish(&w)
                j.state = .done
                j.progress = 1
                j.finishedMs = Clock.nowMs
                w.putJob(j)
            }
        }
    }
}

extension MockWorld {
    var localAIAdapter: AdapterConfig? {
        config.adapters.values.first { $0.kind == "lmstudio" || $0.kind == "ollama" }
    }

    static func gb(_ b: UInt64) -> String { String(format: "%.1f GB", Double(b) / 1e9) }

    static func suggestions(_ runtime: LLMRuntime) -> [LocalModels.Suggestion] {
        runtime == .ollama
            ? [.init(id: "gemma4", title: "Gemma 4", note: "Fast all-rounder, good quick model"),
               .init(id: "qwen3.8", title: "Qwen 3.8", note: "Stronger reasoning for the work tier"),
               .init(id: "gpt-oss:20b", title: "gpt-oss 20B", note: "OpenAI's open model, needs ~16 GB")]
            : [.init(id: "google/gemma-4-26b-a4b", title: "Gemma 4 26B A4B", note: "Fast mixture-of-experts, good quick model"),
               .init(id: "qwen/qwen3.8-27b", title: "Qwen 3.8 27B", note: "Stronger reasoning for the work tier"),
               .init(id: "openai/gpt-oss-20b", title: "gpt-oss 20B", note: "OpenAI's open model"),
               .init(id: "ibm/granite-4-micro", title: "Granite 4 Micro", note: "Tiny and quick, for small Macs")]
    }

    func appsProbe() -> [NodeApps] {
        nodes.filter(\.online).map { n in
            let mac = !n.os.hasPrefix("linux")
            let lm = localAIAdapter
            return NodeApps(
                node: n.name, os: mac ? "macos" : "linux", arch: mac ? "aarch64" : "x86_64", anchor: n.anchor,
                runtimes: .init(
                    lmstudio: mac ? .init(installed: true, running: lm?.kind == "lmstudio" && lm?.node == n.name, version: "0.4.26",
                                          path: "~/.lmstudio/bin/lms") : .init(),
                    ollama: .init(installed: lm?.kind == "ollama" && lm?.node == n.name,
                                  running: lm?.kind == "ollama" && lm?.node == n.name, managed: lm?.kind == "ollama", downloadable: true)),
                mail: .init(binary: "/usr/local/bin/orbit-mail"),
                docker: .init(available: true, version: mac ? "29.8.2" : "28.5.1"),
                jobs: appJobs.values.filter { $0.node == n.name }.sorted { $0.startedMs > $1.startedMs })
        }
    }

    mutating func putJob(_ job: AppJob) {
        var j = job
        let n = Double(max(1, j.steps.count))
        if j.state != .done {
            j.progress = j.steps.reduce(0) { acc, s in
                acc + (s.state == .done || s.state == .skipped ? 1 : s.state == .running ? (s.progress ?? 0) : 0)
            } / n
        }
        j.updatedMs = Clock.nowMs
        appJobs[j.id] = j
        emit("apps.job", node: j.node, (try? JSONValue(encoding: j)) ?? [:])
    }

    mutating func updateStep(_ id: String, _ step: String, _ change: (inout AppJob.Step) -> Void) {
        guard var j = appJobs[id], j.state == .running, let i = j.steps.firstIndex(where: { $0.id == step }) else { return }
        change(&j.steps[i])
        putJob(j)
    }

    mutating func installMailService(node: String, linux: Bool) {
        let spec = ServiceSpec(name: "mail", node: node,
                               runtime: linux ? .systemd(unit: "orbit-mail.service", user: false)
                                              : .launchd(label: "dev.orbit.mail", plist: "~/Library/LaunchAgents/dev.orbit.mail.plist"),
                               adapter: "mail", healthURL: "http://127.0.0.1:7480/v1/health",
                               description: "Orbit mail: IMAP sync, search and archive", icon: "envelope")
        services.removeAll { $0.spec.name == "mail" }
        services.append(ServiceSim(spec: spec, state: .running, detail: "1 account", cpu: 2, cpuBase: 2, mem: 180_000_000,
                                   rx: 30_000, tx: 4_000, since: Clock.nowMs / 1000, health: "ok"))
        config.services["mail"] = spec
        config.adapters["mail"] = AdapterConfig(kind: "mail", service: "mail", node: node,
                                                settings: ["base_url": "http://127.0.0.1:7480", "accounts": []])
        emit("config.changed", node: node, [:])
    }

    mutating func addMailAccount(_ email: String) {
        let id = email.lowercased().replacingOccurrences(of: "@", with: "-").components(separatedBy: ".").first ?? "mail"
        mailAccounts.removeAll { $0["id"].stringValue == id }
        mailAccounts.append(["id": .string(id), "email": .string(email), "mode": "full", "state": "backfilling",
                             "progress": ["done": 2400, "total": 48210], "counts": ["messages": 2400],
                             "last_sync_ms": .number(Double(Clock.nowMs)), "last_error": .null])
    }

    mutating func installComposeApp(_ app: AppID, node: String) {
        let port = app == .paperless ? 8000 : 3000
        let spec = ServiceSpec(name: app.rawValue, node: node,
                               runtime: .compose(file: "~/.orbit/apps/\(app.rawValue)/compose.yml", project: "orbit-\(app.rawValue)",
                                                 main: app == .paperless ? "webserver" : "zettelrobbe"),
                               webUI: "http://{host}:\(port)", adapter: app == .paperless ? "paperless" : "",
                               description: app.summary, icon: app.symbol)
        services.removeAll { $0.spec.name == app.rawValue }
        services.append(ServiceSim(spec: spec, state: .running, detail: "2 containers running", cpu: 3, cpuBase: 3, mem: 600_000_000,
                                   rx: 10_000, tx: 5_000, since: Clock.nowMs / 1000, health: "ok"))
        config.services[app.rawValue] = spec
        if app == .paperless {
            config.adapters["paperless"] = AdapterConfig(kind: "paperless", service: "paperless", node: node,
                                                         settings: ["base_url": "http://127.0.0.1:8000", "token_secret": "paperless_token"])
        }
        emit("config.changed", node: node, [:])
    }

    mutating func installLocalAI(node: String, runtime: LLMRuntime) {
        let old = localAIAdapter?.service ?? ""
        for (id, a) in config.adapters where a.kind == "lmstudio" || a.kind == "ollama" { config.adapters[id] = nil }
        if !old.isEmpty { config.services[old] = nil; services.removeAll { $0.spec.name == old } }
        let spec = ServiceSpec(name: "llm", node: node,
                               runtime: runtime == .lmstudio
                                   ? .command(start: "lms server start", stop: "lms server stop",
                                              status: "curl -sf http://127.0.0.1:1234/v1/models", logs: "", update: "")
                                   : .launchd(label: "dev.orbit.ollama", plist: "~/Library/LaunchAgents/dev.orbit.ollama.plist"),
                               adapter: "llm", healthURL: "",
                               description: "Local AI: \(runtime.title)", icon: "sparkles")
        services.append(ServiceSim(spec: spec, state: .running, detail: runtime == .lmstudio ? "server on :1234" : "ollama on :11434",
                                   cpu: 6, cpuBase: 6, mem: 18_000_000_000, rx: 20_000, tx: 30_000, since: Clock.nowMs / 1000, health: "ok"))
        config.services["llm"] = spec
        config.adapters["llm"] = AdapterConfig(kind: runtime.rawValue, service: "llm", node: node,
                                               settings: ["base_url": .string(runtime == .lmstudio ? "http://127.0.0.1:1234" : "http://127.0.0.1:11434")])
    }

    mutating func removeApp(_ app: AppID) {
        if let s = app.serviceName {
            config.services[s] = nil
            services.removeAll { $0.spec.name == s }
        }
        let ids = config.adapters.filter { app.adapterKinds.contains($0.value.kind) }
        for (id, a) in ids {
            config.adapters[id] = nil
            let svc = a.service.isEmpty ? id : a.service
            config.services[svc] = nil
            services.removeAll { $0.spec.name == svc }
        }
        if app == .mail { mailAccounts = [] }
        emit("config.changed", node: "vps", [:])
    }
}
