import Foundation
import Observation
import OrbitKit
import SwiftUI
#if canImport(WidgetKit)
import WidgetKit
#endif

public enum Screen: String, Hashable, CaseIterable, Identifiable, Sendable {
    case mission, apps, assistant, tasks, approvals, audit, capture, settings
    public var id: String { rawValue }
    public var title: String {
        switch self {
        case .mission: "Mission Control"
        case .apps: "Apps"
        case .assistant: "Assistant"
        case .tasks: "Tasks"
        case .approvals: "Approvals"
        case .audit: "Audit Log"
        case .capture: "Capture"
        case .settings: "Settings"
        }
    }
    public var symbol: String {
        switch self {
        case .mission: "circle.hexagongrid"
        case .apps: "square.grid.2x2"
        case .assistant: "sparkles"
        case .tasks: "clock.arrow.2.circlepath"
        case .approvals: "checkmark.shield"
        case .audit: "list.bullet.rectangle"
        case .capture: "tray.and.arrow.down"
        case .settings: "gearshape"
        }
    }
}

public enum TopologySelection: Hashable, Sendable {
    case node(String)
    case service(String)
    case client
}

/// A point in a metrics time series.
public struct MetricPoint: Identifiable, Hashable, Sendable {
    public var ts: Date
    public var cpu: Double
    public var mem: Double
    public var rx: Double
    public var tx: Double
    public var id: Date { ts }
}

/// App-wide state. Owns the API, subscribes to events, keeps live metric histories.
@MainActor @Observable
public final class AppModel {
    public let api: OrbitAPI
    public var backendKind: BackendKind { api.kind }

    // Live state
    public var nodes: [NodeView] = []
    public var services: [ServiceState] = []
    public var glances: [Glance] = []
    public var intents: [IntentDef] = []
    public var approvals: [Approval] = []
    public var tasks: [TaskSpec] = []
    public var conversations: [Conversation] = []
    /// What each running turn is doing right now (`assistant.progress`), by conversation id.
    public var liveTurns: [String: AssistantProgress] = [:]
    /// Models for the assistant's picker (`assistant.models`).
    public var assistantModels: AssistantModels?
    /// Model for new chats ("" = Auto); remembered across launches.
    public var newChatModel: String = AppGroup.defaults.string(forKey: "assistantModel") ?? "" {
        didSet { AppGroup.defaults.set(newChatModel, forKey: "assistantModel") }
    }
    /// A model picked in an existing chat, sent with its next question.
    private var pendingModel: [String: String] = [:]
    public var conflicts: [Conflict] = []
    public var config = OrbitConfig()
    public var modelsStatus: ModelsStatus?
    public private(set) var nodeHistory: [String: [MetricPoint]] = [:]
    public private(set) var serviceHistory: [String: [MetricPoint]] = [:]
    /// Increments on every metrics sample (cheap change signal for the renderer).
    public private(set) var metricsTick = 0

    // UI state
    public var screen: Screen = .mission
    public var selection: TopologySelection?
    public var servicePath: [String] = []
    public var activeConversationID: String?
    public var showPalette = false
    public var isEnrolled: Bool
    public var banner: Banner?
    public var loaded = false
    /// Ambient mode (fullscreen dashboard) is showing.
    public var ambientPresented = false
    @ObservationIgnored public private(set) var ambient: AmbientModel!
    public var notificationsEnabled: Bool {
        didSet { AppGroup.defaults.set(notificationsEnabled, forKey: "notificationsEnabled") }
    }

    public struct Banner: Identifiable, Equatable {
        public let id = UUID()
        public var text: String
        public var isError: Bool
    }

    @ObservationIgnored private var eventTask: Task<Void, Never>?
    @ObservationIgnored private var refreshTask: Task<Void, Never>?
    @ObservationIgnored private var snapshotTask: Task<Void, Never>?
    @ObservationIgnored private var pollTask: Task<Void, Never>?
    private static let historyLength = 90

    public init(api: OrbitAPI) {
        self.api = api
        self.isEnrolled = api.isEnrolled
        self.notificationsEnabled = AppGroup.defaults.object(forKey: "notificationsEnabled") as? Bool ?? true
        self.ambient = AmbientModel(app: self)
    }

    public convenience init() {
        let (backend, kind) = BackendFactory.shared
        self.init(api: OrbitAPI(backend: backend, kind: kind))
    }

    /// Preview / test model on a private mock.
    public static func preview() -> AppModel {
        AppModel(api: OrbitAPI(backend: MockBackend(), kind: .mock))
    }

    // MARK: lifecycle

    /// Same-machine enrollment progress (shown on the welcome screen).
    public enum LocalJoin: Equatable { case idle, joining(node: String), failed(String) }
    public var localJoin: LocalJoin = .idle

    public func start() {
        guard eventTask == nil else { return }
        if !api.isEnrolled, let token = BackendFactory.devJoinToken {
            let name = BackendFactory.devDeviceName ?? "Orbit app"
            Task {
                do {
                    try await join(token: token, name: name)
                    show("Joined your Orbit as \(name)")
                } catch { report(error) }
            }
        } else if !api.isEnrolled, backendKind == .core, let invite = LocalAgent.invite() {
            Task { await joinLocalAgent(invite) }
        }
        eventTask = Task { [weak self] in
            guard let stream = self?.api.events(["*"]) else { return }
            for await ev in stream {
                guard let self else { return }
                self.handle(ev)
            }
        }
        refreshTask = Task { [weak self] in
            await self?.refreshAll()
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 15_000_000_000)
                await self?.refreshAll()
            }
        }
    }

    public func stop() {
        eventTask?.cancel(); eventTask = nil
        refreshTask?.cancel(); refreshTask = nil
        pollTask?.cancel(); pollTask = nil
    }

    public func refreshAll() async {
        isEnrolled = api.isEnrolled
        guard isEnrolled else { loaded = true; return }
        async let n = try? api.nodes()
        async let s = try? api.services()
        async let g = try? api.glances()
        async let a = try? api.approvals()
        async let t = try? api.tasks()
        async let c = try? api.conflicts()
        async let cfg = try? api.config()
        async let ms = try? api.modelsStatus()
        async let conv = try? api.conversations(limit: 30)
        async let i = try? api.intents()
        if let n = await n { nodes = n; for node in n { if let m = node.metrics { record(m) } } }
        if let s = await s { services = s }
        if let g = await g { glances = g }
        if let a = await a { approvals = a }
        if let t = await t { tasks = t }
        if let c = await c { conflicts = c }
        if let cfg = await cfg { config = cfg }
        if let ms = await ms { modelsStatus = ms }
        if let conv = await conv { mergeConversations(conv) }
        if let i = await i { intents = i }
        loaded = true
        scheduleSnapshot()
    }

    // MARK: events

    func handle(_ ev: OrbitEvent) {
        switch ev.name {
        case "metrics.sample":
            guard let m: MetricsView = try? ev.payload.decode() else { return }
            if let i = nodes.firstIndex(where: { $0.name == m.node }) { nodes[i].metrics = m }
            record(m)
            for sm in m.services {
                if let i = services.firstIndex(where: { $0.name == sm.name }) {
                    services[i].cpuPct = sm.cpuPct
                    services[i].memBytes = sm.memBytes
                }
            }
        case "orbit.service.state_changed":
            if let s: ServiceState = try? ev.payload.decode(), !s.name.isEmpty {
                if let i = services.firstIndex(where: { $0.name == s.name }) { services[i] = s } else { services.append(s) }
                scheduleSnapshot()
            } else {
                Task { await refreshServices() }
            }
        case "orbit.node.online", "orbit.node.offline":
            Task { if let n = try? await api.nodes() { nodes = n; scheduleSnapshot() } }
        case "assistant.updated":
            let id = ev.payload["conversation_id"].stringValue ?? ""
            let status = ev.payload["status"].stringValue ?? ""
            Task {
                await refreshConversation(id)
                // Cleared only after the final message is loaded, so the streamed text
                // doesn't blink out before the answer replaces it.
                if status != "thinking" && status != "waiting_model" { liveTurns[id] = nil }
            }
        case "assistant.progress":
            if let p: AssistantProgress = try? ev.payload.decode(), !p.conversationID.isEmpty,
               conversation(p.conversationID)?.isBusy != false {
                liveTurns[p.conversationID] = p
            }
        case "assistant.deleted":
            if let id = ev.payload["conversation_id"].stringValue { forget(conversation: id) }
        case "approvals.created":
            Task { await refreshApprovals() }
        case "tasks.run":
            if let run: TaskRun = try? ev.payload.decode() { lastRuns[run.taskID] = run }
        case "config.changed":
            Task {
                async let cfg = try? api.config()
                async let c = try? api.conflicts()
                async let t = try? api.tasks()
                if let cfg = await cfg { config = cfg }
                if let c = await c { conflicts = c }
                if let t = await t { tasks = t }
            }
        case "paperless.document_added":
            let title = ev.payload["title"].stringValue ?? "Document"
            show("Added to paperless: \(title)")
            Task { if let g = try? await api.glances() { glances = g } }
        case "apps.job":
            if let job: AppJob = try? ev.payload.decode(), !job.id.isEmpty { receive(job) }
        case let name where name.hasPrefix("lmstudio."):
            Task { if let g = try? await api.glances() { glances = g } }
        default:
            break
        }
    }

    public var lastRuns: [String: TaskRun] = [:]

    private func record(_ m: MetricsView) {
        metricsTick &+= 1
        let ts = Date(timeIntervalSince1970: Double(m.tsMs) / 1000)
        append(&nodeHistory[m.node, default: []], MetricPoint(ts: ts, cpu: m.cpuPct, mem: Double(m.memUsed), rx: m.netRxBps, tx: m.netTxBps))
        for s in m.services {
            append(&serviceHistory[s.name, default: []], MetricPoint(ts: ts, cpu: s.cpuPct, mem: Double(s.memBytes), rx: s.netRxBps, tx: s.netTxBps))
        }
    }

    private func append(_ series: inout [MetricPoint], _ p: MetricPoint) {
        if let last = series.last, last.ts >= p.ts { return }
        series.append(p)
        if series.count > Self.historyLength { series.removeFirst(series.count - Self.historyLength) }
    }

    // MARK: refreshers

    public func refreshServices() async {
        if let s = try? await api.services() { services = s }
    }
    public func refreshApprovals() async {
        if let a = try? await api.approvals() { approvals = a }
    }
    public func refreshTasks() async {
        if let t = try? await api.tasks() { tasks = t }
    }
    public func refreshConversation(_ id: String) async {
        guard !id.isEmpty, let c = try? await api.conversation(id) else { return }
        mergeConversations([c])
        if !c.pendingApprovals.isEmpty { await refreshApprovals() }
        if c.draftTask != nil { await refreshTasks() }
    }

    private func mergeConversations(_ list: [Conversation]) {
        for c in list {
            if let i = conversations.firstIndex(where: { $0.id == c.id }) { conversations[i] = c } else { conversations.append(c) }
            if !c.isBusy { liveTurns[c.id] = nil }
        }
        conversations.sort { $0.updatedMs > $1.updatedMs }
    }

    // MARK: derived

    public var pendingApprovals: [Approval] { approvals.filter { $0.state == .pending } }
    public func services(on node: String) -> [ServiceState] {
        services.filter { $0.node == node }.sorted { $0.name < $1.name }
    }
    public func service(_ name: String) -> ServiceState? { services.first { $0.name == name } }
    public func node(_ name: String) -> NodeView? { nodes.first { $0.name == name } }
    public func glance(for service: String) -> Glance? { glances.first { $0.service == service } }
    public func conversation(_ id: String?) -> Conversation? { id.flatMap { id in conversations.first { $0.id == id } } }
    public var anchorName: String? { nodes.first { $0.anchor }?.name }

    /// `web_ui` with `{host}` replaced by the node's first address host.
    public func webURL(for service: ServiceState) -> URL? {
        guard !service.webUI.isEmpty else { return nil }
        let host = node(service.node)?.primaryHost ?? "localhost"
        let bracketed = host.contains(":") ? "[\(host)]" : host
        return URL(string: service.webUI.replacingOccurrences(of: "{host}", with: bracketed))
    }

    // MARK: actions

    public func show(_ text: String, error: Bool = false) {
        banner = Banner(text: text, isError: error)
        let id = banner?.id
        Task {
            try? await Task.sleep(nanoseconds: 4_000_000_000)
            if banner?.id == id { banner = nil }
        }
    }

    public func report(_ error: Error) {
        show((error as? OrbitError)?.message ?? error.localizedDescription, error: true)
    }

    public func perform(_ label: String? = nil, _ body: @escaping @MainActor () async throws -> Void) {
        Task {
            do {
                try await body()
                if let label { show(label) }
            } catch {
                report(error)
            }
        }
    }

    public func serviceAction(_ name: String, _ action: String) {
        perform {
            let r = try await self.api.serviceAction(name, action)
            if !r.ok { self.show(r.message, error: true) }
            await self.refreshServices()
        }
    }

    public func decide(_ approval: Approval, approve: Bool, remember: Bool = false) {
        perform(approve ? "Approved" : "Denied") {
            let updated = try await self.api.decide(approval.id, approve: approve, remember: remember)
            if let i = self.approvals.firstIndex(where: { $0.id == updated.id }) { self.approvals[i] = updated }
            if !approval.conversationID.isEmpty { await self.refreshConversation(approval.conversationID) }
            if remember { self.config = (try? await self.api.config()) ?? self.config }
        }
    }

    /// Ask the assistant; continues the active conversation when `continueActive`.
    public func ask(_ text: String, continueActive: Bool = false) {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        screen = .assistant
        let id = continueActive ? activeConversationID : nil
        let model = id.map { pendingModel[$0] } ?? newChatModel
        perform {
            let conv = try await self.api.ask(trimmed, conversationID: id, model: model)
            if let id { self.pendingModel[id] = nil }
            self.mergeConversations([conv])
            self.activeConversationID = conv.id
            self.poll(conv.id)
        }
    }

    /// The model a chat uses ("" = Auto); `nil` id = a new chat.
    public func chatModel(for id: String?) -> String {
        guard let id else { return newChatModel }
        return pendingModel[id] ?? conversation(id)?.model ?? ""
    }

    public func setChatModel(_ model: String, for id: String?) {
        if let id { pendingModel[id] = model } else { newChatModel = model }
    }

    public func refreshAssistantModels() async {
        if let m = try? await api.assistantModels() { assistantModels = m }
    }

    /// Stop the running turn of a conversation (keeps what was written so far).
    public func stop(conversation id: String) {
        perform {
            let c = try await self.api.cancelConversation(id)
            self.mergeConversations([c])
            self.liveTurns[id] = nil
        }
    }

    public func delete(conversation id: String) {
        perform {
            try await self.api.deleteConversation(id)
            self.forget(conversation: id)
        }
    }

    private func forget(conversation id: String) {
        conversations.removeAll { $0.id == id }
        liveTurns[id] = nil
        if activeConversationID == id { activeConversationID = nil }
    }

    /// Poll `assistant.get` while a conversation is busy (events also trigger refreshes).
    public func poll(_ id: String) {
        pollTask?.cancel()
        pollTask = Task { [weak self] in
            for _ in 0..<120 {
                try? await Task.sleep(nanoseconds: 1_000_000_000)
                guard let self, !Task.isCancelled else { return }
                await self.refreshConversation(id)
                if let c = self.conversation(id), c.status == "done" || c.status == "error" { return }
            }
        }
    }

    public func arm(_ task: TaskSpec) {
        perform("Task armed") {
            _ = try await self.api.arm(task.id)
            await self.refreshTasks()
            for c in self.conversations where c.draftTask?.id == task.id { await self.refreshConversation(c.id) }
        }
    }

    public func setTask(_ task: TaskSpec, paused: Bool) {
        perform(paused ? "Task paused" : "Task resumed") {
            _ = paused ? try await self.api.pause(task.id) : try await self.api.resume(task.id)
            await self.refreshTasks()
        }
    }

    public func deleteTask(_ task: TaskSpec) {
        perform("Task deleted") {
            try await self.api.deleteTask(task.id)
            await self.refreshTasks()
            for c in self.conversations where c.draftTask?.id == task.id { await self.refreshConversation(c.id) }
        }
    }

    public func updateTask(_ task: TaskSpec) {
        perform("Task saved") {
            _ = try await self.api.update(task)
            await self.refreshTasks()
        }
    }

    public func resolve(_ conflict: Conflict, with value: JSONValue) {
        perform("Conflict resolved") {
            try await self.api.resolve(path: conflict.path, value: value)
            self.conflicts = try await self.api.conflicts()
            self.config = try await self.api.config()
        }
    }

    public func capture(filename: String, data: Data, title: String? = nil, tags: [String] = []) {
        perform("Sent “\(filename)” to paperless") {
            _ = try await self.api.capture(filename: filename, data: data, title: title, tags: tags)
        }
    }

    /// Joins via the agent on this Mac. Retries with "Name (2)" etc. if the name is taken
    /// (e.g. a previous install of the app was enrolled under it).
    public func joinLocalAgent(_ invite: LocalAgent.Invite, name base: String = EnrollmentForm.defaultName) async {
        localJoin = .joining(node: invite.node)
        for attempt in 1...4 {
            let name = attempt == 1 ? base : "\(base) (\(attempt))"
            do {
                try await join(token: invite.token, name: name)
                localJoin = .idle
                show("Connected to \(invite.node) on this Mac as \(name)")
                return
            } catch let e as OrbitError where e.code == .conflict {
                continue
            } catch {
                LocalAgent.note("joining \(invite.node) as \(name) failed: \(error)")
                localJoin = .failed(error.localizedDescription)
                return
            }
        }
        localJoin = .failed("Another device already uses the name “\(base)”. Enter a different name below.")
    }

    public func join(token: String, name: String) async throws {
        try await api.join(token: token, deviceName: name)
        isEnrolled = api.isEnrolled
        await refreshAll()
    }

    public func registerPush(token: Data) {
        #if DEBUG
        let production = false
        #else
        let production = true
        #endif
        Task { try? await api.registerPush(token: token, production: production) }
    }

    // MARK: navigation / deep links

    /// Handles `orbit://` deep links and notification `url`s.
    public func open(_ url: URL) -> Bool {
        guard url.scheme == "orbit" else { return false }
        let parts = url.pathComponents.filter { $0 != "/" }
        switch url.host {
        case "service":
            if let name = parts.first { screen = .mission; selection = .service(name); servicePath = [name] }
        case "node":
            if let name = parts.first { screen = .mission; selection = .node(name) }
        case "assistant":
            screen = .assistant
            if let id = parts.first { activeConversationID = id; Task { await refreshConversation(id) } }
        case "tasks": screen = .tasks; selectedTaskID = parts.first
        case "apps": screen = .apps; selectedApp = parts.first.flatMap { AppID(rawValue: $0) }
        case "approvals": screen = .approvals
        case "audit": screen = .audit
        case "capture": screen = .capture
        case "settings": screen = .settings
        case "ask":
            if let q = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems?.first(where: { $0.name == "q" })?.value {
                ask(q)
            } else { screen = .assistant }
        default: screen = .mission
        }
        return true
    }

    public var selectedTaskID: String?

    // Apps (see AppModel+Apps.swift)
    /// `apps.list`: what each online node has (runtimes, orbit-mail) and its jobs.
    public var nodeApps: [NodeApps] = []
    /// Install jobs by id, live from `apps.job` events.
    public var jobs: [String: AppJob] = [:]
    public var selectedApp: AppID?
    /// Install sheet shown on the Apps tab.
    public var installSheet: AppID?
    @ObservationIgnored let installNotifier = InstallNotifier()

    // MARK: widget snapshot

    private func scheduleSnapshot() {
        snapshotTask?.cancel()
        snapshotTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: 1_500_000_000)
            guard let self, !Task.isCancelled else { return }
            self.writeSnapshot()
        }
    }

    public func writeSnapshot() {
        let snap = WidgetSnapshot(
            updatedMs: Clock.nowMs,
            nodes: nodes.map { n in
                let svcs = services(on: n.name)
                return .init(name: n.name, online: n.online, anchor: n.anchor, cpuPct: n.metrics?.cpuPct ?? 0,
                             memFraction: n.metrics?.memFraction ?? 0,
                             servicesRunning: svcs.filter { $0.state == .running }.count, servicesTotal: svcs.count,
                             failing: svcs.filter { $0.state == .failed }.map(\.name))
            },
            pendingApprovals: pendingApprovals.count,
            armedTasks: tasks.filter { $0.state == .armed }.count)
        let old = WidgetSnapshot.load()
        try? snap.save()
        #if canImport(WidgetKit)
        func key(_ s: WidgetSnapshot?) -> String {
            guard let s else { return "" }
            return s.nodes.map { "\($0.name):\($0.online):\($0.servicesRunning)/\($0.servicesTotal):\($0.failing)" }.joined()
                + "|\(s.pendingApprovals)|\(s.armedTasks)"
        }
        // Reload only on meaningful changes (WidgetKit budgets reloads); metrics are refreshed by the timeline.
        if key(old) != key(snap) {
            WidgetCenter.shared.reloadAllTimelines()
        }
        #endif
    }
}
