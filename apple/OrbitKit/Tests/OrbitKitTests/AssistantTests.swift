import Foundation
import Testing
@testable import OrbitKit
@testable import OrbitUI

@Suite("Assistant: live progress, stop, delete, transcript rendering")
struct AssistantTests {
    let backend = MockBackend(tick: false, speed: 0.01)
    var api: OrbitAPI { OrbitAPI(backend: backend, kind: .mock) }

    @Test func progressDecodes() throws {
        let p = try JSONCoding.decode(AssistantProgress.self, from: #"{"conversation_id":"c1","stage":"loading","label":"Loading qwen","tier":"work","progress":0.5,"text":""}"#)
        #expect(p.conversationID == "c1" && p.stage == "loading" && p.tier == .work && p.progress == 0.5)
        let bare = try JSONCoding.decode(AssistantProgress.self, from: #"{"conversation_id":"c1","stage":"calling","label":"Searching","intent":"mail.search","tier":null}"#)
        #expect(bare.intent == "mail.search" && bare.tier == nil && bare.text.isEmpty)
    }

    @Test func mockStreamsThenAnswers() async throws {
        let sink = EventSink()
        _ = backend.subscribe(["assistant.progress"], sink.handler())
        let conv = try await api.ask("What did I pay for electricity last year?")
        try await waitUntil { (try? await api.conversation(conv.id).status) == "done" }
        let stages = sink.events.withLock { $0.compactMap { (try? $0.payload.decode() as AssistantProgress)?.stage } }
        #expect(stages.first == "starting")
        #expect(stages.contains("calling") && stages.contains("thinking") && stages.last == "writing")
        let done = try await api.conversation(conv.id)
        let final = sink.events.withLock { $0.last }.flatMap { try? $0.payload.decode() as AssistantProgress }
        #expect(done.messages.last?.text == final?.text)
    }

    @Test func stopKeepsPartialAndDeleteRemoves() async throws {
        let slow = MockBackend(tick: false, speed: 1)
        let api = OrbitAPI(backend: slow, kind: .mock)
        let sink = EventSink()
        _ = slow.subscribe(["assistant.progress"], sink.handler())
        let conv = try await api.ask("What did I pay for electricity last year?")
        try await waitUntil(timeout: 10) {
            sink.events.withLock { $0.contains { (try? $0.payload.decode() as AssistantProgress)?.stage == "writing" } }
        }
        let stopped = try await api.cancelConversation(conv.id)
        #expect(stopped.status == "done")
        #expect(stopped.messages.last?.role == "note")
        #expect(stopped.messages.dropLast().last?.role == "assistant")
        try await api.deleteConversation(conv.id)
        await #expect(throws: OrbitError.self) { _ = try await api.conversation(conv.id) }
        #expect(try await api.conversations().allSatisfy { $0.id != conv.id })
    }

    @Test func markdownBlocks() {
        let md = """
        # Summary
        The contract **covers** theft.

        - Deductible: 300 €
        - Ends 2027
        1. First
        2) Second
        > quoted
        ```
        let x = 1
        """
        let blocks = MarkdownBlock.parse(md)
        #expect(blocks == [
            .heading(1, "Summary"),
            .paragraph("The contract **covers** theft."),
            .list([.init(marker: "•", text: "Deductible: 300 €"), .init(marker: "•", text: "Ends 2027"),
                   .init(marker: "1.", text: "First"), .init(marker: "2.", text: "Second")]),
            .quote("quoted"),
            .code("let x = 1"),   // unterminated fence while streaming
        ])
        #expect(MarkdownBlock.parse("") == [])
        #expect(MarkdownBlock.parse("#hashtag and 2024. was a year") == [.paragraph("#hashtag and 2024. was a year")])
    }

    @Test func chatGroupsByDay() {
        let now = Date(timeIntervalSince1970: 1_793_000_000)
        let cal = Calendar(identifier: .gregorian)
        func conv(_ id: String, daysAgo: Double) -> Conversation {
            Conversation(id: id, updatedMs: Int64((now.timeIntervalSince1970 - daysAgo * 86_400) * 1000))
        }
        let groups = ChatGroup.make([conv("old", daysAgo: 90), conv("now", daysAgo: 0), conv("y", daysAgo: 1), conv("w", daysAgo: 4)],
                                    now: now, calendar: cal)
        #expect(groups.map(\.title) == ["Today", "Yesterday", "Previous 7 Days", "Older"])
        #expect(groups.map { $0.items.map(\.id) } == [["now"], ["y"], ["w"], ["old"]])
    }

    @Test func transcriptGroupsSteps() {
        let c = Conversation(id: "c", status: "error", messages: [
            ChatItem(role: "user", text: "q"), ChatItem(role: "step", text: "a"), ChatItem(role: "step", text: "b"),
            ChatItem(role: "assistant", text: "failed"), ChatItem(role: "note", text: "Stopped"),
        ])
        let kinds = TranscriptBlock.make(c).map { block -> String in
            switch block.kind {
            case .user: "user"
            case .steps(let s): "steps\(s.count)"
            case .assistant(_, let failed): failed ? "failed" : "assistant"
            case .note: "note"
            }
        }
        #expect(kinds == ["user", "steps2", "failed", "note"])
    }
}

@Suite("Assistant: model picker")
struct AssistantModelTests {
    @Test func modelsAndForcedModel() async throws {
        let backend = MockBackend(tick: false, speed: 0.01)
        let api = OrbitAPI(backend: backend, kind: .mock)
        let info = try await api.assistantModels()
        #expect(info.auto.quick == "google/gemma-4-26b-a4b" && info.auto.work == "qwen/qwen3.8-27b")
        #expect(info.models.contains { $0.id == "mistralai/ministral-8b" })
        #expect(!info.models.contains { $0.id.contains("embed") })

        let conv = try await api.ask("What did I pay for electricity last year?", model: "mistralai/ministral-8b")
        #expect(conv.model == "mistralai/ministral-8b")
        try await waitUntil { (try? await api.conversation(conv.id).status) == "done" }
        #expect(try await api.conversation(conv.id).messages.last?.model == "mistralai/ministral-8b")
        // Back to Auto.
        _ = try await api.ask("And the year before?", conversationID: conv.id, model: "")
        #expect(try await api.conversation(conv.id).model == "")
    }

    @MainActor @Test func pickerStateIsPerChat() async throws {
        let app = AppModel.preview()
        let saved = app.newChatModel
        defer { app.newChatModel = saved }
        app.setChatModel("qwen/qwen3.8-27b", for: nil)
        #expect(app.chatModel(for: nil) == "qwen/qwen3.8-27b")
        app.setChatModel("", for: "c1")
        #expect(app.chatModel(for: "c1") == "")
        #expect(shortModelName("google/gemma-4-26b-a4b") == "gemma-4-26b-a4b")
    }
}
