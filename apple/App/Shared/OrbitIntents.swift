import AppIntents
import Foundation
import OrbitKit
import UniformTypeIdentifiers

/// API for intents: the process-wide backend (same instance the app uses).
private var intentAPI: OrbitAPI {
    let (backend, kind) = BackendFactory.shared
    return OrbitAPI(backend: backend, kind: kind)
}

// MARK: - Ask Orbit

struct AskOrbitIntent: AppIntent {
    static let title: LocalizedStringResource = "Ask Orbit"
    static let description = IntentDescription("Ask your Orbit assistant a question or set up a “tell me when…” task.")

    @Parameter(title: "Request", requestValueDialog: "What do you want to ask Orbit?")
    var text: String

    static var parameterSummary: some ParameterSummary { Summary("Ask Orbit \(\.$text)") }

    func perform() async throws -> some IntentResult & ReturnsValue<String> & ProvidesDialog {
        let api = intentAPI
        var conv = try await api.ask(text)
        let deadline = Date().addingTimeInterval(25)
        while conv.isBusy && Date() < deadline {
            try await Task.sleep(nanoseconds: 700_000_000)
            conv = try await api.conversation(conv.id)
        }
        let answer: String
        switch conv.status {
        case "waiting_approval": answer = "Orbit needs your approval in the app before it can continue."
        case "done":
            if let draft = conv.draftTask {
                answer = "I drafted a standing task: \(draft.title). Open Orbit to arm it."
            } else {
                answer = conv.messages.last { $0.role == "assistant" }?.text
                    .replacingOccurrences(of: "**", with: "") ?? "Done."
            }
        case "error": answer = conv.messages.last?.text ?? "Something went wrong."
        default: answer = "Orbit is still working on it — check the app for the answer."
        }
        return .result(value: answer, dialog: IntentDialog(stringLiteral: answer))
    }
}

// MARK: - Capture to Paperless

struct CaptureToPaperlessIntent: AppIntent {
    static let title: LocalizedStringResource = "Capture to Paperless"
    static let description = IntentDescription("Send a PDF, image or file to paperless-ngx in your Orbit.")

    @Parameter(title: "File", supportedContentTypes: [.pdf, .image, .data])
    var file: IntentFile

    @Parameter(title: "Title")
    var title: String?

    @Parameter(title: "Tags", default: [])
    var tags: [String]

    static var parameterSummary: some ParameterSummary { Summary("Capture \(\.$file) to Paperless") }

    func perform() async throws -> some IntentResult & ProvidesDialog {
        let name = file.filename.isEmpty ? "capture.pdf" : file.filename
        _ = try await intentAPI.capture(filename: name, data: file.data, title: title, tags: tags)
        return .result(dialog: "Sent \(name) to paperless.")
    }
}

// MARK: - Services

struct ServiceEntity: AppEntity {
    static let typeDisplayRepresentation: TypeDisplayRepresentation = "Service"
    static let defaultQuery = ServiceQuery()

    let id: String
    let node: String
    let state: String

    var displayRepresentation: DisplayRepresentation {
        DisplayRepresentation(title: "\(id)", subtitle: "\(state) on \(node)")
    }
}

struct ServiceQuery: EntityStringQuery {
    func entities(for identifiers: [String]) async throws -> [ServiceEntity] {
        try await all().filter { identifiers.contains($0.id) }
    }
    func entities(matching string: String) async throws -> [ServiceEntity] {
        try await all().filter { $0.id.localizedCaseInsensitiveContains(string) }
    }
    func suggestedEntities() async throws -> [ServiceEntity] { try await all() }

    private func all() async throws -> [ServiceEntity] {
        try await intentAPI.services().map { ServiceEntity(id: $0.name, node: $0.node, state: $0.state.rawValue) }
    }
}

struct StartServiceIntent: AppIntent {
    static let title: LocalizedStringResource = "Start Service"
    static let description = IntentDescription("Start a service in your Orbit.")
    @Parameter(title: "Service") var service: ServiceEntity
    static var parameterSummary: some ParameterSummary { Summary("Start \(\.$service)") }

    func perform() async throws -> some IntentResult & ProvidesDialog {
        let r = try await intentAPI.serviceAction(service.id, "start")
        return .result(dialog: IntentDialog(stringLiteral: r.ok ? "Starting \(service.id) on \(service.node)." : r.message))
    }
}

struct StopServiceIntent: AppIntent {
    static let title: LocalizedStringResource = "Stop Service"
    static let description = IntentDescription("Stop a service in your Orbit.")
    @Parameter(title: "Service") var service: ServiceEntity
    static var parameterSummary: some ParameterSummary { Summary("Stop \(\.$service)") }

    func perform() async throws -> some IntentResult & ProvidesDialog {
        try await requestConfirmation(actionName: .go, dialog: IntentDialog(stringLiteral: "Stop \(service.id) on \(service.node)?"))
        let r = try await intentAPI.serviceAction(service.id, "stop")
        return .result(dialog: IntentDialog(stringLiteral: r.ok ? "Stopping \(service.id)." : r.message))
    }
}

// MARK: - Siri / Shortcuts

struct OrbitShortcuts: AppShortcutsProvider {
    static var appShortcuts: [AppShortcut] {
        AppShortcut(intent: AskOrbitIntent(), phrases: ["Ask \(.applicationName)", "Ask \(.applicationName) something"],
                    shortTitle: "Ask Orbit", systemImageName: "sparkles")
        AppShortcut(intent: CaptureToPaperlessIntent(), phrases: ["Capture to \(.applicationName)", "Send to Paperless with \(.applicationName)"],
                    shortTitle: "Capture", systemImageName: "tray.and.arrow.down")
        AppShortcut(intent: StartServiceIntent(), phrases: ["Start \(\.$service) with \(.applicationName)", "Start a service in \(.applicationName)"],
                    shortTitle: "Start Service", systemImageName: "play.circle")
        AppShortcut(intent: StopServiceIntent(), phrases: ["Stop \(\.$service) with \(.applicationName)", "Stop a service in \(.applicationName)"],
                    shortTitle: "Stop Service", systemImageName: "stop.circle")
    }
}
