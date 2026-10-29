import OrbitKit
import SwiftUI

/// Standing tasks: state, last runs, pause/resume/delete, edit.
public struct TasksView: View {
    @Environment(AppModel.self) private var model
    public init() {}

    public var body: some View {
        @Bindable var model = model
        NavigationSplitViewOrStack {
            List(selection: $model.selectedTaskID) {
                ForEach(groups, id: \.0) { title, tasks in
                    Section(title) {
                        ForEach(tasks) { t in TaskRow(task: t).tag(Optional(t.id)) }
                    }
                }
            }
            .overlay {
                if model.tasks.isEmpty {
                    ContentUnavailableView("No standing tasks", systemImage: "clock.arrow.2.circlepath",
                                           description: Text("Ask the assistant “tell me when…” to create one."))
                }
            }
            .navigationTitle("Tasks")
            .refreshable { await model.refreshTasks() }
        } detail: {
            if let id = model.selectedTaskID, let t = model.tasks.first(where: { $0.id == id }) {
                TaskDetailView(task: t)
            } else {
                ContentUnavailableView("Select a task", systemImage: "clock")
            }
        }
        .task { await model.refreshTasks() }
    }

    private var groups: [(String, [TaskSpec])] {
        let order: [(TaskState, String)] = [(.draft, "Drafts"), (.armed, "Armed"), (.paused, "Paused"), (.done, "Done")]
        return order.compactMap { state, title in
            let ts = model.tasks.filter { $0.state == state }.sorted { $0.createdMs > $1.createdMs }
            return ts.isEmpty ? nil : (title, ts)
        }
    }
}

/// Split view on wide layouts, push navigation on compact ones.
struct NavigationSplitViewOrStack<Sidebar: View, Detail: View>: View {
    @ViewBuilder var sidebar: Sidebar
    @ViewBuilder var detail: Detail
    @Environment(\.horizontalSizeClass) private var sizeClass

    var body: some View {
        #if os(macOS)
        HSplitView {
            NavigationStack { sidebar }.frame(minWidth: 280, idealWidth: 320, maxWidth: 420)
            NavigationStack { detail }.frame(minWidth: 380)
        }
        #else
        if sizeClass == .compact {
            NavigationStack { sidebar }
                .modifier(CompactDetailSheet(detail: detail))
        } else {
            NavigationSplitView { sidebar } detail: { NavigationStack { detail } }
        }
        #endif
    }
}

#if os(iOS)
/// On iPhone, the selected item's detail is presented as a sheet.
private struct CompactDetailSheet<D: View>: ViewModifier {
    let detail: D
    @Environment(AppModel.self) private var model
    func body(content: Content) -> some View {
        content.sheet(isPresented: Binding(get: { model.selectedTaskID != nil && model.screen == .tasks },
                                           set: { if !$0 { model.selectedTaskID = nil } })) {
            NavigationStack { detail }
        }
    }
}
#endif

struct TaskRow: View {
    @Environment(AppModel.self) private var model
    let task: TaskSpec

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack {
                Image(systemName: icon).foregroundStyle(color)
                Text(task.title).font(.body.weight(.medium)).lineLimit(1)
            }
            Text(task.trigger.plainWords).font(.caption).foregroundStyle(.secondary).lineLimit(1)
            if let run = model.lastRuns[task.id] {
                Text("Last run \(Fmt.relative(run.tsMs)): \(run.outcome.replacingOccurrences(of: "_", with: " "))")
                    .font(.caption2).foregroundStyle(.tertiary)
            }
        }
        .padding(.vertical, 2)
        .accessibilityElement(children: .combine)
        .accessibilityValue(task.state.label)
    }

    private var icon: String {
        switch task.state { case .draft: "pencil.circle"; case .armed: "play.circle.fill"; case .paused: "pause.circle"; case .done: "checkmark.circle" }
    }
    private var color: Color {
        switch task.state { case .draft: .purple; case .armed: .green; case .paused: .orange; case .done: .secondary }
    }
}

struct TaskDetailView: View {
    @Environment(AppModel.self) private var model
    let task: TaskSpec
    @State private var runs: [TaskRun] = []
    @State private var editing = false
    @State private var confirmDelete = false

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                Card {
                    VStack(alignment: .leading, spacing: 10) {
                        HStack {
                            Text(task.title).font(.title2.bold())
                            Spacer()
                            Text(task.state.label).font(.callout.bold()).foregroundStyle(task.state == .armed ? .green : .orange)
                        }
                        if !task.request.isEmpty {
                            Label("“\(task.request)”", systemImage: "quote.opening").font(.callout).foregroundStyle(.secondary)
                        }
                        if !task.explanation.isEmpty { Text(task.explanation) }
                        Divider()
                        TaskPlainWords(task: task)
                    }
                }
                HStack {
                    switch task.state {
                    case .draft:
                        Button { model.arm(task) } label: { Label("Arm", systemImage: "play.fill") }.buttonStyle(.borderedProminent)
                    case .armed:
                        Button { model.setTask(task, paused: true) } label: { Label("Pause", systemImage: "pause.fill") }.buttonStyle(.bordered)
                    case .paused, .done:
                        Button { model.setTask(task, paused: false) } label: { Label("Resume", systemImage: "play.fill") }.buttonStyle(.borderedProminent)
                    }
                    Button { editing = true } label: { Label("Edit", systemImage: "slider.horizontal.3") }.buttonStyle(.bordered)
                    Spacer()
                    Button(role: .destructive) { confirmDelete = true } label: { Label("Delete", systemImage: "trash") }.buttonStyle(.bordered)
                }
                Card {
                    VStack(alignment: .leading, spacing: 8) {
                        Text("Recent runs").font(.headline)
                        if runs.isEmpty {
                            Text("No runs yet.").foregroundStyle(.secondary)
                        }
                        ForEach(Array(runs.enumerated()), id: \.offset) { _, r in
                            HStack(alignment: .firstTextBaseline) {
                                Image(systemName: symbol(r.outcome)).foregroundStyle(color(r.outcome))
                                VStack(alignment: .leading) {
                                    Text(r.outcome.replacingOccurrences(of: "_", with: " ").capitalized).font(.callout.weight(.medium))
                                    if !r.detail.isEmpty { Text(r.detail).font(.caption).foregroundStyle(.secondary) }
                                }
                                Spacer()
                                Text(Fmt.date(r.tsMs), format: .dateTime.month().day().hour().minute())
                                    .font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                            }
                            .accessibilityElement(children: .combine)
                        }
                    }
                }
                Text("Created \(Fmt.relative(task.createdMs)) · id \(task.id)").font(.caption).foregroundStyle(.tertiary)
            }
            .padding()
        }
        .orbitBackground()
        .navigationTitle(task.title)
        .task(id: task.id) {
            while !Task.isCancelled {
                runs = (try? await model.api.runs(task.id, limit: 30)) ?? runs
                try? await Task.sleep(nanoseconds: 5_000_000_000)
            }
        }
        .sheet(isPresented: $editing) { TaskEditor(task: task) }
        .confirmationDialog("Delete “\(task.title)”?", isPresented: $confirmDelete, titleVisibility: .visible) {
            Button("Delete Task", role: .destructive) {
                model.deleteTask(task)
                model.selectedTaskID = nil
            }
        }
    }

    private func symbol(_ o: String) -> String {
        switch o {
        case "matched": "bell.badge.fill"
        case "no_match": "circle"
        case "waiting_model": "hourglass"
        case "rate_limited": "tortoise"
        default: "exclamationmark.triangle"
        }
    }
    private func color(_ o: String) -> Color {
        switch o { case "matched": .green; case "no_match": .secondary; case "waiting_model": .purple; case "rate_limited": .orange; default: .red }
    }
}

/// Edit title, trigger interval / cron, end.
struct TaskEditor: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var draft: TaskSpec
    @State private var triggerKind: Int
    @State private var minutes: Double
    @State private var cron: String
    @State private var endKind: Int
    @State private var endDate: Date

    init(task: TaskSpec) {
        _draft = State(initialValue: task)
        switch task.trigger {
        case .interval(let s): _triggerKind = State(initialValue: 0); _minutes = State(initialValue: Double(s) / 60); _cron = State(initialValue: "0 8 * * *")
        case .cron(let e, _): _triggerKind = State(initialValue: 1); _minutes = State(initialValue: 15); _cron = State(initialValue: e)
        case .event: _triggerKind = State(initialValue: 2); _minutes = State(initialValue: 15); _cron = State(initialValue: "0 8 * * *")
        }
        switch task.end {
        case .afterFirstMatch: _endKind = State(initialValue: 0); _endDate = State(initialValue: Date().addingTimeInterval(7 * 86_400))
        case .onDate(let at): _endKind = State(initialValue: 1); _endDate = State(initialValue: Fmt.date(at))
        case .never: _endKind = State(initialValue: 2); _endDate = State(initialValue: Date().addingTimeInterval(7 * 86_400))
        }
    }

    var body: some View {
        NavigationStack {
            Form {
                Section("Task") {
                    TextField("Title", text: $draft.title)
                }
                Section("When") {
                    Picker("Trigger", selection: $triggerKind) {
                        Text("Every…").tag(0)
                        Text("Schedule (cron)").tag(1)
                        if case .event = draft.trigger { Text("On event").tag(2) }
                    }
                    if triggerKind == 0 {
                        Stepper(value: $minutes, in: 1...1440, step: minutes < 15 ? 1 : 5) {
                            Text("Every \(Trigger.duration(UInt64(minutes * 60)))")
                        }
                    } else if triggerKind == 1 {
                        TextField("Cron expression", text: $cron).font(.body.monospaced())
                        Text("e.g. “0 8 * * Mon-Fri” — anchor's local time").font(.caption).foregroundStyle(.secondary)
                    } else if case let .event(name, _) = draft.trigger {
                        LabeledContent("Event", value: name)
                    }
                }
                Section("Ends") {
                    Picker("End", selection: $endKind) {
                        Text("After first match").tag(0)
                        Text("On date").tag(1)
                        Text("Never").tag(2)
                    }
                    if endKind == 1 { DatePicker("Date", selection: $endDate, in: Date()...) }
                }
                Section("In plain words") {
                    TaskPlainWords(task: compiled)
                }
            }
            .formStyle(.grouped)
            .navigationTitle("Edit Task")
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") { model.updateTask(compiled); dismiss() }
                        .disabled(draft.title.trimmingCharacters(in: .whitespaces).isEmpty)
                }
            }
        }
        #if os(macOS)
        .frame(minWidth: 480, minHeight: 520)
        #endif
    }

    private var compiled: TaskSpec {
        var t = draft
        switch triggerKind {
        case 0: t.trigger = .interval(everySecs: UInt64(max(60, minutes * 60)))
        case 1: t.trigger = .cron(expr: cron, tz: { if case let .cron(_, tz) = draft.trigger { return tz }; return "" }())
        default: break
        }
        switch endKind {
        case 0: t.end = .afterFirstMatch
        case 1: t.end = .onDate(atMs: Int64(endDate.timeIntervalSince1970 * 1000))
        default: t.end = .never
        }
        return t
    }
}

// MARK: - Approvals

public struct ApprovalsView: View {
    @Environment(AppModel.self) private var model
    @State private var showDecided = false
    public init() {}

    public var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    if model.pendingApprovals.isEmpty {
                        ContentUnavailableView("Nothing to approve", systemImage: "checkmark.shield",
                                               description: Text("When the assistant or a task wants to change something, it waits here."))
                            .frame(maxWidth: .infinity)
                            .padding(.top, 40)
                    }
                    ForEach(model.pendingApprovals) { ApprovalCard(approval: $0) }
                    let decided = model.approvals.filter { $0.state != .pending }
                    if !decided.isEmpty {
                        DisclosureGroup("Decided (\(decided.count))", isExpanded: $showDecided) {
                            VStack(spacing: 10) { ForEach(decided) { ApprovalCard(approval: $0) } }.padding(.top, 8)
                        }
                        .padding(.top, 8)
                    }
                }
                .padding()
                .frame(maxWidth: 760)
                .frame(maxWidth: .infinity)
            }
            .orbitBackground()
            .navigationTitle("Approvals")
            .refreshable { await model.refreshApprovals() }
            .task { await model.refreshApprovals() }
        }
    }
}

// MARK: - Audit

public struct AuditView: View {
    @Environment(AppModel.self) private var model
    @State private var entries: [AuditEntry] = []
    @State private var query = ""
    @State private var outcome = "all"
    @State private var permission = "all"
    @State private var callerKind = "all"
    @State private var loadingMore = false
    public init() {}

    private var filtered: [AuditEntry] {
        entries.filter { e in
            (outcome == "all" || e.outcome == outcome)
                && (permission == "all" || e.permission.rawValue == permission)
                && (callerKind == "all" || e.caller.hasPrefix(callerKind + ":") || e.caller == callerKind)
                && (query.isEmpty || e.intent.localizedCaseInsensitiveContains(query) || e.caller.localizedCaseInsensitiveContains(query)
                    || e.detail.localizedCaseInsensitiveContains(query))
        }
    }

    public var body: some View {
        NavigationStack {
            List {
                Section {
                    HStack {
                        Picker("Outcome", selection: $outcome) {
                            ForEach(["all", "ok", "error", "denied", "pending_approval"], id: \.self) { Text($0.replacingOccurrences(of: "_", with: " ")).tag($0) }
                        }
                        Picker("Permission", selection: $permission) {
                            ForEach(["all", "read", "write", "destructive"], id: \.self) { Text($0).tag($0) }
                        }
                        Picker("Caller", selection: $callerKind) {
                            ForEach(["all", "user", "assistant", "task", "mcp", "system"], id: \.self) { Text($0).tag($0) }
                        }
                    }
                    #if os(iOS)
                    .pickerStyle(.menu)
                    #endif
                }
                ForEach(filtered) { e in AuditRow(entry: e) }
                if !entries.isEmpty {
                    Button(loadingMore ? "Loading…" : "Load older") { Task { await loadMore() } }
                        .disabled(loadingMore)
                }
            }
            .searchable(text: $query, prompt: "Intent, caller or detail")
            .navigationTitle("Audit Log")
            .refreshable { await reload() }
            .task { await reload() }
        }
    }

    private func reload() async {
        entries = (try? await model.api.audit(limit: 100)) ?? entries
    }

    private func loadMore() async {
        loadingMore = true
        defer { loadingMore = false }
        let more = (try? await model.api.audit(limit: 100, beforeID: entries.last?.id)) ?? []
        entries += more.filter { m in !entries.contains { $0.id == m.id } }
    }
}

struct AuditRow: View {
    let entry: AuditEntry
    @State private var expanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Image(systemName: icon).foregroundStyle(color)
                Text(entry.intent).font(.callout.monospaced().weight(.medium))
                PermissionBadge(entry.permission)
                Spacer()
                Text(Fmt.date(entry.tsMs), format: .dateTime.month().day().hour().minute().second())
                    .font(.caption.monospacedDigit()).foregroundStyle(.secondary)
            }
            HStack(spacing: 6) {
                Text(entry.caller)
                Text("· \(entry.node)")
                Text("· \(entry.outcome.replacingOccurrences(of: "_", with: " "))").foregroundStyle(color)
                if !entry.detail.isEmpty { Text("· \(entry.detail)").lineLimit(1) }
            }
            .font(.caption).foregroundStyle(.secondary)
            if expanded { JSONText(entry.input).padding(.top, 4) }
        }
        .contentShape(Rectangle())
        .onTapGesture { expanded.toggle() }
        .accessibilityElement(children: .combine)
        .accessibilityAction(named: expanded ? "Hide input" : "Show input") { expanded.toggle() }
    }

    private var icon: String {
        switch entry.outcome { case "ok": "checkmark.circle"; case "denied": "hand.raised"; case "pending_approval": "hourglass"; default: "exclamationmark.triangle" }
    }
    private var color: Color {
        switch entry.outcome { case "ok": .green; case "denied": .orange; case "pending_approval": .yellow; default: .red }
    }
}
