import OrbitKit
import SwiftUI

/// Assistant: conversations, transcript with steps/sources, approvals, draft tasks, voice input.
public struct AssistantView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.horizontalSizeClass) private var sizeClass

    public init() {}

    public var body: some View {
        @Bindable var model = model
        #if os(macOS)
        HSplitView {
            ConversationList(selection: $model.activeConversationID)
                .frame(minWidth: 220, idealWidth: 260, maxWidth: 320)
            ConversationView(conversationID: model.activeConversationID)
                .frame(minWidth: 420)
        }
        #else
        NavigationStack {
            ConversationView(conversationID: model.activeConversationID)
                .toolbar {
                    ToolbarItem(placement: .topBarLeading) {
                        Menu {
                            Button { model.activeConversationID = nil } label: { Label("New Conversation", systemImage: "square.and.pencil") }
                            Divider()
                            ForEach(model.conversations) { c in
                                Button(c.title) { model.activeConversationID = c.id }
                            }
                        } label: { Label("Conversations", systemImage: "bubble.left.and.bubble.right") }
                    }
                }
                .navigationTitle("Assistant")
                .navigationBarTitleDisplayMode(.inline)
        }
        #endif
    }
}

struct ConversationList: View {
    @Environment(AppModel.self) private var model
    @Binding var selection: String?

    var body: some View {
        List(selection: $selection) {
            Button { selection = nil } label: { Label("New Conversation", systemImage: "square.and.pencil") }
                .buttonStyle(.borderless)
            Section("Recent") {
                ForEach(model.conversations) { c in
                    VStack(alignment: .leading, spacing: 2) {
                        Text(c.title).lineLimit(1)
                        HStack(spacing: 4) {
                            StatusPill(status: c.status, compact: true)
                            Text(Fmt.relative(c.updatedMs)).font(.caption2).foregroundStyle(.tertiary)
                        }
                    }
                    .tag(Optional(c.id))
                }
            }
        }
    }
}

struct StatusPill: View {
    let status: String
    var compact = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var info: (String, String, Color) {
        switch status {
        case "thinking": ("Thinking…", "ellipsis", .blue)
        case "waiting_approval": ("Waiting for your approval", "hand.raised", .orange)
        case "waiting_model": ("Waiting for the model to load", "hourglass", .purple)
        case "error": ("Something went wrong", "exclamationmark.triangle", .red)
        default: ("Done", "checkmark", .green)
        }
    }

    var body: some View {
        let (text, symbol, color) = info
        Label(compact ? (status == "done" ? "done" : text) : text, systemImage: symbol)
            .font(compact ? .caption2 : .caption.weight(.medium))
            .foregroundStyle(color)
            .symbolEffect(.variableColor.iterative, isActive: (status == "thinking" || status == "waiting_model") && !reduceMotion)
            .lineLimit(1)
    }
}

struct ConversationView: View {
    @Environment(AppModel.self) private var model
    let conversationID: String?
    @State private var text = ""
    @State private var speech = SpeechInput()
    @FocusState private var focused: Bool

    private var conversation: Conversation? { model.conversation(conversationID) }

    var body: some View {
        VStack(spacing: 0) {
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 14) {
                        if let c = conversation {
                            ForEach(Array(c.messages.enumerated()), id: \.offset) { i, item in
                                ChatItemView(item: item).id(i)
                            }
                            ForEach(c.pendingApprovals, id: \.self) { id in
                                if let a = model.approvals.first(where: { $0.id == id }) {
                                    ApprovalCard(approval: a)
                                }
                            }
                            if let draft = c.draftTask {
                                let live = model.tasks.first { $0.id == draft.id } ?? draft
                                DraftTaskCard(task: live)
                            }
                            if c.status != "done" { StatusPill(status: c.status).padding(.leading, 4).id("status") }
                        } else {
                            EmptyAssistant { q in send(q) }
                        }
                    }
                    .padding()
                    .frame(maxWidth: 760)
                    .frame(maxWidth: .infinity)
                }
                .onChange(of: conversation?.messages.count) { _, n in
                    withAnimation { proxy.scrollTo((n ?? 1) - 1, anchor: .bottom) }
                }
                .onChange(of: conversation?.status) { _, _ in
                    withAnimation { proxy.scrollTo("status", anchor: .bottom) }
                }
            }
            composer
        }
        .orbitBackground()
        .task(id: conversationID) {
            if let id = conversationID {
                await model.refreshConversation(id)
                if conversation?.status != "done" { model.poll(id) }
            }
        }
    }

    private var composer: some View {
        VStack(spacing: 6) {
            if let err = speech.error {
                Text(err).font(.caption).foregroundStyle(.orange)
            }
            HStack(alignment: .bottom, spacing: 10) {
                TextField(speech.isRecording ? "Listening…" : "Ask Orbit anything — “tell me when…” sets up a task",
                          text: $text, axis: .vertical)
                    .textFieldStyle(.plain)
                    .lineLimit(1...5)
                    .focused($focused)
                    .onSubmit { send(text) }
                    .padding(10)
                    .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 12))
                pushToTalk
                Button { send(text) } label: {
                    Image(systemName: "arrow.up.circle.fill").font(.system(size: 28))
                }
                .buttonStyle(.plain)
                .foregroundStyle(text.isEmpty ? Color.secondary : OrbitTheme.accent)
                .disabled(text.trimmingCharacters(in: .whitespaces).isEmpty)
                .keyboardShortcut(.return, modifiers: .command)
                .accessibilityLabel("Send")
            }
        }
        .padding()
        .background(.bar)
        .onChange(of: speech.transcript) { _, t in if speech.isRecording || !t.isEmpty { text = t } }
    }

    /// Hold to talk (press and hold); tapping toggles for accessibility.
    private var pushToTalk: some View {
        Image(systemName: speech.isRecording ? "waveform.circle.fill" : "mic.circle")
            .font(.system(size: 28))
            .foregroundStyle(speech.isRecording ? Color.red : Color.secondary)
            .scaleEffect(1 + CGFloat(speech.level) * 0.25)
            .animation(.easeOut(duration: 0.1), value: speech.level)
            .contentShape(Circle())
            .gesture(
                LongPressGesture(minimumDuration: 0.15)
                    .onEnded { _ in Task { await speech.start() } }
                    .sequenced(before: DragGesture(minimumDistance: 0).onEnded { _ in
                        speech.stop()
                    })
            )
            .onTapGesture {
                if speech.isRecording { speech.stop() } else { Task { await speech.start() } }
            }
            .accessibilityLabel(speech.isRecording ? "Stop dictation" : "Dictate")
            .accessibilityHint("On-device speech recognition")
            .accessibilityAddTraits(.isButton)
    }

    private func send(_ q: String) {
        let q = q.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !q.isEmpty else { return }
        if speech.isRecording { speech.stop() }
        model.ask(q, continueActive: conversationID != nil)
        text = ""
    }
}

struct EmptyAssistant: View {
    let onPick: (String) -> Void
    let suggestions = [
        "What did I pay for electricity last year?",
        "Summarize my car insurance contract",
        "Tell me when the Steuerbescheid arrives",
        "Restart uptime-kuma",
        "Watch https://status.hetzner.com and tell me about incidents",
    ]
    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Image(systemName: "sparkles").font(.system(size: 40)).foregroundStyle(OrbitTheme.accent)
            Text("Ask Orbit").font(.largeTitle.bold())
            Text("Runs on your own models. Reads freely, asks before changing anything, and turns “tell me when…” into standing tasks.")
                .foregroundStyle(.secondary)
            ForEach(suggestions, id: \.self) { s in
                Button { onPick(s) } label: {
                    Label(s, systemImage: "text.bubble").frame(maxWidth: .infinity, alignment: .leading)
                }
                .buttonStyle(.bordered)
            }
        }
        .padding(.top, 40)
    }
}

struct ChatItemView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.openURL) private var openURL
    let item: ChatItem
    @State private var expanded = false

    var body: some View {
        switch item.role {
        case "user":
            HStack {
                Spacer(minLength: 60)
                Text(item.text)
                    .padding(12)
                    .background(OrbitTheme.accent.opacity(0.3), in: RoundedRectangle(cornerRadius: 16, style: .continuous))
                    .textSelection(.enabled)
            }
            .accessibilityLabel("You: \(item.text)")
        case "step":
            VStack(alignment: .leading, spacing: 6) {
                Button { expanded.toggle() } label: {
                    HStack(spacing: 8) {
                        Image(systemName: "gearshape.2").foregroundStyle(.secondary)
                        Text(item.text).font(.callout)
                        Text(item.intent).font(.caption.monospaced()).foregroundStyle(.secondary)
                        if let t = item.tier { TierBadge(t) }
                        Spacer()
                        Image(systemName: expanded ? "chevron.up" : "chevron.down").font(.caption).foregroundStyle(.tertiary)
                    }
                }
                .buttonStyle(.plain)
                if expanded {
                    VStack(alignment: .leading) {
                        Text("Input").font(.caption.bold())
                        JSONText(item.input)
                        Text("Output").font(.caption.bold())
                        JSONText(item.output)
                    }
                    .padding(8)
                    .background(.black.opacity(0.25), in: RoundedRectangle(cornerRadius: 8))
                }
            }
            .padding(.horizontal, 10).padding(.vertical, 6)
            .background(.white.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
            .accessibilityElement(children: .combine)
            .accessibilityLabel("Step: \(item.text), intent \(item.intent)")
        default:
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 6) {
                    Image(systemName: "sparkles").foregroundStyle(OrbitTheme.accent)
                    Text("Orbit").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                    if let t = item.tier { TierBadge(t) }
                }
                Text((try? AttributedString(markdown: item.text, options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace))) ?? AttributedString(item.text))
                    .textSelection(.enabled)
                if !item.links.isEmpty {
                    VStack(alignment: .leading, spacing: 4) {
                        Text("Sources").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                        ForEach(item.links, id: \.url) { l in
                            Button {
                                if let u = URL(string: l.url), !model.open(u) { openURL(u) }
                            } label: {
                                Label(l.title, systemImage: "doc.text.magnifyingglass").font(.callout)
                            }
                            .buttonStyle(.borderless)
                        }
                    }
                }
            }
            .padding(12)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 16, style: .continuous))
        }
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
