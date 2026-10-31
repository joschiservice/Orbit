import OrbitKit
import SwiftUI

/// Assistant: chats on the left, the conversation with live progress on the right.
public struct AssistantView: View {
    @Environment(AppModel.self) private var model

    public init() {}

    public var body: some View {
        @Bindable var model = model
        #if os(macOS)
        HSplitView {
            ConversationList(selection: $model.activeConversationID)
                .frame(minWidth: 220, idealWidth: 260, maxWidth: 340)
            ConversationView(conversationID: model.activeConversationID)
                .frame(minWidth: 460)
        }
        .background(OrbitTheme.canvas)
        #else
        NavigationStack {
            ConversationView(conversationID: model.activeConversationID)
                .toolbar {
                    ToolbarItem(placement: .topBarLeading) { ConversationMenu() }
                    ToolbarItem(placement: .topBarTrailing) {
                        Button { model.activeConversationID = nil } label: { Label("New Chat", systemImage: "square.and.pencil") }
                            .disabled(model.activeConversationID == nil)
                    }
                }
                .navigationTitle(model.conversation(model.activeConversationID)?.title ?? "Assistant")
                .navigationBarTitleDisplayMode(.inline)
        }
        #endif
    }
}

// MARK: - Chat list

/// Conversations by recency, with live status; Delete removes one (after confirming).
struct ConversationList: View {
    @Environment(AppModel.self) private var model
    @Binding var selection: String?
    @State private var deleting: Conversation?

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Text("Chats").font(.headline)
                Spacer()
                Button { selection = nil } label: {
                    Image(systemName: "square.and.pencil").font(.system(size: 15))
                }
                .buttonStyle(.borderless)
                .help("New chat")
                .accessibilityLabel("New chat")
            }
            .padding(.horizontal, 16).padding(.top, 12).padding(.bottom, 6)
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 2) {
                    ForEach(ChatGroup.make(model.conversations)) { group in
                        Text(group.title)
                            .font(.caption.weight(.semibold)).foregroundStyle(.tertiary)
                            .padding(.horizontal, 10).padding(.top, 12).padding(.bottom, 2)
                        ForEach(group.items) { c in
                            ConversationRow(conversation: c, live: model.liveTurns[c.id], selected: selection == c.id)
                                .onTapGesture { selection = c.id }
                                .contextMenu {
                                    if c.isBusy {
                                        Button { model.stop(conversation: c.id) } label: { Label("Stop", systemImage: "stop.circle") }
                                    }
                                    Button(role: .destructive) { deleting = c } label: { Label("Delete…", systemImage: "trash") }
                                }
                        }
                    }
                }
                .padding(.horizontal, 8).padding(.bottom, 12)
            }
            #if os(macOS)
            .focusable()
            .focusEffectDisabled()
            .onDeleteCommand { if let id = selection { deleting = model.conversation(id) } }
            .onMoveCommand { dir in moveSelection(dir == .up ? -1 : dir == .down ? 1 : 0) }
            #endif
            .overlay {
                if model.conversations.isEmpty {
                    ContentUnavailableView("No chats yet", systemImage: "bubble.left.and.bubble.right",
                                           description: Text("Questions you ask show up here."))
                }
            }
        }
        .background(.black.opacity(0.15))
        .confirmationDialog("Delete this chat?", isPresented: Binding(get: { deleting != nil }, set: { if !$0 { deleting = nil } }),
                            presenting: deleting) { c in
            Button("Delete", role: .destructive) { model.delete(conversation: c.id) }
        } message: { c in
            Text("“\(c.title)” is removed for good. Its approvals and draft tasks stay.")
        }
    }
}

extension ConversationList {
    /// Arrow keys move through the chats in display order.
    func moveSelection(_ step: Int) {
        let ids = ChatGroup.make(model.conversations).flatMap(\.items).map(\.id)
        guard step != 0, !ids.isEmpty else { return }
        let i = selection.flatMap { ids.firstIndex(of: $0) } ?? (step > 0 ? -1 : ids.count)
        selection = ids[max(0, min(ids.count - 1, i + step))]
    }
}

struct ConversationRow: View {
    let conversation: Conversation
    let live: AssistantProgress?
    var selected = false
    @State private var hovering = false

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(conversation.title).lineLimit(1)
                Spacer(minLength: 4)
                Text(Fmt.relative(conversation.updatedMs)).font(.caption2).foregroundStyle(.tertiary).lineLimit(1)
            }
            subtitle.font(.caption).lineLimit(1)
        }
        .padding(.horizontal, 10).padding(.vertical, 7)
        .background(RoundedRectangle(cornerRadius: 8, style: .continuous)
            .fill(.white.opacity(selected ? 0.09 : hovering ? 0.04 : 0)))
        .contentShape(Rectangle())
        .onHover { hovering = $0 }
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(selected ? [.isButton, .isSelected] : .isButton)
    }

    @ViewBuilder
    private var subtitle: some View {
        switch conversation.status {
        case "thinking", "waiting_model":
            HStack(spacing: 5) {
                ProgressView().controlSize(.mini)
                Text(live?.label ?? (conversation.status == "waiting_model" ? "Waiting for the model" : "Working…"))
            }
            .foregroundStyle(OrbitTheme.accent)
        case "waiting_approval":
            Label("Needs your approval", systemImage: "hand.raised.fill").foregroundStyle(.orange)
        case "error":
            Label("Didn't finish", systemImage: "exclamationmark.triangle.fill").foregroundStyle(OrbitTheme.failed)
        default:
            Text(preview).foregroundStyle(.secondary)
        }
    }

    private var preview: String {
        let last = conversation.messages.last { $0.role == "assistant" }?.text ?? ""
        return last.replacingOccurrences(of: "**", with: "").replacingOccurrences(of: "\n", with: " ")
    }
}

/// Today / Yesterday / Previous 7 Days / Previous 30 Days / Older.
struct ChatGroup: Identifiable {
    let title: String
    var items: [Conversation]
    var id: String { title }

    static func make(_ conversations: [Conversation], now: Date = .now, calendar: Calendar = .current) -> [ChatGroup] {
        let today = calendar.startOfDay(for: now)
        func title(_ c: Conversation) -> String {
            let d = Date(timeIntervalSince1970: Double(c.updatedMs) / 1000)
            if d >= today { return "Today" }
            let days = calendar.dateComponents([.day], from: calendar.startOfDay(for: d), to: today).day ?? 0
            switch days {
            case ...1: return "Yesterday"
            case ...7: return "Previous 7 Days"
            case ...30: return "Previous 30 Days"
            default: return "Older"
            }
        }
        var groups: [ChatGroup] = []
        for c in conversations.sorted(by: { $0.updatedMs > $1.updatedMs }) {
            let t = title(c)
            if let i = groups.firstIndex(where: { $0.title == t }) { groups[i].items.append(c) } else { groups.append(ChatGroup(title: t, items: [c])) }
        }
        return groups
    }
}

#if os(iOS)
/// iPhone/iPad: switch, start and delete chats from the toolbar.
struct ConversationMenu: View {
    @Environment(AppModel.self) private var model
    @State private var deleting = false

    var body: some View {
        Menu {
            Button { model.activeConversationID = nil } label: { Label("New Chat", systemImage: "square.and.pencil") }
            if let id = model.activeConversationID {
                Button(role: .destructive) { deleting = true } label: { Label("Delete This Chat", systemImage: "trash") }
                    .tag(id)
            }
            Divider()
            ForEach(model.conversations) { c in
                Button { model.activeConversationID = c.id } label: {
                    if c.id == model.activeConversationID { Label(c.title, systemImage: "checkmark") } else { Text(c.title) }
                }
            }
        } label: { Label("Chats", systemImage: "bubble.left.and.bubble.right") }
        .confirmationDialog("Delete this chat?", isPresented: $deleting) {
            Button("Delete", role: .destructive) { if let id = model.activeConversationID { model.delete(conversation: id) } }
        }
    }
}
#endif

// MARK: - Conversation

struct ConversationView: View {
    @Environment(AppModel.self) private var model
    let conversationID: String?
    @State private var text = ""
    @State private var speech = SpeechInput()
    @FocusState private var focused: Bool

    private var conversation: Conversation? { model.conversation(conversationID) }
    private var live: AssistantProgress? { conversationID.flatMap { model.liveTurns[$0] } }

    var body: some View {
        VStack(spacing: 0) {
            if let c = conversation {
                transcript(c)
            } else {
                ScrollView {
                    EmptyAssistant { send($0) }
                        .frame(maxWidth: .infinity)
                        .padding(.top, 60)
                }
                .scrollBounceBehavior(.basedOnSize)
            }
            Composer(conversationID: conversationID, text: $text, speech: speech, busy: conversation?.isBusy == true, focused: $focused,
                     onSend: { send(text) }, onStop: { if let id = conversationID { model.stop(conversation: id) } })
        }
        #if os(macOS)
        .background(OrbitTheme.canvas)
        #else
        .orbitBackground()
        #endif
        .task(id: conversationID) {
            focused = true
            Task { await model.refreshAssistantModels() }
            if let id = conversationID {
                await model.refreshConversation(id)
                if conversation?.isBusy == true { model.poll(id) }
            }
        }
    }

    private func transcript(_ c: Conversation) -> some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 18) {
                    ForEach(TranscriptBlock.make(c)) { block in
                        switch block.kind {
                        case .user(let item): UserMessageView(item: item)
                        case .assistant(let item, let failed): AssistantMessageView(item: item, failed: failed)
                        case .steps(let items): StepsView(steps: items)
                        case .note(let item): NoteView(item: item)
                        }
                    }
                    ForEach(c.pendingApprovals, id: \.self) { id in
                        if let a = model.approvals.first(where: { $0.id == id }) { ApprovalCard(approval: a) }
                    }
                    if let draft = c.draftTask {
                        DraftTaskCard(task: model.tasks.first { $0.id == draft.id } ?? draft)
                    }
                    if c.isBusy {
                        LiveTurnView(conversation: c, live: live)
                    }
                    Color.clear.frame(height: 1).id("bottom")
                }
                .padding(.horizontal, 28).padding(.vertical, 24)
                .frame(maxWidth: 780)
                .frame(maxWidth: .infinity)
            }
            .onAppear { proxy.scrollTo("bottom", anchor: .bottom) }
            .onChange(of: c.messages.count) { _, _ in withAnimation(.easeOut(duration: 0.2)) { proxy.scrollTo("bottom", anchor: .bottom) } }
            .onChange(of: live?.text.count) { _, _ in proxy.scrollTo("bottom", anchor: .bottom) }
            .onChange(of: live?.stage) { _, _ in proxy.scrollTo("bottom", anchor: .bottom) }
            .onChange(of: c.status) { _, _ in withAnimation(.easeOut(duration: 0.2)) { proxy.scrollTo("bottom", anchor: .bottom) } }
        }
    }

    private func send(_ q: String) {
        let q = q.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !q.isEmpty, conversation?.isBusy != true else { return }
        if speech.isRecording { speech.stop() }
        model.ask(q, continueActive: conversationID != nil)
        text = ""
    }
}

/// Chat items grouped for display: consecutive steps form one timeline.
struct TranscriptBlock: Identifiable {
    enum Kind {
        case user(ChatItem)
        case assistant(ChatItem, failed: Bool)
        case steps([ChatItem])
        case note(ChatItem)
    }
    let id: Int
    let kind: Kind

    static func make(_ c: Conversation) -> [TranscriptBlock] {
        var out: [TranscriptBlock] = []
        var steps: [ChatItem] = []
        var stepsStart = 0
        let lastAssistant = c.messages.lastIndex { $0.role == "assistant" }
        func flushSteps() {
            if !steps.isEmpty { out.append(TranscriptBlock(id: stepsStart, kind: .steps(steps))); steps = [] }
        }
        for (i, item) in c.messages.enumerated() {
            switch item.role {
            case "step":
                if steps.isEmpty { stepsStart = i }
                steps.append(item)
            case "user":
                flushSteps(); out.append(TranscriptBlock(id: i, kind: .user(item)))
            case "note":
                flushSteps(); out.append(TranscriptBlock(id: i, kind: .note(item)))
            default:
                flushSteps()
                out.append(TranscriptBlock(id: i, kind: .assistant(item, failed: c.status == "error" && i == lastAssistant)))
            }
        }
        flushSteps()
        return out
    }
}

/// Inline approval: approve / deny / always allow.
struct ApprovalCard: View {
    @Environment(AppModel.self) private var model
    let approval: Approval

    var body: some View {
        Card {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Image(systemName: approval.permission == .destructive ? "exclamationmark.triangle.fill" : "hand.raised.fill")
                        .foregroundStyle(OrbitTheme.color(approval.permission))
                    Text(approval.summary).font(.headline)
                    Spacer()
                    PermissionBadge(approval.permission)
                }
                HStack(spacing: 6) {
                    Text(approval.intent).font(.caption.monospaced())
                    Text("· requested by \(approval.caller) · \(Fmt.relative(approval.createdMs))").font(.caption)
                }
                .foregroundStyle(.secondary)
                if approval.input.objectValue?.isEmpty == false { JSONText(approval.input).foregroundStyle(.secondary) }
                if approval.state == .pending {
                    HStack {
                        Button("Approve") { model.decide(approval, approve: true) }
                            .buttonStyle(.borderedProminent)
                            .tint(approval.permission == .destructive ? .red : .accentColor)
                        Button("Deny", role: .cancel) { model.decide(approval, approve: false) }
                            .buttonStyle(.bordered)
                        if approval.permission == .write {
                            Button("Always Allow") { model.decide(approval, approve: true, remember: true) }
                                .buttonStyle(.bordered)
                                .help("Approve and add a standing grant for \(approval.intent)")
                        }
                    }
                } else {
                    Label(approval.state.rawValue.capitalized + (approval.decidedMs > 0 ? " \(Fmt.relative(approval.decidedMs))" : ""),
                          systemImage: approval.state == .approved ? "checkmark.seal" : "xmark.seal")
                        .foregroundStyle(approval.state == .approved ? .green : .secondary)
                }
            }
        }
        .overlay(RoundedRectangle(cornerRadius: 14).strokeBorder(OrbitTheme.color(approval.permission).opacity(approval.state == .pending ? 0.5 : 0.1)))
    }
}

/// Draft standing task in plain words with Arm / Edit / Discard.
struct DraftTaskCard: View {
    @Environment(AppModel.self) private var model
    let task: TaskSpec
    @State private var editing = false

    var body: some View {
        Card {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Image(systemName: "clock.badge.checkmark").foregroundStyle(.purple)
                    Text(task.title).font(.headline)
                    Spacer()
                    Text(task.state.label).font(.caption.bold())
                        .foregroundStyle(task.state == .armed ? .green : .purple)
                }
                if !task.explanation.isEmpty { Text(task.explanation).font(.callout) }
                TaskPlainWords(task: task)
                if task.state == .draft {
                    HStack {
                        Button { model.arm(task) } label: { Label("Arm", systemImage: "play.fill") }
                            .buttonStyle(.borderedProminent).tint(.purple)
                        Button { editing = true } label: { Label("Edit", systemImage: "slider.horizontal.3") }
                            .buttonStyle(.bordered)
                        Button(role: .destructive) { model.deleteTask(task) } label: { Label("Discard", systemImage: "trash") }
                            .buttonStyle(.bordered)
                    }
                } else {
                    Button { model.screen = .tasks; model.selectedTaskID = task.id } label: {
                        Label("Show in Tasks", systemImage: "arrow.right.circle")
                    }
                    .buttonStyle(.borderless)
                }
            }
        }
        .sheet(isPresented: $editing) { TaskEditor(task: task) }
    }
}

/// The compiled task as labelled plain-words rows (trigger, check, fuzzy, action, end).
struct TaskPlainWords: View {
    let task: TaskSpec
    var body: some View {
        Grid(alignment: .topLeading, horizontalSpacing: 10, verticalSpacing: 6) {
            row("When", "timer", task.trigger.plainWords)
            row("Check", "magnifyingglass", task.check.plainWords)
            if let f = task.fuzzy { row("Ask model", "brain", "“\(f.question)” (\(f.tier.rawValue) tier)") }
            row("Then", "bell", task.action.plainWords)
            row("Ends", "flag.checkered", task.end.plainWords)
        }
        .font(.callout)
    }

    private func row(_ label: String, _ symbol: String, _ text: String) -> some View {
        GridRow {
            Label(label, systemImage: symbol).foregroundStyle(.secondary).frame(width: 110, alignment: .leading)
            Text(text).fixedSize(horizontal: false, vertical: true)
        }
        .accessibilityElement(children: .combine)
    }
}
