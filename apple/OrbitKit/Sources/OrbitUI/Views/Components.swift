import OrbitKit
import SwiftUI

// MARK: - Theme

public enum OrbitTheme {
    public static let accent = Color(red: 0.45, green: 0.62, blue: 1.0)
    public static let space = Color(red: 0.02, green: 0.03, blue: 0.07)
    public static let panel = Color(red: 0.07, green: 0.09, blue: 0.16)
    /// Graphite behind Mission Control (matches the topology clear color).
    public static let canvas = Color(red: 0.047, green: 0.051, blue: 0.067)

    public static let running = Color(red: 0.384, green: 0.839, blue: 0.678)
    public static let starting = Color(red: 0.941, green: 0.722, blue: 0.384)
    public static let stopped = Color(red: 0.42, green: 0.44, blue: 0.50)
    public static let failed = Color(red: 1.0, green: 0.478, blue: 0.431)
    public static let cpu = Color(red: 0.62, green: 0.71, blue: 1.0)
    public static let memory = Color(red: 0.79, green: 0.71, blue: 1.0)
    public static let disk = Color(red: 0.56, green: 0.83, blue: 0.91)

    public static func color(_ state: RunState) -> Color {
        switch state {
        case .running: running
        case .starting: starting
        case .stopped: stopped
        case .failed: failed
        case .unknown: Color(red: 0.70, green: 0.62, blue: 0.90)
        }
    }

    public static func color(_ p: Permission) -> Color {
        switch p { case .read: .teal; case .write: .orange; case .destructive: .red }
    }

    public static func color(level: String) -> Color {
        switch level { case "warn": .orange; case "error": .red; default: Color(red: 0.22, green: 0.85, blue: 0.66) }
    }

    public static func symbol(_ state: RunState) -> String {
        switch state {
        case .running: "checkmark.circle.fill"
        case .starting: "arrow.triangle.2.circlepath.circle.fill"
        case .stopped: "stop.circle.fill"
        case .failed: "exclamationmark.octagon.fill"
        case .unknown: "questionmark.circle.fill"
        }
    }
}

// MARK: - Formatting

public enum Fmt {
    public static func bytes(_ b: UInt64) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(clamping: b), countStyle: .memory)
    }
    public static func rate(_ bps: Double) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(bps), countStyle: .binary) + "/s"
    }
    /// "3.4 GB", "149 GB": one decimal below 10, none above.
    public static func shortBytes(_ b: UInt64) -> String {
        let units = ["B", "KB", "MB", "GB", "TB", "PB"]
        var v = Double(b), i = 0
        while v >= 1024 && i < units.count - 1 { v /= 1024; i += 1 }
        return v < 10 && i > 0 ? String(format: "%.1f %@", v, units[i]) : String(format: "%.0f %@", v, units[i])
    }
    /// "↓387 ↑234 KB/s" (shared unit) or "↓1.2 MB/s ↑87 KB/s".
    public static func ratePair(_ rx: Double, _ tx: Double) -> String {
        func split(_ bps: Double) -> (String, String) {
            let units = ["B/s", "KB/s", "MB/s", "GB/s"]
            var v = max(0, bps), i = 0
            while v >= 1024 && i < units.count - 1 { v /= 1024; i += 1 }
            return (v < 10 && i > 0 ? String(format: "%.1f", v) : String(format: "%.0f", v), units[i])
        }
        let (a, ua) = split(rx), (b, ub) = split(tx)
        return ua == ub ? "↓\(a) ↑\(b) \(ua)" : "↓\(a) \(ua) ↑\(b) \(ub)"
    }
    public static func pct(_ v: Double) -> String { "\(Int(v.rounded()))%" }
    public static func date(_ ms: Int64) -> Date { Date(timeIntervalSince1970: Double(ms) / 1000) }
    public static func relative(_ ms: Int64) -> String {
        guard ms > 0 else { return "—" }
        let now = Date()
        // The formatter says "in 0 seconds" for clocks a few ms apart.
        if now.timeIntervalSince(date(ms)) < 10 { return "just now" }
        return RelativeDateTimeFormatter().localizedString(for: min(date(ms), now), relativeTo: now)
    }
    public static func uptime(_ secs: UInt64) -> String {
        let d = secs / 86_400, h = (secs % 86_400) / 3600, m = (secs % 3600) / 60
        if d > 0 { return "\(d)d \(h)h" }
        if h > 0 { return "\(h)h \(m)m" }
        return "\(m)m"
    }
}

// MARK: - Small views

public struct StateBadge: View {
    let state: RunState
    public init(_ state: RunState) { self.state = state }
    public var body: some View {
        Label(state.rawValue.capitalized, systemImage: OrbitTheme.symbol(state))
            .font(.caption.weight(.semibold))
            .foregroundStyle(OrbitTheme.color(state))
            .padding(.horizontal, 8).padding(.vertical, 3)
            .background(OrbitTheme.color(state).opacity(0.14), in: Capsule())
            .accessibilityLabel("State: \(state.rawValue)")
    }
}

public struct StateDot: View {
    let state: RunState
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var pulse = false
    public init(_ state: RunState) { self.state = state }
    public var body: some View {
        Circle()
            .fill(state == .stopped ? Color.clear : OrbitTheme.color(state))
            .overlay { if state == .stopped { Circle().strokeBorder(OrbitTheme.stopped, lineWidth: 1.5) } }
            .frame(width: 7, height: 7)
            .scaleEffect(state == .starting && pulse ? 1.35 : 1)
            .animation(state == .starting && !reduceMotion ? .easeInOut(duration: 0.6).repeatForever() : .default, value: pulse)
            .onAppear { pulse = true }
            .accessibilityHidden(true)
    }
}

public struct PermissionBadge: View {
    let permission: Permission
    public init(_ p: Permission) { permission = p }
    public var body: some View {
        Text(permission.rawValue)
            .font(.caption2.weight(.bold)).textCase(.uppercase)
            .foregroundStyle(OrbitTheme.color(permission))
            .padding(.horizontal, 6).padding(.vertical, 2)
            .background(OrbitTheme.color(permission).opacity(0.15), in: RoundedRectangle(cornerRadius: 4))
            .accessibilityLabel("\(permission.rawValue) permission")
    }
}

public struct TierBadge: View {
    let tier: Tier
    public init(_ t: Tier) { tier = t }
    public var body: some View {
        Label(tier == .quick ? "quick" : "work", systemImage: tier == .quick ? "hare" : "tortoise")
            .font(.caption2.weight(.semibold))
            .foregroundStyle(tier == .quick ? Color.teal : Color.purple)
            .padding(.horizontal, 6).padding(.vertical, 2)
            .background((tier == .quick ? Color.teal : Color.purple).opacity(0.14), in: Capsule())
            .accessibilityLabel("\(tier.rawValue) model tier")
    }
}

/// A rounded "glass" card used across the app.
public struct Card<Content: View>: View {
    let content: Content
    public init(@ViewBuilder content: () -> Content) { self.content = content() }
    public var body: some View {
        content
            .padding(14)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: 14, style: .continuous).strokeBorder(.white.opacity(0.08)))
    }
}

public struct MetricTile: View {
    let label: String
    let value: String
    var symbol: String?
    public init(_ label: String, _ value: String, symbol: String? = nil) {
        self.label = label; self.value = value; self.symbol = symbol
    }
    public var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack(spacing: 4) {
                if let symbol { Image(systemName: symbol).imageScale(.small) }
                Text(label)
            }
            .font(.caption).foregroundStyle(.secondary)
            Text(value).font(.headline.monospacedDigit())
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .combine)
    }
}

public struct GlanceCard: View {
    let glance: Glance
    public init(_ g: Glance) { glance = g }
    public var body: some View {
        Card {
            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    Circle().fill(OrbitTheme.color(level: glance.level)).frame(width: 7, height: 7)
                    Text(glance.title).font(.subheadline.weight(.semibold))
                    Spacer()
                    Text(Fmt.relative(glance.updatedMs)).font(.caption2).foregroundStyle(.tertiary)
                }
                Text(glance.summary).font(.callout).foregroundStyle(.secondary)
                if !glance.metrics.isEmpty {
                    HStack(alignment: .top) {
                        ForEach(glance.metrics, id: \.label) { m in MetricTile(m.label, m.value) }
                    }
                }
            }
        }
        .accessibilityElement(children: .combine)
    }
}

public struct BannerView: View {
    let banner: AppModel.Banner
    public var body: some View {
        Label(banner.text, systemImage: banner.isError ? "exclamationmark.triangle.fill" : "checkmark.circle.fill")
            .font(.callout.weight(.medium))
            .padding(.horizontal, 14).padding(.vertical, 10)
            .background(.regularMaterial, in: Capsule())
            .overlay(Capsule().strokeBorder((banner.isError ? Color.red : Color.green).opacity(0.4)))
            .shadow(radius: 12)
            .accessibilityAddTraits(.isStaticText)
    }
}

/// JSON rendered as monospaced text.
public struct JSONText: View {
    let value: JSONValue
    public init(_ v: JSONValue) { value = v }
    public var body: some View {
        Text(value.prettyString)
            .font(.caption.monospaced())
            .textSelection(.enabled)
            .frame(maxWidth: .infinity, alignment: .leading)
    }
}

extension View {
    /// Translucent graphite panel with a hairline border (cards floating over the map).
    public func orbitPanel(radius: CGFloat = 14) -> some View {
        let shape = RoundedRectangle(cornerRadius: radius, style: .continuous)
        return background(Color(red: 0.118, green: 0.125, blue: 0.157).opacity(0.72), in: shape)
            .background(.ultraThinMaterial, in: shape)
            .overlay(shape.strokeBorder(.white.opacity(0.07)))
    }

    /// Space background used behind most screens.
    public func orbitBackground() -> some View {
        background(
            LinearGradient(colors: [OrbitTheme.space, Color(red: 0.04, green: 0.05, blue: 0.11)], startPoint: .top, endPoint: .bottom)
                .ignoresSafeArea()
        )
    }
}
