import Foundation
import Synchronization
import Testing
@testable import OrbitKit

/// Collects events delivered by a backend subscription.
final class EventSink: Sendable {
    let events = Mutex<[OrbitEvent]>([])
    func handler() -> @Sendable (String) -> Void {
        { json in
            if let ev = try? JSONCoding.decode(OrbitEvent.self, from: json) { self.events.withLock { $0.append(ev) } }
        }
    }
    func names() -> [String] { events.withLock { $0.map(\.name) } }
}

func waitUntil(timeout: Double = 5, _ condition: @Sendable () async throws -> Bool) async throws {
    let deadline = Date().addingTimeInterval(timeout)
    while Date() < deadline {
        if try await condition() { return }
        try await Task.sleep(nanoseconds: 20_000_000)
    }
    Issue.record("timed out waiting for condition")
}

@Suite("MockBackend + OrbitAPI flows")
struct MockBackendTests {
    let backend = MockBackend(tick: false, speed: 0.02)
    var api: OrbitAPI { OrbitAPI(backend: backend, kind: .mock) }

    @Test func nodesServicesAndMetrics() async throws {
        let nodes = try await api.nodes()
        #expect(Set(nodes.map(\.name)) == ["luma", "vps"])
        #expect(nodes.first { $0.anchor }?.name == "vps")
        #expect(nodes.allSatisfy { $0.metrics != nil })
        let services = try await api.services()
        #expect(services.contains { $0.name == "paperless" && $0.adapter == "paperless" && $0.state == .running })
        #expect(services.contains { $0.name == "lmstudio" && $0.node == "luma" })
        #expect(services.contains { $0.state == .failed })

        let sink = EventSink()
        let id = backend.subscribe(["metrics.sample"], sink.handler())
        backend.advance()
        #expect(sink.names().filter { $0 == "metrics.sample" }.count == 2)
        let sample: MetricsView = try sink.events.withLock { $0[0] }.payload.decode()
        #expect(sample.memTotal > 0 && sample.cpuPct > 0)
        backend.unsubscribe(id)
        backend.advance()
        #expect(sink.names().count == 2)
    }

    @Test func serviceStopStartTransitions() async throws {
        let sink = EventSink()
        _ = backend.subscribe(["orbit.service.*"], sink.handler())
        let r = try await api.serviceAction("paperless", "stop")
        #expect(r.ok)
        try await waitUntil { try await api.services().first { $0.name == "paperless" }?.state == .stopped }
        #expect(try await api.config().services["paperless"]?.desired == .stopped)
        _ = try await api.serviceAction("paperless", "start")
        #expect(try await api.services().first { $0.name == "paperless" }?.state == .starting)
        try await waitUntil { try await api.services().first { $0.name == "paperless" }?.state == .running }
        #expect(sink.names().count >= 4)
        let logs = try await api.logs("paperless", lines: 5)
        #expect(logs.count == 5)
        await #expect(throws: OrbitError.self) { try await api.serviceAction("nope", "start") }
    }

    @Test func searchAndIntents() async throws {
        let hits = try await api.search("strom")
        #expect(hits.first?.kind == "document")
        #expect(hits.first?.title.contains("Strom") == true)
        let svc = try await api.search("paperless")
        #expect(svc.contains { $0.kind == "service" && $0.url == "http://100.88.3.17:8000" })
        let intents = try await api.intents()
        #expect(intents.contains { $0.name == "paperless.search" })
        #expect(!intents.contains { $0.internal })
        let docs = try await api.paperlessSearch("rechnung")
        #expect(docs.count > 0 && docs.documents.count == docs.count)
        let models = try await api.lmstudioModels()
        #expect(models.contains { $0.loaded })
        _ = try await api.invoke("lmstudio.load_model", ["model": "qwen/qwen3.8-27b"])
        #expect(try await api.lmstudioModels().first { $0.key == "qwen/qwen3.8-27b" }?.loaded == true)
    }

    @Test func assistantAnswersWithLinks() async throws {
        let sink = EventSink()
        _ = backend.subscribe(["assistant.updated"], sink.handler())
        let c = try await api.ask("What did I pay for electricity last year?")
        #expect(c.status == "thinking")
        #expect(c.messages.first?.role == "user")
        try await waitUntil { try await api.conversation(c.id).status == "done" }
        let done = try await api.conversation(c.id)
        #expect(done.messages.contains { $0.role == "step" && $0.intent == "paperless.search" })
        let answer = try #require(done.messages.last)
        #expect(answer.role == "assistant")
        #expect(!answer.links.isEmpty)
        #expect(sink.names().count >= 3)
        #expect(try await api.conversations().first?.id == c.id)
    }

    @Test func assistantStandingTaskDraftAndArm() async throws {
        let c = try await api.ask("Tell me when the Steuerbescheid arrives")
        try await waitUntil { try await api.conversation(c.id).draftTask != nil }
        let draft = try #require(try await api.conversation(c.id).draftTask)
        #expect(draft.state == .draft)
        #expect(!draft.explanation.isEmpty)
        let armed = try await api.arm(draft.id)
        #expect(armed.state == .armed)
        #expect(try await api.tasks().first { $0.id == draft.id }?.state == .armed)
        #expect(try await api.conversation(c.id).draftTask?.state == .armed)
        var edited = armed
        edited.trigger = .interval(everySecs: 600)
        let updated = try await api.update(edited)
        #expect(updated.trigger == .interval(everySecs: 600))
        _ = try await api.pause(draft.id)
        try await api.deleteTask(draft.id)
        #expect(try await api.tasks().contains { $0.id == draft.id } == false)
    }

    @Test func assistantApprovalFlow() async throws {
        let c = try await api.ask("Please restart syncthing")
        try await waitUntil { try await api.conversation(c.id).status == "waiting_approval" }
        let conv = try await api.conversation(c.id)
        let aprID = try #require(conv.pendingApprovals.first)
        let pending = try await api.approvals(state: .pending)
        #expect(pending.contains { $0.id == aprID && $0.permission == .write })
        let decided = try await api.decide(aprID, approve: true, remember: true)
        #expect(decided.state == .approved)
        try await waitUntil { try await api.conversation(c.id).status == "done" }
        #expect(try await api.config().grants.values.contains { $0.intent == "orbit.service.restart" })
        #expect(try await api.audit(limit: 5).contains { $0.approvalID == aprID })
        await #expect(throws: OrbitError.self) { try await api.decide(aprID, approve: false) }
    }

    @Test func configConflictsResolveAndHistory() async throws {
        let conflicts = try await api.conflicts()
        let c = try #require(conflicts.first)
        #expect(c.candidates.count == 2)
        try await api.resolve(path: c.path, value: "running")
        #expect(try await api.conflicts().isEmpty)
        #expect(try await api.config().services["uptime-kuma"]?.desired == .running)
        #expect(try await api.history(limit: 1).first?.message.contains("resolve") == true)
        try await api.editConfig(ConfigEdit(ops: [.set(path: ["models", "work_idle_unload_secs"], value: 300)], message: "idle 5m"))
        #expect(try await api.config().models.workIdleUnloadSecs == 300)
    }

    @Test func captureEmitsDocumentAdded() async throws {
        let sink = EventSink()
        _ = backend.subscribe(["paperless.*"], sink.handler())
        let r = try await api.capture(filename: "scan.pdf", data: Data("%PDF-1.7 test".utf8), title: "Scan", tags: ["inbox"])
        #expect(!r.taskID.isEmpty)
        try await waitUntil { sink.names().contains("paperless.document_added") }
        #expect(try await api.paperlessSearch("scan").documents.contains { $0.title == "Scan" })
    }

    @Test func enrollmentAndErrors() async throws {
        let fresh = MockBackend(enrolled: false, tick: false, speed: 0.02)
        let api = OrbitAPI(backend: fresh, kind: .mock)
        #expect(!fresh.isEnrolled)
        do {
            _ = try await api.nodes()
            Issue.record("expected unauthenticated")
        } catch let e as OrbitError {
            #expect(e.code == .unauthenticated)
        }
        await #expect(throws: OrbitError.self) { try await api.join(token: "x", deviceName: "Test") }
        try await api.join(token: "orbit1-test-token-123", deviceName: "Test Mac")
        #expect(fresh.isEnrolled)
        #expect(try await api.nodes().count == 2)
        let unknown = await #expect(throws: OrbitError.self) { _ = try await fresh.call("nope.method", "{}") }
        #expect(unknown?.code == .notFound)
    }

    @Test func eventsAsyncStream() async throws {
        let stream = api.events(["metrics.sample"])
        let backend = self.backend
        Task {
            try? await Task.sleep(nanoseconds: 50_000_000)
            backend.advance()
        }
        var got: OrbitEvent?
        for await ev in stream { got = ev; break }
        #expect(got?.name == "metrics.sample")
    }
}
