import OrbitKit
import SwiftUI
#if os(macOS)
import AppKit
#else
import UIKit
#endif

// MARK: - Markdown

/// Block-level Markdown the models write: paragraphs, headings, lists, quotes and code
/// fences, with inline formatting and links. Tolerates a reply that is still streaming
/// (an open code fence renders as code).
struct MarkdownText: View {
    let text: String
    /// Show a blinking caret after the last block (streaming).
    var caret = false

    var body: some View {
        let blocks = MarkdownBlock.parse(text)
        VStack(alignment: .leading, spacing: 10) {
            ForEach(Array(blocks.enumerated()), id: \.offset) { i, block in
                view(block, isLast: i == blocks.count - 1)
            }
            if blocks.isEmpty && caret { Caret() }
        }
        .textSelection(.enabled)
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    @ViewBuilder
    private func view(_ block: MarkdownBlock, isLast: Bool) -> some View {
        let caret = caret && isLast
        switch block {
        case .paragraph(let s):
            inline(s, caret: caret).lineSpacing(3).fixedSize(horizontal: false, vertical: true)
        case .heading(let level, let s):
            inline(s, caret: caret)
                .font(level == 1 ? .title3.weight(.semibold) : .headline)
                .padding(.top, 4)
        case .list(let items):
            VStack(alignment: .leading, spacing: 5) {
                ForEach(Array(items.enumerated()), id: \.offset) { j, item in
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        Text(item.marker).foregroundStyle(.secondary).monospacedDigit()
                            .frame(minWidth: 14, alignment: .trailing)
                        inline(item.text, caret: caret && j == items.count - 1).lineSpacing(3)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
            }
        case .quote(let s):
            inline(s, caret: caret)
                .foregroundStyle(.secondary)
                .padding(.leading, 12)
                .overlay(alignment: .leading) { Capsule().fill(.white.opacity(0.2)).frame(width: 3) }
        case .code(let s):
            ScrollView(.horizontal, showsIndicators: false) {
                Text(s + (caret ? " ▍" : "")).font(.callout.monospaced()).padding(12)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(.black.opacity(0.3), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: 10, style: .continuous).strokeBorder(.white.opacity(0.06)))
        }
    }

    private func inline(_ s: String, caret: Bool) -> Text {
        let attr = (try? AttributedString(markdown: s, options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace)))
            ?? AttributedString(s)
        guard caret else { return Text(attr) }
        return Text("\(Text(attr))\(Text(" ▍").foregroundStyle(OrbitTheme.accent))")
    }
}

private struct Caret: View {
    var body: some View { Text("▍").foregroundStyle(OrbitTheme.accent) }
}

enum MarkdownBlock: Hashable {
    struct Item: Hashable { var marker: String; var text: String }
    case paragraph(String)
    case heading(Int, String)
    case list([Item])
    case quote(String)
    case code(String)

    static func parse(_ text: String) -> [MarkdownBlock] {
        var out: [MarkdownBlock] = []
        var para: [String] = []
        var items: [Item] = []
        var quote: [String] = []
        var code: [String]?

        func flush() {
            if !para.isEmpty { out.append(.paragraph(para.joined(separator: "\n"))); para = [] }
            if !items.isEmpty { out.append(.list(items)); items = [] }
            if !quote.isEmpty { out.append(.quote(quote.joined(separator: "\n"))); quote = [] }
        }

        for raw in text.components(separatedBy: "\n") {
            let line = raw.trimmingCharacters(in: .whitespaces)
            if line.hasPrefix("```") {
                if let c = code { out.append(.code(c.joined(separator: "\n"))); code = nil } else { flush(); code = [] }
                continue
            }
            if code != nil { code?.append(raw); continue }
            if line.isEmpty { flush(); continue }
            if let (level, rest) = heading(line) {
                flush(); out.append(.heading(level, rest))
            } else if let rest = ["- ", "* ", "• "].lazy.compactMap({ line.hasPrefix($0) ? String(line.dropFirst($0.count)) : nil }).first {
                if !para.isEmpty || !quote.isEmpty { let keep = items; items = []; flush(); items = keep }
                items.append(Item(marker: "•", text: rest))
            } else if let (n, rest) = numbered(line) {
                if !para.isEmpty || !quote.isEmpty { let keep = items; items = []; flush(); items = keep }
                items.append(Item(marker: n, text: rest))
            } else if line.hasPrefix(">") {
                if !para.isEmpty || !items.isEmpty { flush() }
                quote.append(String(line.dropFirst()).trimmingCharacters(in: .whitespaces))
            } else if !items.isEmpty && raw.hasPrefix("  ") {
                items[items.count - 1].text += " " + line   // continuation of a list item
            } else {
                if !items.isEmpty || !quote.isEmpty { flush() }
                para.append(line)
            }
        }
        if let c = code { out.append(.code(c.joined(separator: "\n"))) }
        flush()
        return out
    }

    private static func heading(_ line: String) -> (Int, String)? {
        let hashes = line.prefix { $0 == "#" }.count
        guard (1...4).contains(hashes), line.dropFirst(hashes).first == " " else { return nil }
        return (min(hashes, 2), String(line.dropFirst(hashes + 1)))
    }

    private static func numbered(_ line: String) -> (String, String)? {
        let digits = line.prefix { $0.isNumber }
        guard !digits.isEmpty, digits.count <= 3 else { return nil }
        let rest = line.dropFirst(digits.count)
        guard let mark = rest.first, mark == "." || mark == ")", rest.dropFirst().first == " " else { return nil }
        return ("\(digits).", String(rest.dropFirst(2)))
    }
}

// MARK: - Messages

struct UserMessageView: View {
    let item: ChatItem

    var body: some View {
        HStack {
            Spacer(minLength: 80)
            Text(item.text)
                .textSelection(.enabled)
                .lineSpacing(2)
                .padding(.horizontal, 14).padding(.vertical, 9)
                .background(OrbitTheme.accent.opacity(0.2), in: RoundedRectangle(cornerRadius: 18, style: .continuous))
                .overlay(RoundedRectangle(cornerRadius: 18, style: .continuous).strokeBorder(OrbitTheme.accent.opacity(0.25)))
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("You: \(item.text)")
    }
}

struct AssistantMessageView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.openURL) private var openURL
    let item: ChatItem
    var failed = false
    @State private var hovering = false
    @State private var copied = false

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            if failed {
                Label(item.text, systemImage: "exclamationmark.triangle.fill")
                    .foregroundStyle(OrbitTheme.failed)
                    .textSelection(.enabled)
            } else {
                MarkdownText(text: item.text)
            }
            if !item.links.isEmpty { sources }
            footer
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .contentShape(Rectangle())
        .onHover { hovering = $0 }
    }

    private var sources: some View {
        FlowLayout(spacing: 6) {
            ForEach(item.links, id: \.url) { l in
                Button {
                    if let u = URL(string: l.url), !model.open(u) { openURL(u) }
                } label: {
                    Label(l.title, systemImage: "doc.text").font(.callout).lineLimit(1)
                        .padding(.horizontal, 10).padding(.vertical, 5)
                        .background(.white.opacity(0.06), in: Capsule())
                        .overlay(Capsule().strokeBorder(.white.opacity(0.08)))
                }
                .buttonStyle(.plain)
                .help(l.url)
            }
        }
    }

    private var footer: some View {
        HStack(spacing: 12) {
            Button {
                Clipboard.copy(item.text)
                copied = true
                Task { try? await Task.sleep(for: .seconds(1.5)); copied = false }
            } label: {
                Image(systemName: copied ? "checkmark" : "doc.on.doc")
            }
            .buttonStyle(.borderless)
            .help("Copy")
            .accessibilityLabel("Copy answer")
            if !item.model.isEmpty {
                Label(shortModelName(item.model), systemImage: "cpu")
            } else if let t = item.tier {
                Label(t == .quick ? "Quick model" : "Work model", systemImage: t == .quick ? "hare" : "tortoise")
            }
            if item.tsMs > 0 { Text(Fmt.relative(item.tsMs)) }
        }
        .font(.caption)
        .foregroundStyle(.tertiary)
        #if os(macOS)
        .opacity(hovering || copied ? 1 : 0)
        #endif
        .animation(.easeOut(duration: 0.15), value: hovering)
    }
}

/// "Stopped" and similar markers between messages.
struct NoteView: View {
    let item: ChatItem
    var body: some View {
        Label(item.text, systemImage: item.text == "Stopped" ? "stop.circle" : "info.circle")
            .font(.caption)
            .foregroundStyle(.tertiary)
            .frame(maxWidth: .infinity, alignment: .leading)
    }
}

// MARK: - Steps

/// Intent calls of a turn as a compact timeline; each row expands to its input and output.
struct StepsView: View {
    let steps: [ChatItem]
    @State private var showAll = false

    private static let visible = 4

    var body: some View {
        let shown = showAll || steps.count <= Self.visible ? steps : Array(steps.suffix(Self.visible - 1))
        VStack(alignment: .leading, spacing: 2) {
            if shown.count < steps.count {
                Button { withAnimation(.snappy) { showAll = true } } label: {
                    Label("\(steps.count - shown.count) earlier steps", systemImage: "ellipsis")
                        .font(.caption).foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
                .padding(.leading, 4).padding(.bottom, 2)
            }
            ForEach(Array(shown.enumerated()), id: \.offset) { _, s in StepRow(item: s) }
        }
    }
}

struct StepRow: View {
    let item: ChatItem
    @State private var expanded = false

    private var failed: Bool { item.output["error"] != .null && item.output["error"] != nil }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Button { withAnimation(.snappy(duration: 0.2)) { expanded.toggle() } } label: {
                HStack(spacing: 8) {
                    Image(systemName: failed ? "exclamationmark.circle" : IntentIcon.symbol(for: item.intent))
                        .foregroundStyle(failed ? OrbitTheme.failed : .secondary)
                        .frame(width: 16)
                    Text(item.text).foregroundStyle(.secondary).lineLimit(1)
                    Text(item.intent).font(.caption.monospaced()).foregroundStyle(.tertiary).lineLimit(1)
                    Spacer(minLength: 4)
                    Image(systemName: "chevron.right")
                        .font(.caption2.weight(.semibold)).foregroundStyle(.tertiary)
                        .rotationEffect(.degrees(expanded ? 90 : 0))
                }
                .font(.callout)
                .padding(.vertical, 4).padding(.horizontal, 4)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            if expanded {
                VStack(alignment: .leading, spacing: 6) {
                    if item.input != .null && item.input.objectValue?.isEmpty != true {
                        Text("Input").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                        JSONText(item.input)
                    }
                    Text("Output").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                    JSONText(item.output)
                }
                .padding(10)
                .background(.black.opacity(0.25), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                .padding(.leading, 28)
            }
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("Step: \(item.text), \(item.intent)")
    }
}

enum IntentIcon {
    static func symbol(for intent: String) -> String {
        let ns = intent.split(separator: ".").first.map(String.init) ?? ""
        switch ns {
        case "mail": return "envelope"
        case "paperless": return "doc.text.magnifyingglass"
        case "web": return "globe"
        case "lmstudio", "llm", "ollama": return "cpu"
        case "nasa": return "sparkles"
        case "orbit":
            if intent.hasPrefix("orbit.service") { return "shippingbox" }
            if intent.hasPrefix("orbit.notify") { return "bell" }
            return "server.rack"
        default: return "gearshape"
        }
    }
}

// MARK: - Live turn

/// The running turn: the answer as it streams in, and what the assistant is doing.
struct LiveTurnView: View {
    let conversation: Conversation
    let live: AssistantProgress?
    @State private var showReasoning = false

    private var startedMs: Int64 { conversation.messages.last { $0.role == "user" }?.tsMs ?? conversation.updatedMs }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            if let text = live?.text, !text.isEmpty {
                MarkdownText(text: text, caret: true)
            }
            status
            if live?.stage == "thinking", let r = live?.reasoning, !r.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                Text(Self.tail(r))
                    .font(.callout).italic()
                    .foregroundStyle(.tertiary)
                    .lineLimit(showReasoning ? 12 : 2)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.leading, 26)
                    .onTapGesture { showReasoning.toggle() }
                    .transition(.opacity)
            }
        }
    }

    private var stage: String { live?.stage ?? (conversation.status == "waiting_model" ? "waiting" : "starting") }

    private var label: String {
        if let l = live?.label, !l.isEmpty { return l }
        return conversation.status == "waiting_model" ? "Waiting for the model to come online" : "Working"
    }

    private var status: some View {
        HStack(spacing: 8) {
            Image(systemName: symbol)
                .foregroundStyle(OrbitTheme.accent)
                .symbolEffect(.pulse, options: .repeating)
                .frame(width: 18)
            Text(label).foregroundStyle(.secondary).lineLimit(1)
            if live?.stage == "loading", let p = live?.progress {
                ProgressView(value: p).progressViewStyle(.linear).frame(width: 90).tint(OrbitTheme.accent)
                Text(p.formatted(.percent.precision(.fractionLength(0)))).foregroundStyle(.tertiary).monospacedDigit()
            }
            TimelineView(.periodic(from: .now, by: 1)) { ctx in
                Text(Self.elapsed(since: startedMs, now: ctx.date)).foregroundStyle(.tertiary).monospacedDigit()
            }
        }
        .font(.callout)
        .accessibilityElement(children: .combine)
    }

    private var symbol: String {
        switch stage {
        case "loading": "arrow.down.circle"
        case "reading": "text.viewfinder"
        case "thinking": "brain"
        case "writing": "pencil.line"
        case "calling": IntentIcon.symbol(for: live?.intent ?? "")
        case "waiting": "hourglass"
        default: "sparkle"
        }
    }

    static func elapsed(since ms: Int64, now: Date) -> String {
        let s = max(0, Int(now.timeIntervalSince1970 - Double(ms) / 1000))
        return s < 60 ? "\(s)s" : "\(s / 60)m \(String(format: "%02d", s % 60))s"
    }

    /// The last two lines of reasoning, trimmed.
    static func tail(_ r: String) -> String {
        let lines = r.split(whereSeparator: \.isNewline).map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
        return lines.suffix(2).joined(separator: "\n")
    }
}

// MARK: - Composer

struct Composer: View {
    let conversationID: String?
    @Binding var text: String
    let speech: SpeechInput
    let busy: Bool
    var focused: FocusState<Bool>.Binding
    let onSend: () -> Void
    let onStop: () -> Void

    private var canSend: Bool { !busy && !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }

    var body: some View {
        VStack(spacing: 6) {
            if let err = speech.error {
                Text(err).font(.caption).foregroundStyle(.orange)
            }
            HStack(alignment: .bottom, spacing: 6) {
                TextField(speech.isRecording ? "Listening…" : "Ask anything — “tell me when…” sets up a task",
                          text: $text, axis: .vertical)
                    .textFieldStyle(.plain)
                    .focusEffectDisabled()
                    .lineLimit(1...8)
                    .focused(focused)
                    .onSubmit { if canSend { onSend() } }
                    .padding(.vertical, 7)
                    .padding(.leading, 6)
                ModelPicker(conversationID: conversationID)
                pushToTalk
                if busy {
                    Button(action: onStop) {
                        Image(systemName: "stop.circle.fill").font(.system(size: 26))
                    }
                    .buttonStyle(.plain)
                    .foregroundStyle(.primary)
                    .keyboardShortcut(".", modifiers: .command)
                    .help("Stop (⌘.)")
                    .accessibilityLabel("Stop")
                } else {
                    Button(action: onSend) {
                        Image(systemName: "arrow.up.circle.fill").font(.system(size: 26))
                    }
                    .buttonStyle(.plain)
                    .foregroundStyle(canSend ? OrbitTheme.accent : Color.secondary.opacity(0.5))
                    .disabled(!canSend)
                    .keyboardShortcut(.return, modifiers: .command)
                    .help("Send (Return)")
                    .accessibilityLabel("Send")
                }
            }
            .padding(.horizontal, 8).padding(.vertical, 5)
            .background(Color.white.opacity(0.06), in: RoundedRectangle(cornerRadius: 22, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: 22, style: .continuous).strokeBorder(.white.opacity(focused.wrappedValue ? 0.18 : 0.09)))
        }
        .padding(.horizontal, 20).padding(.top, 8).padding(.bottom, 16)
        .frame(maxWidth: 780)
        .frame(maxWidth: .infinity)
        .onChange(of: speech.transcript) { _, t in if speech.isRecording || !t.isEmpty { text = t } }
    }

    /// Hold to talk (press and hold); tapping toggles for accessibility.
    private var pushToTalk: some View {
        Image(systemName: speech.isRecording ? "waveform.circle.fill" : "mic")
            .font(.system(size: speech.isRecording ? 26 : 17))
            .frame(width: 30, height: 30)
            .foregroundStyle(speech.isRecording ? Color.red : Color.secondary)
            .scaleEffect(1 + CGFloat(speech.level) * 0.25)
            .animation(.easeOut(duration: 0.1), value: speech.level)
            .contentShape(Circle())
            .gesture(
                LongPressGesture(minimumDuration: 0.15)
                    .onEnded { _ in Task { await speech.start() } }
                    .sequenced(before: DragGesture(minimumDistance: 0).onEnded { _ in speech.stop() })
            )
            .onTapGesture { if speech.isRecording { speech.stop() } else { Task { await speech.start() } } }
            .help("Dictate (hold to talk)")
            .accessibilityLabel(speech.isRecording ? "Stop dictation" : "Dictate")
            .accessibilityHint("On-device speech recognition")
            .accessibilityAddTraits(.isButton)
    }
}

// MARK: - Model picker

/// Auto (quick and work tiers) or one of the chat models Local AI has downloaded.
/// Applies to the chat's next question and stays with the chat.
struct ModelPicker: View {
    @Environment(AppModel.self) private var model
    let conversationID: String?

    private var selected: String { model.chatModel(for: conversationID) }

    var body: some View {
        let info = model.assistantModels
        Menu {
            Button { model.setChatModel("", for: conversationID) } label: {
                choice("Auto", detail: autoDetail(info), on: selected.isEmpty)
            }
            Section("Downloaded models") {
                ForEach(info?.models ?? []) { m in
                    Button { model.setChatModel(m.id, for: conversationID) } label: {
                        choice(m.title == m.id ? shortModelName(m.id) : m.title, detail: detail(m, auto: info?.auto), on: selected == m.id)
                    }
                }
                if let err = info?.error {
                    Text(err)
                } else if info == nil {
                    Text("Loading…")
                }
            }
        } label: {
            HStack(spacing: 4) {
                Image(systemName: selected.isEmpty ? "sparkles" : "cpu")
                Text(selected.isEmpty ? "Auto" : shortModelName(selected)).lineLimit(1)
            }
            .font(.callout)
            .foregroundStyle(selected.isEmpty ? Color.secondary : OrbitTheme.accent)
        }
        .menuStyle(.button)
        .buttonStyle(.borderless)
        .menuIndicator(.visible)
        .fixedSize()
        .frame(height: 30)
        .help("Model for this chat")
        .accessibilityLabel("Model: \(selected.isEmpty ? "Auto" : selected)")
        .task { if model.assistantModels == nil { await model.refreshAssistantModels() } }
    }

    @ViewBuilder
    private func choice(_ title: String, detail: String, on: Bool) -> some View {
        if on { Image(systemName: "checkmark") }
        Text(title)
        if !detail.isEmpty { Text(detail) }
    }

    private func autoDetail(_ info: AssistantModels?) -> String {
        guard let a = info?.auto, !a.quick.isEmpty else { return "Quick model, work model for harder questions" }
        if a.work.isEmpty || a.work == a.quick { return shortModelName(a.quick) }
        return "\(shortModelName(a.quick)), \(shortModelName(a.work)) for harder questions"
    }

    private func detail(_ m: AssistantModels.Model, auto: AssistantModels.Auto?) -> String {
        var parts: [String] = []
        if m.title != m.id { parts.append(m.id) }
        if m.id == auto?.quick { parts.append("quick model") } else if m.id == auto?.work { parts.append("work model") }
        if m.loaded { parts.append("loaded") }
        if m.sizeBytes > 0 { parts.append(ByteCountFormatter.string(fromByteCount: Int64(m.sizeBytes), countStyle: .file)) }
        if m.vision { parts.append("sees images") }
        return parts.joined(separator: " · ")
    }
}

// MARK: - Empty state

struct EmptyAssistant: View {
    let onPick: (String) -> Void
    private let suggestions: [(String, String)] = [
        ("envelope", "What's my most recent email?"),
        ("doc.text.magnifyingglass", "What did I pay for electricity last year?"),
        ("bell.badge", "Tell me when the Steuerbescheid arrives"),
        ("arrow.clockwise", "Restart uptime-kuma"),
    ]

    var body: some View {
        VStack(spacing: 18) {
            Image(systemName: "sparkles")
                .font(.system(size: 28, weight: .medium))
                .foregroundStyle(OrbitTheme.accent)
                .frame(width: 60, height: 60)
                .background(OrbitTheme.accent.opacity(0.12), in: Circle())
            Text("How can I help?").font(.title.weight(.semibold))
            Text("Runs on your own models. Reads freely, asks before changing anything, and turns “tell me when…” into standing tasks.")
                .multilineTextAlignment(.center)
                .foregroundStyle(.secondary)
                .frame(maxWidth: 440)
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 220), spacing: 10)], spacing: 10) {
                ForEach(suggestions, id: \.1) { icon, s in
                    Button { onPick(s) } label: {
                        VStack(alignment: .leading, spacing: 8) {
                            Image(systemName: icon).foregroundStyle(OrbitTheme.accent)
                            Text(s).foregroundStyle(.primary).multilineTextAlignment(.leading)
                        }
                        .padding(12)
                        .frame(maxWidth: .infinity, minHeight: 74, alignment: .topLeading)
                        .background(.white.opacity(0.05), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        .overlay(RoundedRectangle(cornerRadius: 12, style: .continuous).strokeBorder(.white.opacity(0.07)))
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                }
            }
            .frame(maxWidth: 560)
            .padding(.top, 8)
        }
        .padding(24)
    }
}

// MARK: - Helpers

enum Clipboard {
    static func copy(_ s: String) {
        #if os(macOS)
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(s, forType: .string)
        #else
        UIPasteboard.general.string = s
        #endif
    }
}

/// Wrapping row of chips.
struct FlowLayout: Layout {
    var spacing: CGFloat = 6

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let rows = arrange(subviews, width: proposal.width ?? .infinity)
        return CGSize(width: rows.map(\.width).max() ?? 0, height: rows.reduce(0) { $0 + $1.height } + spacing * CGFloat(max(0, rows.count - 1)))
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        var y = bounds.minY
        for row in arrange(subviews, width: bounds.width) {
            var x = bounds.minX
            for i in row.indices {
                let size = subviews[i].sizeThatFits(.unspecified)
                subviews[i].place(at: CGPoint(x: x, y: y), proposal: ProposedViewSize(size))
                x += size.width + spacing
            }
            y += row.height + spacing
        }
    }

    private struct Row { var indices: [Int] = []; var width: CGFloat = 0; var height: CGFloat = 0 }

    private func arrange(_ subviews: Subviews, width: CGFloat) -> [Row] {
        var rows: [Row] = [Row()]
        for i in subviews.indices {
            let size = subviews[i].sizeThatFits(.unspecified)
            if !rows[rows.count - 1].indices.isEmpty && rows[rows.count - 1].width + spacing + size.width > width {
                rows.append(Row())
            }
            var r = rows[rows.count - 1]
            r.width += (r.indices.isEmpty ? 0 : spacing) + size.width
            r.height = max(r.height, size.height)
            r.indices.append(i)
            rows[rows.count - 1] = r
        }
        return rows
    }
}
