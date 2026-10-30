import Foundation
import OrbitKit

/// Apps tab state: installed apps derived from the config, node probes, install jobs.
extension AppModel {
    /// The adapter that makes `app` installed (Mail: kind `mail`; Local AI: `lmstudio`/`ollama`).
    public func adapter(for app: AppID) -> (id: String, config: AdapterConfig)? {
        config.adapters
            .filter { app.adapterKinds.contains($0.value.kind) }
            .sorted { ($0.key == app.rawValue ? 0 : 1, $0.key) < ($1.key == app.rawValue ? 0 : 1, $1.key) }
            .first
            .map { ($0.key, $0.value) }
    }

    public func isInstalled(_ app: AppID) -> Bool {
        if let s = app.serviceName { return config.services[s] != nil }
        return adapter(for: app) != nil
    }

    /// Service backing an installed app.
    public func appService(_ app: AppID) -> ServiceState? {
        if let s = app.serviceName { return service(s) }
        guard let a = adapter(for: app) else { return nil }
        let name = a.config.service.isEmpty ? a.id : a.config.service
        return service(name)
    }

    /// Node an installed app runs on.
    public func appNode(_ app: AppID) -> String? {
        if let s = app.serviceName { return config.services[s]?.node }
        guard let a = adapter(for: app) else { return nil }
        if !a.config.node.isEmpty { return a.config.node }
        return config.services[a.config.service]?.node
    }

    public var localAIRuntime: LLMRuntime? {
        adapter(for: .llm).flatMap { LLMRuntime(rawValue: $0.config.kind) }
    }

    /// The newest job for `app` (running first).
    public func job(for app: AppID) -> AppJob? {
        let all = jobs.values.filter { $0.app == app }
        return all.first { !$0.state.finished } ?? all.max { $0.updatedMs < $1.updatedMs }
    }

    public func probe(_ node: String) -> NodeApps? { nodeApps.first { $0.node == node } }

    public func refreshApps() async {
        guard let list = try? await api.apps() else { return }
        nodeApps = list
        for j in list.flatMap(\.jobs) where (jobs[j.id]?.updatedMs ?? 0) <= j.updatedMs { jobs[j.id] = j }
    }

    /// An `apps.job` update (event or a call result).
    func receive(_ job: AppJob) {
        let previous = jobs[job.id]
        if let previous, previous.updatedMs > job.updatedMs { return }
        jobs[job.id] = job
        if notificationsEnabled { installNotifier.update(job) }
        if job.state.finished && previous?.state.finished != true {
            Task {
                if let cfg = try? await api.config() { config = cfg }
                await refreshServices()
                await refreshApps()
                if let ms = try? await api.modelsStatus() { modelsStatus = ms }
            }
        }
    }

    // MARK: actions

    @discardableResult
    public func installMail(node: String, account: MailAccountInput?) async -> AppJob? {
        await start { try await self.api.installMail(node: node, account: account) }
    }

    @discardableResult
    public func installLocalAI(node: String, runtime: LLMRuntime, quick: String, work: String) async -> AppJob? {
        await start { try await self.api.installLocalAI(node: node, runtime: runtime, quick: quick, work: work) }
    }

    @discardableResult
    public func installPaperless(node: String, _ input: PaperlessInput) async -> AppJob? {
        await start { try await self.api.installPaperless(node: node, input) }
    }

    @discardableResult
    public func installZettelrobbe(node: String) async -> AppJob? {
        await start { try await self.api.installZettelrobbe(node: node) }
    }

    @discardableResult
    public func addMailAccount(_ account: MailAccountInput) async -> AppJob? {
        await start { try await self.api.addMailAccount(account) }
    }

    @discardableResult
    public func setModels(quick: String, work: String) async -> AppJob? {
        await start { try await self.api.setModels(quick: quick, work: work) }
    }

    public func cancel(_ job: AppJob) async {
        do { try await api.cancelJob(job) } catch { report(error) }
    }

    public func remove(_ app: AppID) async {
        do {
            try await api.removeApp(app)
            show("Removed \(app.title)")
            if let cfg = try? await api.config() { config = cfg }
            await refreshServices()
            await refreshApps()
        } catch { report(error) }
    }

    private func start(_ call: @escaping () async throws -> AppJob) async -> AppJob? {
        do {
            let job = try await call()
            receive(job)
            return job
        } catch {
            report(error)
            return nil
        }
    }
}
