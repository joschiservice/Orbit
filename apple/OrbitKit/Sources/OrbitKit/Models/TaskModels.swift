import Foundation

// Mirrors `crates/orbit-core/src/task.rs`.

public struct TaskSpec: Codable, Sendable, Hashable, Identifiable {
    public var id: String
    public var title: String
    public var request: String
    public var explanation: String
    public var trigger: Trigger
    public var check: Check
    public var fuzzy: FuzzyCheck?
    public var action: TaskAction
    public var end: TaskEnd
    public var state: TaskState
    public var createdMs: Int64 = 0
    public var createdBy: String = ""

    enum CodingKeys: String, CodingKey {
        case id, title, request, explanation, trigger, check, fuzzy, action, end, state
        case createdMs = "created_ms", createdBy = "created_by"
    }

    public init(id: String, title: String, request: String, explanation: String, trigger: Trigger, check: Check,
                fuzzy: FuzzyCheck? = nil, action: TaskAction, end: TaskEnd, state: TaskState,
                createdMs: Int64 = Clock.nowMs, createdBy: String = "") {
        self.id = id; self.title = title; self.request = request; self.explanation = explanation
        self.trigger = trigger; self.check = check; self.fuzzy = fuzzy; self.action = action; self.end = end
        self.state = state; self.createdMs = createdMs; self.createdBy = createdBy
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        title = c.lenient(.title, "")
        request = c.lenient(.request, "")
        explanation = c.lenient(.explanation, "")
        trigger = try c.decode(Trigger.self, forKey: .trigger)
        check = c.lenient(.check, Check())
        fuzzy = c.optional(.fuzzy)
        action = try c.decode(TaskAction.self, forKey: .action)
        end = c.lenient(.end, .never)
        state = c.lenient(.state, .draft)
        createdMs = c.lenient(.createdMs, 0)
        createdBy = c.lenient(.createdBy, "")
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(id, forKey: .id); try c.encode(title, forKey: .title); try c.encode(request, forKey: .request)
        try c.encode(explanation, forKey: .explanation); try c.encode(trigger, forKey: .trigger)
        try c.encode(check, forKey: .check)
        if let fuzzy { try c.encode(fuzzy, forKey: .fuzzy) } else { try c.encodeNil(forKey: .fuzzy) }
        try c.encode(action, forKey: .action); try c.encode(end, forKey: .end); try c.encode(state, forKey: .state)
        try c.encode(createdMs, forKey: .createdMs); try c.encode(createdBy, forKey: .createdBy)
    }
}

/// `#[serde(tag = "type")] enum Trigger`
public enum Trigger: Codable, Sendable, Hashable {
    case interval(everySecs: UInt64)
    case cron(expr: String, tz: String = "")
    case event(name: String, filter: Condition? = nil)

    enum CodingKeys: String, CodingKey { case type, everySecs = "every_secs", expr, tz, name, filter }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let type = try c.decode(String.self, forKey: .type)
        switch type {
        case "interval": self = .interval(everySecs: try c.decode(UInt64.self, forKey: .everySecs))
        case "cron": self = .cron(expr: try c.decode(String.self, forKey: .expr), tz: c.lenient(.tz, ""))
        case "event": self = .event(name: try c.decode(String.self, forKey: .name), filter: c.optional(.filter))
        default: throw DecodingError.dataCorruptedError(forKey: .type, in: c, debugDescription: "unknown trigger \(type)")
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .interval(let s): try c.encode("interval", forKey: .type); try c.encode(s, forKey: .everySecs)
        case let .cron(expr, tz):
            try c.encode("cron", forKey: .type); try c.encode(expr, forKey: .expr); try c.encode(tz, forKey: .tz)
        case let .event(name, filter):
            try c.encode("event", forKey: .type); try c.encode(name, forKey: .name)
            if let filter { try c.encode(filter, forKey: .filter) } else { try c.encodeNil(forKey: .filter) }
        }
    }
}

/// Deterministic part of a task check.
public struct Check: Codable, Sendable, Hashable {
    public var intent: String = ""
    public var input: JSONValue = .null
    public var condition: Condition?

    enum CodingKeys: String, CodingKey { case intent, input, condition }

    public init(intent: String = "", input: JSONValue = .null, condition: Condition? = nil) {
        self.intent = intent; self.input = input; self.condition = condition
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        intent = c.lenient(.intent, ""); input = c.lenient(.input, .null); condition = c.optional(.condition)
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(intent, forKey: .intent); try c.encode(input, forKey: .input)
        if let condition { try c.encode(condition, forKey: .condition) } else { try c.encodeNil(forKey: .condition) }
    }
}

public enum Cmp: String, LenientStringEnum {
    case eq, ne, gt, gte, lt, lte
    public static var fallback: Cmp { .eq }
    public var symbol: String {
        switch self { case .eq: "="; case .ne: "≠"; case .gt: ">"; case .gte: "≥"; case .lt: "<"; case .lte: "≤" }
    }
}

/// `#[serde(tag = "op")] enum Condition`
public indirect enum Condition: Codable, Sendable, Hashable {
    case compare(path: String, cmp: Cmp, value: JSONValue)
    case contains(path: String, needle: String)
    case changed(path: String)
    case exists(path: String)
    case and(all: [Condition])
    case or(any: [Condition])
    case not(cond: Condition)

    enum CodingKeys: String, CodingKey { case op, path, cmp, value, needle, all, any, cond }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let op = try c.decode(String.self, forKey: .op)
        switch op {
        case "compare":
            self = .compare(path: try c.decode(String.self, forKey: .path), cmp: try c.decode(Cmp.self, forKey: .cmp),
                            value: c.lenient(.value, .null))
        case "contains":
            self = .contains(path: try c.decode(String.self, forKey: .path), needle: try c.decode(String.self, forKey: .needle))
        case "changed": self = .changed(path: try c.decode(String.self, forKey: .path))
        case "exists": self = .exists(path: try c.decode(String.self, forKey: .path))
        case "and": self = .and(all: try c.decode([Condition].self, forKey: .all))
        case "or": self = .or(any: try c.decode([Condition].self, forKey: .any))
        case "not": self = .not(cond: try c.decode(Condition.self, forKey: .cond))
        default: throw DecodingError.dataCorruptedError(forKey: .op, in: c, debugDescription: "unknown condition \(op)")
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case let .compare(path, cmp, value):
            try c.encode("compare", forKey: .op); try c.encode(path, forKey: .path); try c.encode(cmp, forKey: .cmp)
            try c.encode(value, forKey: .value)
        case let .contains(path, needle):
            try c.encode("contains", forKey: .op); try c.encode(path, forKey: .path); try c.encode(needle, forKey: .needle)
        case .changed(let path): try c.encode("changed", forKey: .op); try c.encode(path, forKey: .path)
        case .exists(let path): try c.encode("exists", forKey: .op); try c.encode(path, forKey: .path)
        case .and(let all): try c.encode("and", forKey: .op); try c.encode(all, forKey: .all)
        case .or(let any): try c.encode("or", forKey: .op); try c.encode(any, forKey: .any)
        case .not(let cond): try c.encode("not", forKey: .op); try c.encode(cond, forKey: .cond)
        }
    }
}

public struct FuzzyCheck: Codable, Sendable, Hashable {
    public var question: String
    public var tier: Tier = .quick

    enum CodingKeys: String, CodingKey { case question, tier }

    public init(question: String, tier: Tier = .quick) { self.question = question; self.tier = tier }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        question = c.lenient(.question, ""); tier = c.lenient(.tier, .quick)
    }
}

/// `#[serde(tag = "type")] enum Action`
public enum TaskAction: Codable, Sendable, Hashable {
    case notify(title: String, body: String, url: String = "")
    case intent(intent: String, input: JSONValue)
    case askFirst(intent: String, input: JSONValue, prompt: String)

    enum CodingKeys: String, CodingKey { case type, title, body, url, intent, input, prompt }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let type = try c.decode(String.self, forKey: .type)
        switch type {
        case "notify":
            self = .notify(title: c.lenient(.title, ""), body: c.lenient(.body, ""), url: c.lenient(.url, ""))
        case "intent":
            self = .intent(intent: try c.decode(String.self, forKey: .intent), input: c.lenient(.input, .null))
        case "ask_first":
            self = .askFirst(intent: try c.decode(String.self, forKey: .intent), input: c.lenient(.input, .null),
                             prompt: c.lenient(.prompt, ""))
        default: throw DecodingError.dataCorruptedError(forKey: .type, in: c, debugDescription: "unknown action \(type)")
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case let .notify(title, body, url):
            try c.encode("notify", forKey: .type); try c.encode(title, forKey: .title); try c.encode(body, forKey: .body)
            try c.encode(url, forKey: .url)
        case let .intent(intent, input):
            try c.encode("intent", forKey: .type); try c.encode(intent, forKey: .intent); try c.encode(input, forKey: .input)
        case let .askFirst(intent, input, prompt):
            try c.encode("ask_first", forKey: .type); try c.encode(intent, forKey: .intent)
            try c.encode(input, forKey: .input); try c.encode(prompt, forKey: .prompt)
        }
    }
}

/// `#[serde(tag = "type")] enum End`
public enum TaskEnd: Codable, Sendable, Hashable {
    case afterFirstMatch
    case onDate(atMs: Int64)
    case never

    enum CodingKeys: String, CodingKey { case type, atMs = "at_ms" }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let type = try c.decode(String.self, forKey: .type)
        switch type {
        case "after_first_match": self = .afterFirstMatch
        case "on_date": self = .onDate(atMs: try c.decode(Int64.self, forKey: .atMs))
        case "never": self = .never
        default: throw DecodingError.dataCorruptedError(forKey: .type, in: c, debugDescription: "unknown end \(type)")
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        switch self {
        case .afterFirstMatch: try c.encode("after_first_match", forKey: .type)
        case .onDate(let at): try c.encode("on_date", forKey: .type); try c.encode(at, forKey: .atMs)
        case .never: try c.encode("never", forKey: .type)
        }
    }
}

public enum TaskState: String, LenientStringEnum {
    case draft, armed, paused, done
    public static var fallback: TaskState { .draft }
}

public struct Grant: Codable, Sendable, Hashable, Identifiable {
    public var id: String
    public var intent: String
    public var taskID: String = ""
    public var permission: Permission
    public var createdMs: Int64
    public var expiresMs: Int64 = 0

    enum CodingKeys: String, CodingKey {
        case id, intent, taskID = "task_id", permission, createdMs = "created_ms", expiresMs = "expires_ms"
    }

    public init(id: String, intent: String, taskID: String = "", permission: Permission, createdMs: Int64,
                expiresMs: Int64 = 0) {
        self.id = id; self.intent = intent; self.taskID = taskID; self.permission = permission
        self.createdMs = createdMs; self.expiresMs = expiresMs
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id); intent = c.lenient(.intent, "")
        taskID = c.lenient(.taskID, ""); permission = c.lenient(.permission, .read)
        createdMs = c.lenient(.createdMs, 0); expiresMs = c.lenient(.expiresMs, 0)
    }
}

public enum ApprovalState: String, LenientStringEnum {
    case pending, approved, denied, expired
    public static var fallback: ApprovalState { .pending }
}

public struct Approval: Codable, Sendable, Hashable, Identifiable {
    public var id: String
    public var intent: String
    public var input: JSONValue
    public var permission: Permission
    public var summary: String
    public var caller: String
    public var conversationID: String = ""
    public var taskID: String = ""
    public var state: ApprovalState
    public var createdMs: Int64
    public var decidedMs: Int64 = 0

    enum CodingKeys: String, CodingKey {
        case id, intent, input, permission, summary, caller, conversationID = "conversation_id", taskID = "task_id"
        case state, createdMs = "created_ms", decidedMs = "decided_ms"
    }

    public init(id: String, intent: String, input: JSONValue, permission: Permission, summary: String, caller: String,
                conversationID: String = "", taskID: String = "", state: ApprovalState = .pending,
                createdMs: Int64 = Clock.nowMs, decidedMs: Int64 = 0) {
        self.id = id; self.intent = intent; self.input = input; self.permission = permission; self.summary = summary
        self.caller = caller; self.conversationID = conversationID; self.taskID = taskID; self.state = state
        self.createdMs = createdMs; self.decidedMs = decidedMs
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id); intent = c.lenient(.intent, ""); input = c.lenient(.input, .null)
        permission = c.lenient(.permission, .destructive); summary = c.lenient(.summary, "")
        caller = c.lenient(.caller, ""); conversationID = c.lenient(.conversationID, ""); taskID = c.lenient(.taskID, "")
        state = c.lenient(.state, .pending); createdMs = c.lenient(.createdMs, 0); decidedMs = c.lenient(.decidedMs, 0)
    }
}

public struct AuditEntry: Codable, Sendable, Hashable, Identifiable {
    public var id: Int64
    public var tsMs: Int64
    public var caller: String
    public var intent: String
    public var permission: Permission
    public var input: JSONValue
    /// "ok" | "error" | "denied" | "pending_approval"
    public var outcome: String
    public var detail: String = ""
    public var approvalID: String = ""
    public var node: String

    enum CodingKeys: String, CodingKey {
        case id, tsMs = "ts_ms", caller, intent, permission, input, outcome, detail, approvalID = "approval_id", node
    }

    public init(id: Int64, tsMs: Int64, caller: String, intent: String, permission: Permission, input: JSONValue,
                outcome: String, detail: String = "", approvalID: String = "", node: String) {
        self.id = id; self.tsMs = tsMs; self.caller = caller; self.intent = intent; self.permission = permission
        self.input = input; self.outcome = outcome; self.detail = detail; self.approvalID = approvalID; self.node = node
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(Int64.self, forKey: .id); tsMs = c.lenient(.tsMs, 0); caller = c.lenient(.caller, "")
        intent = c.lenient(.intent, ""); permission = c.lenient(.permission, .read); input = c.lenient(.input, .null)
        outcome = c.lenient(.outcome, ""); detail = c.lenient(.detail, ""); approvalID = c.lenient(.approvalID, "")
        node = c.lenient(.node, "")
    }
}

/// `#[serde(default)] struct Conversation`
public struct Conversation: Codable, Sendable, Hashable, Identifiable {
    public var id: String = ""
    public var createdMs: Int64 = 0
    public var updatedMs: Int64 = 0
    /// "thinking" | "waiting_approval" | "waiting_model" | "done" | "error"
    public var status: String = "thinking"
    public var messages: [ChatItem] = []
    public var draftTask: TaskSpec?
    public var pendingApprovals: [String] = []
    /// Model picked for this conversation; empty = Auto.
    public var model: String = ""

    enum CodingKeys: String, CodingKey {
        case id, createdMs = "created_ms", updatedMs = "updated_ms", status, messages, draftTask = "draft_task"
        case pendingApprovals = "pending_approvals", model
    }

    public init(id: String, createdMs: Int64 = Clock.nowMs, updatedMs: Int64 = Clock.nowMs, status: String = "thinking",
                messages: [ChatItem] = [], draftTask: TaskSpec? = nil, pendingApprovals: [String] = [], model: String = "") {
        self.id = id; self.createdMs = createdMs; self.updatedMs = updatedMs; self.status = status
        self.messages = messages; self.draftTask = draftTask; self.pendingApprovals = pendingApprovals; self.model = model
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = c.lenient(.id, ""); createdMs = c.lenient(.createdMs, 0); updatedMs = c.lenient(.updatedMs, 0)
        status = c.lenient(.status, "thinking"); messages = c.lenient(.messages, [])
        draftTask = c.optional(.draftTask); pendingApprovals = c.lenient(.pendingApprovals, [])
        model = c.lenient(.model, "")
    }

    public var isBusy: Bool { status == "thinking" || status == "waiting_model" }
    public var title: String { messages.first { $0.role == "user" }?.text ?? "New conversation" }
}

/// `assistant.models`: what Auto uses and the chat models Local AI can run.
public struct AssistantModels: Codable, Sendable, Hashable {
    public struct Auto: Codable, Sendable, Hashable {
        public var quick: String = ""
        public var work: String = ""
        public init(quick: String = "", work: String = "") { self.quick = quick; self.work = work }
        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            quick = c.lenient(.quick, ""); work = c.lenient(.work, "")
        }
    }
    public struct Model: Codable, Sendable, Hashable, Identifiable {
        public var id: String = ""
        public var title: String = ""
        public var loaded = false
        public var sizeBytes: UInt64 = 0
        public var vision = false
        enum CodingKeys: String, CodingKey { case id, title, loaded, sizeBytes = "size_bytes", vision }
        public init(id: String, title: String = "", loaded: Bool = false, sizeBytes: UInt64 = 0, vision: Bool = false) {
            self.id = id; self.title = title.isEmpty ? id : title; self.loaded = loaded; self.sizeBytes = sizeBytes; self.vision = vision
        }
        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            id = c.lenient(.id, ""); title = c.lenient(.title, ""); loaded = c.lenient(.loaded, false)
            sizeBytes = c.lenient(.sizeBytes, 0); vision = c.lenient(.vision, false)
        }
    }
    public var auto = Auto()
    public var models: [Model] = []
    /// Why the list is empty (Local AI unreachable).
    public var error: String?

    public init(auto: Auto = Auto(), models: [Model] = [], error: String? = nil) { self.auto = auto; self.models = models; self.error = error }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        auto = c.lenient(.auto, Auto()); models = c.lenient(.models, []); error = c.optional(.error)
    }
}

/// `org/model-name` → `model-name`.
public func shortModelName(_ id: String) -> String { id.split(separator: "/").last.map(String.init) ?? id }

/// Payload of the `assistant.progress` event: what the running turn is doing right now.
/// Not stored; the next `assistant.updated` with a finished status supersedes it.
public struct AssistantProgress: Codable, Sendable, Hashable {
    public var conversationID: String = ""
    /// "starting" | "loading" | "reading" | "thinking" | "writing" | "calling"
    public var stage: String = ""
    /// Ready-to-show status ("Loading gemma-4-26b-a4b", "Thinking", "Searching your mail").
    public var label: String = ""
    public var model: String = ""
    public var tier: Tier?
    /// The answer streamed so far (empty while routing or choosing a tool).
    public var text: String = ""
    /// The tail of the model's reasoning while it thinks.
    public var reasoning: String = ""
    /// Load progress 0...1 when known.
    public var progress: Double?
    /// The intent being called (stage "calling").
    public var intent: String = ""

    enum CodingKeys: String, CodingKey {
        case conversationID = "conversation_id", stage, label, model, tier, text, reasoning, progress, intent
    }

    public init(conversationID: String, stage: String, label: String, model: String = "", tier: Tier? = nil, text: String = "",
                reasoning: String = "", progress: Double? = nil, intent: String = "") {
        self.conversationID = conversationID; self.stage = stage; self.label = label; self.model = model; self.tier = tier
        self.text = text; self.reasoning = reasoning; self.progress = progress; self.intent = intent
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        conversationID = c.lenient(.conversationID, ""); stage = c.lenient(.stage, ""); label = c.lenient(.label, "")
        model = c.lenient(.model, ""); tier = c.optional(.tier); text = c.lenient(.text, "")
        reasoning = c.lenient(.reasoning, ""); progress = c.optional(.progress); intent = c.lenient(.intent, "")
    }
}

/// `#[serde(default)] struct ChatItem`
public struct ChatItem: Codable, Sendable, Hashable {
    /// "user" | "assistant" | "step" | "note" (e.g. "Stopped")
    public var role: String = ""
    public var text: String = ""
    public var tsMs: Int64 = 0
    public var intent: String = ""
    public var input: JSONValue = .null
    public var output: JSONValue = .null
    public var links: [SourceLink] = []
    public var tier: Tier?
    /// Model that wrote an assistant answer.
    public var model: String = ""

    enum CodingKeys: String, CodingKey { case role, text, tsMs = "ts_ms", intent, input, output, links, tier, model }

    public init(role: String, text: String, tsMs: Int64 = Clock.nowMs, intent: String = "", input: JSONValue = .null,
                output: JSONValue = .null, links: [SourceLink] = [], tier: Tier? = nil, model: String = "") {
        self.role = role; self.text = text; self.tsMs = tsMs; self.intent = intent; self.input = input
        self.output = output; self.links = links; self.tier = tier; self.model = model
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        role = c.lenient(.role, ""); text = c.lenient(.text, ""); tsMs = c.lenient(.tsMs, 0)
        intent = c.lenient(.intent, ""); input = c.lenient(.input, .null); output = c.lenient(.output, .null)
        links = c.lenient(.links, []); tier = c.optional(.tier); model = c.lenient(.model, "")
    }
}

/// `struct Link` (renamed: SwiftUI already has `Link`).
public struct SourceLink: Codable, Sendable, Hashable {
    public var title: String
    public var url: String
    enum CodingKeys: String, CodingKey { case title, url }
    public init(title: String, url: String) { self.title = title; self.url = url }
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        title = c.lenient(.title, ""); url = c.lenient(.url, "")
    }
}

public struct TaskRun: Codable, Sendable, Hashable {
    public var taskID: String
    public var tsMs: Int64
    /// "no_match" | "matched" | "waiting_model" | "error" | "rate_limited"
    public var outcome: String
    public var detail: String

    enum CodingKeys: String, CodingKey { case taskID = "task_id", tsMs = "ts_ms", outcome, detail }

    public init(taskID: String, tsMs: Int64, outcome: String, detail: String) {
        self.taskID = taskID; self.tsMs = tsMs; self.outcome = outcome; self.detail = detail
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        taskID = c.lenient(.taskID, ""); tsMs = c.lenient(.tsMs, 0); outcome = c.lenient(.outcome, "")
        detail = c.lenient(.detail, "")
    }
}
