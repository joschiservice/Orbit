import OrbitKit
import SwiftUI
import WidgetKit

/// Node status from the app-group snapshot the app writes (`widget-snapshot.json`).
struct SnapshotEntry: TimelineEntry {
    let date: Date
    let snapshot: WidgetSnapshot
    let isPlaceholder: Bool
}

struct SnapshotProvider: TimelineProvider {
    func placeholder(in context: Context) -> SnapshotEntry {
        SnapshotEntry(date: .now, snapshot: .placeholder, isPlaceholder: true)
    }

    func getSnapshot(in context: Context, completion: @escaping (SnapshotEntry) -> Void) {
        completion(entry(preview: context.isPreview))
    }

    func getTimeline(in context: Context, completion: @escaping (Timeline<SnapshotEntry>) -> Void) {
        completion(Timeline(entries: [entry(preview: false)], policy: .after(.now.addingTimeInterval(15 * 60))))
    }

    private func entry(preview: Bool) -> SnapshotEntry {
        if let s = WidgetSnapshot.load() { return SnapshotEntry(date: .now, snapshot: s, isPlaceholder: false) }
        return SnapshotEntry(date: .now, snapshot: .placeholder, isPlaceholder: true)
    }
}

struct OrbitStatusWidgetView: View {
    @Environment(\.widgetFamily) private var family
    let entry: SnapshotEntry

    private var snap: WidgetSnapshot { entry.snapshot }
    private var failing: [String] { snap.nodes.flatMap(\.failing) }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Image(systemName: "circle.hexagongrid.fill").foregroundStyle(.blue)
                Text("Orbit").font(.headline)
                Spacer()
                if snap.pendingApprovals > 0 {
                    Label("\(snap.pendingApprovals)", systemImage: "checkmark.shield").font(.caption.bold()).foregroundStyle(.orange)
                }
            }
            if family == .systemSmall {
                small
            } else {
                ForEach(snap.nodes.prefix(family == .systemLarge ? 8 : 3)) { n in nodeRow(n) }
                Spacer(minLength: 0)
                footer
            }
        }
        .redacted(reason: entry.isPlaceholder ? .placeholder : [])
        .containerBackground(for: .widget) {
            LinearGradient(colors: [Color(red: 0.03, green: 0.04, blue: 0.10), Color(red: 0.07, green: 0.06, blue: 0.18)],
                           startPoint: .top, endPoint: .bottom)
        }
        .widgetURL(URL(string: "orbit://mission"))
    }

    private var small: some View {
        VStack(alignment: .leading, spacing: 4) {
            let online = snap.nodes.filter(\.online).count
            Text("\(online)/\(snap.nodes.count)").font(.system(size: 34, weight: .bold, design: .rounded))
            Text("nodes online").font(.caption).foregroundStyle(.secondary)
            Spacer(minLength: 0)
            if failing.isEmpty {
                Label("All services OK", systemImage: "checkmark.circle.fill").font(.caption2).foregroundStyle(.green)
            } else {
                Label("\(failing.count) failing", systemImage: "exclamationmark.octagon.fill").font(.caption2).foregroundStyle(.red)
            }
        }
    }

    private func nodeRow(_ n: WidgetSnapshot.Node) -> some View {
        HStack(spacing: 8) {
            Circle().fill(n.online ? Color.green : Color.gray).frame(width: 7, height: 7)
            Text(n.name + (n.anchor ? " ⚓︎" : "")).font(.subheadline.weight(.medium)).lineLimit(1)
            Spacer()
            if n.online {
                Gauge(value: min(n.cpuPct, 100), in: 0...100) { Text("CPU") }
                    .gaugeStyle(.accessoryLinearCapacity).tint(n.cpuPct > 80 ? .red : .teal).frame(width: 54)
                Text("\(n.servicesRunning)/\(n.servicesTotal)").font(.caption.monospacedDigit()).foregroundStyle(.secondary)
            } else {
                Text("offline").font(.caption).foregroundStyle(.secondary)
            }
        }
    }

    private var footer: some View {
        HStack {
            if failing.isEmpty {
                Label("All services OK", systemImage: "checkmark.circle.fill").foregroundStyle(.green)
            } else {
                Label(failing.joined(separator: ", "), systemImage: "exclamationmark.octagon.fill").foregroundStyle(.red).lineLimit(1)
            }
            Spacer()
            Text(Date(timeIntervalSince1970: Double(snap.updatedMs) / 1000), style: .relative).foregroundStyle(.tertiary)
        }
        .font(.caption2)
    }
}

struct OrbitStatusWidget: Widget {
    var body: some WidgetConfiguration {
        StaticConfiguration(kind: "dev.orbit.status", provider: SnapshotProvider()) { entry in
            OrbitStatusWidgetView(entry: entry)
        }
        .configurationDisplayName("Orbit Status")
        .description("Your nodes and services at a glance.")
        .supportedFamilies([.systemSmall, .systemMedium, .systemLarge])
    }
}

@main
struct OrbitWidgets: WidgetBundle {
    var body: some Widget { OrbitStatusWidget() }
}
