import OrbitKit
import SwiftUI

// MARK: - Theme

public enum OrbitTheme {
    public static let accent = Color(red: 0.45, green: 0.62, blue: 1.0)
    public static let space = Color(red: 0.02, green: 0.03, blue: 0.07)
    public static let panel = Color(red: 0.07, green: 0.09, blue: 0.16)

    public static func color(_ state: RunState) -> Color {
        switch state {
        case .running: Color(red: 0.22, green: 0.85, blue: 0.66)
        case .starting: Color(red: 1.0, green: 0.72, blue: 0.22)
        case .stopped: Color.gray
        case .failed: Color(red: 1.0, green: 0.36, blue: 0.36)
        case .unknown: Color.purple.opacity(0.7)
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
    public static func pct(_ v: Double) -> String { "\(Int(v.rounded()))%" }
    public static func date(_ ms: Int64) -> Date { Date(timeIntervalSince1970: Double(ms) / 1000) }
    public static func relative(_ ms: Int64) -> String {
        guard ms > 0 else { return "—" }
        let now = Date()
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
            .fill(OrbitTheme.color(state))
            .frame(width: 8, height: 8)
            .shadow(color: OrbitTheme.color(state).opacity(0.7), radius: 3)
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
    /// Space background used behind most screens.
    public func orbitBackground() -> some View {
        background(
            LinearGradient(colors: [OrbitTheme.space, Color(red: 0.04, green: 0.05, blue: 0.11)], startPoint: .top, endPoint: .bottom)
                .ignoresSafeArea()
        )
    }
}
