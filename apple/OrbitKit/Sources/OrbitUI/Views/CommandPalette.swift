import OrbitKit
import SwiftUI

/// ⌘K palette: intents, services and `search` hits as you type, plus "Ask Orbit".
public struct CommandPaletteView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @Environment(\.openURL) private var openURL
    @State private var query = ""
    @State private var hits: [SearchHit] = []
    @State private var searching = false
    @State private var runIntent: IntentDef?
    @State private var highlighted = 0
    @FocusState private var focused: Bool

    public init() {}

    enum Row: Identifiable {
        case ask(String)
        case intent(IntentDef)
        case service(ServiceState)
        case hit(SearchHit)
        var id: String {
            switch self {
            case .ask: "ask"
            case .intent(let i): "i:" + i.id
            case .service(let s): "s:" + s.name
            case .hit(let h): "h:" + h.id
            }
        }
    }

    private var matchingIntents: [IntentDef] {
        let q = query.lowercased()
        var seen = Set<String>()
        return model.intents.filter { i in
            guard !i.internal, seen.insert(i.name).inserted else { return false }
            return q.isEmpty || i.name.contains(q) || i.title.lowercased().contains(q) || i.description.lowercased().contains(q)
        }
        .prefix(q.isEmpty ? 6 : 8).map { $0 }
    }

    private var matchingServices: [ServiceState] {
        let q = query.lowercased()
        guard !q.isEmpty else { return [] }
        return model.services.filter { $0.name.contains(q) }
    }

    private var rows: [Row] {
        var r: [Row] = []
        let q = query.trimmingCharacters(in: .whitespaces)
        if !q.isEmpty { r.append(.ask(q)) }
        r += matchingServices.map(Row.service)
        r += matchingIntents.map(Row.intent)
        r += hits.filter { $0.kind != "service" }.map(Row.hit)
        return r
    }

    public var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 10) {
                Image(systemName: "sparkle.magnifyingglass").font(.title3).foregroundStyle(OrbitTheme.accent)
                TextField("Search, run an intent, or ask Orbit…", text: $query)
                    .textFieldStyle(.plain)
                    .font(.title3)
                    .focused($focused)
                    .onSubmit { activate(highlighted) }
                    #if os(iOS)
                    .submitLabel(.go)
                    #endif
                if searching { ProgressView().controlSize(.small) }
                #if os(macOS)
                Text("esc").font(.caption.monospaced()).foregroundStyle(.tertiary)
                #endif
            }
            .padding(16)
            Divider()
            ScrollViewReader { proxy in
                List {
                    ForEach(Array(rows.enumerated()), id: \.element.id) { i, row in
                        Button { activate(i) } label: { rowView(row) }
                            .buttonStyle(.plain)
                            .listRowBackground(i == highlighted ? OrbitTheme.accent.opacity(0.18) : Color.clear)
                            .id(i)
                    }
                }
                .listStyle(.plain)
                .scrollContentBackground(.hidden)
                .onChange(of: highlighted) { _, h in proxy.scrollTo(h) }
            }
        }
        #if os(macOS)
        .frame(width: 640, height: 440)
        .onKeyPress(.downArrow) { highlighted = min(rows.count - 1, highlighted + 1); return .handled }
        .onKeyPress(.upArrow) { highlighted = max(0, highlighted - 1); return .handled }
        .onKeyPress(.escape) { dismiss(); return .handled }
        #endif
        .background(.regularMaterial)
        .onAppear { focused = true }
        .task(id: query) {
            highlighted = 0
            let q = query.trimmingCharacters(in: .whitespaces)
            guard q.count >= 2 else { hits = []; return }
            try? await Task.sleep(nanoseconds: 220_000_000)   // debounce
            guard !Task.isCancelled else { return }
            searching = true
            hits = (try? await model.api.search(q, limit: 12)) ?? []
            searching = false
        }
        .sheet(item: $runIntent) { intent in
            IntentRunnerView(intent: intent)
                #if os(macOS)
                .frame(minWidth: 460, minHeight: 360)
                #endif
        }
    }

    @ViewBuilder
    private func rowView(_ row: Row) -> some View {
        switch row {
        case .ask(let q):
            paletteRow("sparkles", .purple, "Ask Orbit: \(q)", "Send to the assistant", trailing: "↩")
        case .intent(let i):
            paletteRow("bolt.fill", OrbitTheme.color(i.permission), i.title, i.name + (i.description.isEmpty ? "" : " — \(i.description)"),
                       badge: i.permission)
        case .service(let s):
            HStack(spacing: 12) {
                StateDot(s.state).frame(width: 26)
                VStack(alignment: .leading) {
                    Text(s.name).font(.body.weight(.medium))
                    Text("\(s.state.rawValue) on \(s.node)").font(.caption).foregroundStyle(.secondary)
                }
                Spacer()
                Text("service").font(.caption2).foregroundStyle(.tertiary)
            }
            .padding(.vertical, 4)
        case .hit(let h):
            paletteRow(symbol(for: h.kind), .blue, h.title, h.snippet, trailing: h.kind)
        }
    }

    private func paletteRow(_ symbol: String, _ tint: Color, _ title: String, _ subtitle: String, trailing: String? = nil,
                            badge: Permission? = nil) -> some View {
        HStack(spacing: 12) {
            Image(systemName: symbol).foregroundStyle(tint).frame(width: 26)
            VStack(alignment: .leading, spacing: 2) {
                Text(title).font(.body.weight(.medium)).lineLimit(1)
                Text(subtitle).font(.caption).foregroundStyle(.secondary).lineLimit(1)
            }
            Spacer()
            if let badge { PermissionBadge(badge) }
            if let trailing { Text(trailing).font(.caption2).foregroundStyle(.tertiary) }
        }
        .padding(.vertical, 4)
        .contentShape(Rectangle())
    }

    private func symbol(for kind: String) -> String {
        switch kind {
        case "document": "doc.text"
        case "model": "brain"
        case "task": "clock.arrow.2.circlepath"
        case "intent": "bolt"
        default: "magnifyingglass"
        }
    }

    private func activate(_ index: Int) {
        guard rows.indices.contains(index) else { return }
        switch rows[index] {
        case .ask(let q):
            dismiss()
            model.ask(q)
        case .intent(let i):
            runIntent = i
        case .service(let s):
            dismiss()
            model.screen = .mission
            model.selection = .service(s.name)
        case .hit(let h):
            dismiss()
            if let url = URL(string: h.url), !h.url.isEmpty {
                if !model.open(url) { openURL(url) }
            } else if !h.openIntent.isEmpty, let def = model.intents.first(where: { $0.name == h.openIntent }) {
                runIntent = def
            } else if !h.service.isEmpty {
                model.screen = .mission
                model.selection = .service(h.service)
            }
        }
    }
}

/// Runs one intent with a form generated from its JSON Schema.
public struct IntentRunnerView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    let intent: IntentDef
    @State private var values: [String: JSONValue] = [:]
    @State private var output: JSONValue?
    @State private var error: String?
    @State private var running = false

    public init(intent: IntentDef) { self.intent = intent }

    public var body: some View {
        NavigationStack {
            Form {
                Section {
                    HStack {
                        Text(intent.name).font(.callout.monospaced())
                        Spacer()
                        PermissionBadge(intent.permission)
                    }
                    if !intent.description.isEmpty { Text(intent.description).foregroundStyle(.secondary) }
                    if !intent.node.isEmpty { LabeledContent("Node", value: intent.node) }
                }
                SchemaForm(schema: intent.inputSchema, values: $values)
                if let output {
                    Section("Result") { JSONText(output) }
                }
                if let error {
                    Section { Label(error, systemImage: "exclamationmark.triangle").foregroundStyle(.red) }
                }
            }
            .formStyle(.grouped)
            .navigationTitle(intent.title)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Close") { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button { run() } label: {
                        if running { ProgressView().controlSize(.small) } else { Text("Run") }
                    }
                    .disabled(running || !SchemaForm.isComplete(intent.inputSchema, values))
                    .keyboardShortcut(.return, modifiers: .command)
                }
            }
        }
        .onAppear { values = SchemaForm.defaults(intent.inputSchema) }
    }

    private func run() {
        running = true
        error = nil
        Task {
            defer { running = false }
            do {
                output = try await model.api.invoke(intent.name, .object(values))
            } catch {
                self.error = (error as? OrbitError)?.message ?? error.localizedDescription
            }
        }
    }
}

/// Auto-generated form for a JSON Schema object (string/number/integer/boolean/enum/array of strings).
public struct SchemaForm: View {
    let schema: JSONValue
    @Binding var values: [String: JSONValue]

    public init(schema: JSONValue, values: Binding<[String: JSONValue]>) {
        self.schema = schema
        self._values = values
    }

    static func properties(_ schema: JSONValue) -> [(String, JSONValue)] {
        (schema["properties"].objectValue ?? [:]).sorted { a, b in
            let req = Set(required(schema))
            if req.contains(a.key) != req.contains(b.key) { return req.contains(a.key) }
            return a.key < b.key
        }.map { ($0.key, $0.value) }
    }

    static func required(_ schema: JSONValue) -> [String] { schema["required"].arrayValue?.compactMap(\.stringValue) ?? [] }

    static func defaults(_ schema: JSONValue) -> [String: JSONValue] {
        var out: [String: JSONValue] = [:]
        for (k, p) in properties(schema) where !p["default"].isNull { out[k] = p["default"] }
        return out
    }

    static func isComplete(_ schema: JSONValue, _ values: [String: JSONValue]) -> Bool {
        required(schema).allSatisfy { k in
            guard let v = values[k] else { return false }
            if case .string(let s) = v { return !s.isEmpty }
            return !v.isNull
        }
    }

    public var body: some View {
        let props = Self.properties(schema)
        if props.isEmpty {
            Section { Text("No input needed.").foregroundStyle(.secondary) }
        } else {
            Section("Input") {
                ForEach(props, id: \.0) { key, prop in
                    field(key, prop, required: Self.required(schema).contains(key))
                }
            }
        }
    }

    @ViewBuilder
    private func field(_ key: String, _ prop: JSONValue, required: Bool) -> some View {
        let title = (prop["title"].stringValue ?? key.replacingOccurrences(of: "_", with: " ").capitalized) + (required ? " *" : "")
        let type = prop["type"].stringValue ?? "string"
        VStack(alignment: .leading, spacing: 2) {
            if let options = prop["enum"].arrayValue {
                Picker(title, selection: Binding(get: { values[key] ?? .null }, set: { values[key] = $0 })) {
                    Text("—").tag(JSONValue.null)
                    ForEach(options, id: \.self) { o in Text(o.displayString).tag(o) }
                }
            } else {
                switch type {
                case "boolean":
                    Toggle(title, isOn: Binding(get: { values[key]?.boolValue ?? false }, set: { values[key] = .bool($0) }))
                case "integer", "number":
                    TextField(title, text: Binding(
                        get: { values[key]?.doubleValue.map { type == "integer" ? String(Int($0)) : String($0) } ?? "" },
                        set: { s in values[key] = Double(s).map { .number(type == "integer" ? $0.rounded() : $0) } ?? .null }))
                        #if os(iOS)
                        .keyboardType(type == "integer" ? .numberPad : .decimalPad)
                        #endif
                case "array":
                    TextField(title + " (comma separated)", text: Binding(
                        get: { values[key]?.arrayValue?.compactMap(\.stringValue).joined(separator: ", ") ?? "" },
                        set: { s in
                            values[key] = .array(s.split(separator: ",").map { .string($0.trimmingCharacters(in: .whitespaces)) }.filter { $0 != "" })
                        }))
                default:
                    TextField(title, text: Binding(get: { values[key]?.stringValue ?? "" }, set: { values[key] = .string($0) }))
                        #if os(iOS)
                        .textInputAutocapitalization(.never)
                        .keyboardType(prop["format"].stringValue == "uri" ? .URL : .default)
                        #endif
                        .autocorrectionDisabled()
                }
            }
            if let d = prop["description"].stringValue { Text(d).font(.caption).foregroundStyle(.secondary) }
        }
    }
}
