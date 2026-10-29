import Foundation

// Plain-words renderings of compiled standing tasks (shown in draft cards and the
// task editor next to the agent-provided `explanation`).

public extension Trigger {
    var plainWords: String {
        switch self {
        case .interval(let s): return "Every \(Self.duration(s))"
        case let .cron(expr, tz): return "On schedule “\(expr)”\(tz.isEmpty ? "" : " (\(tz))")"
        case let .event(name, filter):
            return "When \(name) happens" + (filter.map { ", if \($0.plainWords)" } ?? "")
        }
    }

    static func duration(_ secs: UInt64) -> String {
        switch secs {
        case 0..<60: return "\(secs) seconds"
        case 60..<3600: return secs % 60 == 0 ? (secs == 60 ? "minute" : "\(secs / 60) minutes") : "\(secs) seconds"
        case 3600..<86_400: return secs % 3600 == 0 ? (secs == 3600 ? "hour" : "\(secs / 3600) hours") : "\(secs / 60) minutes"
        default: return secs % 86_400 == 0 ? (secs == 86_400 ? "day" : "\(secs / 86_400) days") : "\(secs / 3600) hours"
        }
    }
}

public extension Condition {
    var plainWords: String {
        switch self {
        case let .compare(path, cmp, value): return "\(Self.friendly(path)) \(cmp.symbol) \(value.displayString)"
        case let .contains(path, needle): return "\(Self.friendly(path)) contains “\(needle)”"
        case .changed(let path): return "\(Self.friendly(path)) changed since last time"
        case .exists(let path): return "\(Self.friendly(path)) exists"
        case .and(let all): return all.map(\.plainWords).joined(separator: " and ")
        case .or(let any): return any.map(\.plainWords).joined(separator: " or ")
        case .not(let cond): return "not (\(cond.plainWords))"
        }
    }

    static func friendly(_ path: String) -> String {
        path.replacingOccurrences(of: "event.payload.", with: "event ")
            .replacingOccurrences(of: "result.", with: "")
            .replacingOccurrences(of: "_", with: " ")
    }
}

public extension Check {
    var plainWords: String {
        let call = intent.isEmpty ? "Use the event" : "Call \(intent)\(input.objectValue?.isEmpty == false ? " with \(input.compactString)" : "")"
        guard let condition else { return call }
        return "\(call); matches when \(condition.plainWords)"
    }
}

public extension TaskAction {
    var plainWords: String {
        switch self {
        case let .notify(title, body, _): return "Notify you: “\(title)”\(body.isEmpty ? "" : " — \(body)")"
        case let .intent(intent, input): return "Run \(intent) \(input.compactString)"
        case let .askFirst(intent, _, prompt): return "Ask you first (“\(prompt)”), then run \(intent)"
        }
    }
    var intentName: String? {
        switch self {
        case .notify: nil
        case .intent(let i, _), .askFirst(let i, _, _): i
        }
    }
}

public extension TaskEnd {
    var plainWords: String {
        switch self {
        case .afterFirstMatch: return "Stop after the first match"
        case .onDate(let at):
            let d = Date(timeIntervalSince1970: Double(at) / 1000)
            return "Stop on \(d.formatted(date: .abbreviated, time: .shortened))"
        case .never: return "Keep running until you delete it"
        }
    }
}

public extension TaskSpec {
    /// Generated summary used when the agent's `explanation` is empty or stale.
    var plainWords: String {
        var parts = ["\(trigger.plainWords): \(check.plainWords.prefix(1).lowercased() + check.plainWords.dropFirst())."]
        if let fuzzy { parts.append("Then ask the \(fuzzy.tier.rawValue) model: “\(fuzzy.question)”") }
        parts.append(action.plainWords + ".")
        parts.append(end.plainWords + ".")
        return parts.joined(separator: " ")
    }
}

public extension TaskState {
    var label: String {
        switch self { case .draft: "Draft"; case .armed: "Armed"; case .paused: "Paused"; case .done: "Done" }
    }
}
