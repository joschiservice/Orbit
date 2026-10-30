import Charts
import OrbitKit
import SwiftUI

/// Home: a one-line status, the live topology, things that need attention, and an
/// inspector for the selection.
public struct MissionControlView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.horizontalSizeClass) private var sizeClass
    @State private var fitRequest = 0
    @State private var zoomRequest = 0
    @State private var zoomDelta: CGFloat = 1
    @State private var mode: Mode = .map

    enum Mode: String, CaseIterable, Identifiable { case map = "Map", list = "List"; var id: String { rawValue } }

    public init() {}

    private var compact: Bool { sizeClass == .compact }
    private var inspectorWidth: CGFloat { compact ? 0 : 388 }
    private var showsInspector: Bool { !compact && model.selection != nil }

    public var body: some View {
        @Bindable var model = model
        NavigationStack(path: $model.servicePath) {
            ZStack(alignment: .topLeading) {
                OrbitTheme.canvas.ignoresSafeArea()
                switch mode {
                case .map:
                    topology.ignoresSafeArea(edges: compact ? [] : .top)
                case .list:
                    TopologyListView()
                        .scrollContentBackground(.hidden)
                        .padding(.top, compact ? 96 : 118)
                        .padding(.trailing, showsInspector ? inspectorWidth : 0)
                }
                StatusHeader(compact: compact)
                    .padding(.horizontal, compact ? 16 : 32)
                    .padding(.top, compact ? 8 : 24)
                    .padding(.trailing, showsInspector ? inspectorWidth : 0)
                VStack(alignment: .leading) {
                    Spacer()
                    HStack(alignment: .bottom) {
                        AttentionStack(limit: compact ? 1 : 3, compact: compact)
                            .frame(maxWidth: compact ? .infinity : 380)
                            .padding(.trailing, compact ? 72 : 0)   // clear of the floating search button
                        Spacer(minLength: 12)
                        if mode == .map && !compact { mapControls }
                    }
                }
                .padding(compact ? 12 : 24)
                .padding(.trailing, showsInspector ? inspectorWidth : 0)
                if showsInspector, let sel = model.selection {
                    HStack {
                        Spacer()
                        InspectorPanel(selection: sel)
                            .frame(width: inspectorWidth - 16)
                            .orbitPanel()
                            .padding(.vertical, 16).padding(.trailing, 16)
                            .transition(.move(edge: .trailing).combined(with: .opacity))
                    }
                }
            }
            .animation(reduceMotion ? nil : .spring(response: 0.45, dampingFraction: 0.85), value: model.selection)
            .animation(reduceMotion ? nil : .easeInOut(duration: 0.25), value: mode)
            .sheet(isPresented: Binding(get: { compact && model.selection != nil && model.servicePath.isEmpty },
                                        set: { if !$0 { model.selection = nil } })) {
                if let sel = model.selection {
                    NavigationStack {
                        InspectorPanel(selection: sel)
                            .background(OrbitTheme.canvas.ignoresSafeArea())
                    }
                    .presentationDetents([.medium, .large])
                    .presentationBackground(.ultraThinMaterial)
                }
            }
            .navigationTitle("Mission Control")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar(.visible, for: .navigationBar)
            #endif
            .toolbar { toolbar }
            .navigationDestination(for: String.self) { name in
                ServiceDetailView(serviceName: name)
            }
        }
    }

    private var topology: some View {
        TopologyMetalView(
            input: TopologyInput(nodes: model.nodes, services: model.services,
                                 icons: model.config.services.mapValues(\.icon),
                                 selection: model.selection,
                                 clientName: model.config.devices[model.api.deviceID]?.name ?? "This device",
                                 reduceMotion: reduceMotion, trailingInset: showsInspector ? inspectorWidth : 0,
                                 topInset: compact ? 90 : 120, bottomInset: attentionInset,
                                 fitRequest: fitRequest, zoomRequest: zoomRequest, zoomDelta: zoomDelta),
            onSelect: { sel in model.selection = sel },
            onOpen: { sel in
                if case .service(let name) = sel { model.servicePath = [name] } else { model.selection = sel }
            })
            .background(OrbitTheme.canvas)
            .accessibilityRepresentation {
                TopologyListView()
            }
            .dropDestination(for: URL.self) { urls, _ in
                for url in urls { CaptureSupport.capture(fileURL: url, model: model) }
                return !urls.isEmpty
            }
    }

    /// Space the attention cards take at the bottom, so fitting keeps the map clear of them.
    private var attentionInset: CGFloat {
        let n = min(AttentionStack.items(model).count, compact ? 1 : 3)
        return n == 0 ? 0 : CGFloat(n) * 66 + 24
    }

    private var mapControls: some View {
        HStack(spacing: 0) {
            Button { zoomDelta = 1 / 1.25; zoomRequest += 1 } label: { Image(systemName: "minus") }
                .help("Zoom Out")
                .accessibilityLabel("Zoom Out")
            Divider().frame(height: 14)
            Button { zoomDelta = 1.25; zoomRequest += 1 } label: { Image(systemName: "plus") }
                .help("Zoom In")
                .accessibilityLabel("Zoom In")
            Divider().frame(height: 14)
            Button { model.selection = nil; fitRequest += 1 } label: { Image(systemName: "arrow.down.right.and.arrow.up.left") }
                .keyboardShortcut("0", modifiers: .command)
                .help("Fit All (⌘0)")
                .accessibilityLabel("Fit All")
        }
        .buttonStyle(MapControlStyle())
        .orbitPanel(radius: 10)
    }

    @ToolbarContentBuilder
    private var toolbar: some ToolbarContent {
        ToolbarItem(placement: .principal) {
            Picker("View", selection: $mode) {
                ForEach(Mode.allCases) { Text($0.rawValue).tag($0) }
            }
            .pickerStyle(.segmented)
            .fixedSize()
        }
        #if os(iOS)
        ToolbarItem(placement: .primaryAction) {
            Button { model.enterAmbient() } label: { Label("Ambient Mode", systemImage: "photo.tv") }
        }
        #endif
    }
}

private struct MapControlStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.system(size: 12, weight: .semibold))
            .foregroundStyle(.secondary)
            .frame(width: 34, height: 30)
            .contentShape(Rectangle())
            .opacity(configuration.isPressed ? 0.5 : 1)
    }
}

// MARK: - Status header

/// "All quiet, except restic-backup." plus a row of quiet facts.
struct StatusHeader: View {
    @Environment(AppModel.self) private var model
    let compact: Bool

    struct Headline {
        var lead = ""
        var highlight = ""
        var tail = ""
        var tint = OrbitTheme.failed
    }

    static func headline(_ model: AppModel) -> Headline {
        let offline = model.nodes.filter { !$0.online }
        let failing = model.services.filter { $0.state == .failed }
        let starting = model.services.filter { $0.state == .starting }
        let approvals = model.pendingApprovals.count
        if model.nodes.isEmpty { return Headline(lead: "No nodes yet.") }
        if offline.count == model.nodes.count { return Headline(highlight: "Every node", tail: " is offline.") }
        if offline.count == 1 { return Headline(highlight: offline[0].name, tail: " is offline.") }
        if offline.count > 1 { return Headline(highlight: "\(offline.count) nodes", tail: " are offline.") }
        if failing.count == 1 { return Headline(lead: "All quiet, except ", highlight: failing[0].name, tail: ".") }
        if failing.count > 1 { return Headline(highlight: "\(failing.count) services", tail: " need attention.") }
        if let s = starting.first {
            return Headline(lead: "Starting ", highlight: starting.count == 1 ? s.name : "\(starting.count) services", tail: "…",
                            tint: OrbitTheme.starting)
        }
        if approvals > 0 {
            return Headline(lead: "All running. ", highlight: approvals == 1 ? "One approval" : "\(approvals) approvals",
                            tail: " waiting.", tint: OrbitTheme.starting)
        }
        return Headline(lead: "All quiet. Everything’s running.")
    }

    var body: some View {
        let h = Self.headline(model)
        VStack(alignment: .leading, spacing: compact ? 4 : 6) {
            TimelineView(.everyMinute) { ctx in
                Text(ctx.date, format: .dateTime.weekday(.wide).hour().minute())
                    .font(.system(size: 12, weight: .medium, design: .rounded))
                    .foregroundStyle(.secondary)
            }
            (Text(h.lead) + Text(h.highlight).foregroundStyle(h.tint) + Text(h.tail))
                .font(.system(size: compact ? 22 : 30, weight: .semibold, design: .rounded))
                .lineLimit(2)
                .minimumScaleFactor(0.8)
            facts
        }
        .accessibilityElement(children: .combine)
    }

    private var facts: some View {
        let online = model.nodes.filter(\.online).count
        let healthy = model.services.filter { $0.state == .running || ($0.state == .stopped && $0.desired == .stopped) }.count
        let approvals = model.pendingApprovals.count
        return ViewThatFits(in: .horizontal) {
            HStack(spacing: 18) { factItems(online, healthy, approvals, includeModel: true) }
            HStack(spacing: 14) { factItems(online, healthy, approvals, includeModel: false) }
        }
        .font(.system(size: 13, design: .rounded))
        .foregroundStyle(.secondary)
    }

    @ViewBuilder
    private func factItems(_ online: Int, _ healthy: Int, _ approvals: Int, includeModel: Bool) -> some View {
        let n = model.nodes.count
        fact(online == n ? "\(n)" : "\(online) of \(n)", n == 1 ? " node online" : " nodes online")
        fact(healthy == model.services.count ? "\(healthy)" : "\(healthy) of \(model.services.count)", " services healthy")
        if approvals > 0 {
            Button { model.screen = .approvals } label: { fact("\(approvals)", approvals == 1 ? " approval waiting" : " approvals waiting") }
                .buttonStyle(.plain)
        }
        if includeModel, let ms = model.modelsStatus {
            Text(ms.quick.available ? "quick model ready" : "quick model offline")
                .foregroundStyle(ms.quick.available ? Color.secondary : OrbitTheme.starting)
        }
    }

    private func fact(_ value: String, _ label: String) -> some View {
        (Text(value).fontWeight(.semibold).foregroundStyle(.primary) + Text(label)).monospacedDigit().lineLimit(1)
    }
}

// MARK: - Attention

/// Floating cards for things that need a decision: failed services, offline nodes, approvals.
struct AttentionStack: View {
    @Environment(AppModel.self) private var model
    let limit: Int
    var compact = false

    enum Item: Identifiable {
        case failed(ServiceState)
        case offline(NodeView)
        case approvals([Approval])
        var id: String {
            switch self {
            case .failed(let s): "s:" + s.name
            case .offline(let n): "n:" + n.name
            case .approvals: "approvals"
            }
        }
    }

    @MainActor static func items(_ model: AppModel) -> [Item] {
        var out: [Item] = model.nodes.filter { !$0.online }.map(Item.offline)
        out += model.services.filter { $0.state == .failed }.map(Item.failed)
        if !model.pendingApprovals.isEmpty { out.append(.approvals(model.pendingApprovals)) }
        return out
    }

    var body: some View {
        let items = Self.items(model)
        VStack(alignment: .leading, spacing: 8) {
            ForEach(items.prefix(limit)) { item in card(item) }
            if items.count > limit {
                Text("+\(items.count - limit) more")
                    .font(.caption).foregroundStyle(.secondary)
                    .padding(.leading, 6)
            }
        }
        .animation(.spring(duration: 0.35), value: items.map(\.id))
    }

    @ViewBuilder
    private func card(_ item: Item) -> some View {
        switch item {
        case .failed(let s):
            AttentionCard(symbol: nil, tint: OrbitTheme.failed, title: "\(s.name) failed",
                          detail: [s.detail.nilIfEmpty, s.sinceUnix > 0 ? Fmt.relative(s.sinceUnix * 1000) : nil]
                              .compactMap { $0 }.joined(separator: " · ").nilIfEmpty ?? "on \(s.node)") {
                if !compact {
                    Button("Logs") { model.servicePath = [s.name] }
                        .buttonStyle(PillButtonStyle())
                }
                Button("Restart") { model.serviceAction(s.name, "restart") }
                    .buttonStyle(PillButtonStyle(prominent: true))
            }
        case .offline(let n):
            AttentionCard(symbol: "bolt.horizontal.circle", tint: OrbitTheme.failed, title: "\(n.name) is offline",
                          detail: "\(model.services(on: n.name).count) services unreachable") {
                Button("Details") { model.selection = .node(n.name) }
                    .buttonStyle(PillButtonStyle())
            }
        case .approvals(let list):
            AttentionCard(symbol: "checkmark.shield", tint: OrbitTheme.starting,
                          title: list.count == 1 ? "1 approval waiting" : "\(list.count) approvals waiting",
                          detail: list.first?.summary ?? "") {
                Button("Review") { model.screen = .approvals }
                    .buttonStyle(PillButtonStyle())
            }
        }
    }
}

struct AttentionCard<Actions: View>: View {
    let symbol: String?
    let tint: Color
    let title: String
    let detail: String
    @ViewBuilder let actions: Actions

    var body: some View {
        HStack(spacing: 12) {
            RoundedRectangle(cornerRadius: 8, style: .continuous)
                .fill(tint.opacity(0.14))
                .frame(width: 28, height: 28)
                .overlay {
                    if let symbol {
                        Image(systemName: symbol).font(.system(size: 12, weight: .semibold)).foregroundStyle(tint)
                    } else {
                        Circle().fill(tint).frame(width: 7, height: 7)
                    }
                }
            VStack(alignment: .leading, spacing: 2) {
                Text(title).font(.system(size: 13, weight: .semibold)).lineLimit(1)
                if !detail.isEmpty {
                    Text(detail).font(.system(size: 12)).foregroundStyle(.secondary).lineLimit(1)
                }
            }
            Spacer(minLength: 8)
            HStack(spacing: 6) { actions }
        }
        .padding(.horizontal, 14).padding(.vertical, 12)
        .orbitPanel()
        .accessibilityElement(children: .contain)
    }
}

/// Small rounded-rect button used on cards; `prominent` is the light, primary variant.
struct PillButtonStyle: ButtonStyle {
    var prominent = false
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.system(size: 12, weight: .medium))
            .lineLimit(1)
            .fixedSize()
            .padding(.horizontal, 11).padding(.vertical, 5)
            .foregroundStyle(prominent ? Color.black.opacity(0.88) : Color.primary)
            .background(prominent ? Color(white: 0.92) : Color.white.opacity(0.08),
                        in: RoundedRectangle(cornerRadius: 7, style: .continuous))
            .opacity(configuration.isPressed ? 0.6 : 1)
            .contentShape(Rectangle())
    }
}

// MARK: - List mode

/// Accessible equivalent of the topology (also the "List" mode and the VoiceOver representation).
struct TopologyListView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        List {
            ForEach(model.nodes) { node in
                Section {
                    ForEach(model.services(on: node.name)) { s in
                        Button {
                            model.selection = .service(s.name)
                        } label: {
                            HStack(spacing: 10) {
                                ServiceGlyph(service: s, size: 26)
                                Text(s.name)
                                Spacer()
                                StateLabel(service: s)
                            }
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .listRowBackground(Color.white.opacity(model.selection == .service(s.name) ? 0.08 : 0.03))
                        .accessibilityLabel("\(s.name), \(s.state.rawValue) on \(node.name)")
                        .accessibilityHint("Shows service details")
                        .accessibilityAction(named: "Open") { model.servicePath = [s.name] }
                    }
                } header: {
                    Button { model.selection = .node(node.name) } label: {
                        HStack(spacing: 8) {
                            MiniRing(value: (node.metrics?.cpuPct ?? 0) / 100, online: node.online)
                            Text(node.name).font(.system(.subheadline, design: .rounded).weight(.semibold)).foregroundStyle(.primary)
                            if node.anchor { Image(systemName: "anchor").font(.caption2).foregroundStyle(.tertiary) }
                            Spacer()
                            if let m = node.metrics {
                                Text("\(Fmt.pct(m.cpuPct)) CPU · \(Fmt.pct(m.memFraction * 100)) memory").monospacedDigit()
                            } else {
                                Text(node.online ? "online" : "offline")
                            }
                        }
                        .textCase(nil)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Node \(node.name), \(node.online ? "online" : "offline")\(node.metrics.map { ", CPU \(Int($0.cpuPct)) percent" } ?? "")")
                }
            }
        }
    }
}

// MARK: - Inspector

/// Inspector for the selected node / service / client.
struct InspectorPanel: View {
    @Environment(AppModel.self) private var model
    let selection: TopologySelection

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                switch selection {
                case .node(let name):
                    if let node = model.node(name) { NodeInspector(node: node) }
                case .service(let name):
                    if let s = model.service(name) { ServiceInspector(service: s) }
                case .client:
                    ClientInspector()
                }
            }
            .padding(20)
        }
        .scrollIndicators(.hidden)
    }
}

private struct InspectorHeader: View {
    let title: String
    let subtitle: String
    var leading: AnyView?
    let close: () -> Void
    var closeLabel = "Close"

    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            if let leading { leading }
            VStack(alignment: .leading, spacing: 3) {
                Text(title).font(.system(size: 22, weight: .semibold, design: .rounded)).lineLimit(1)
                Text(subtitle).font(.system(size: 12)).foregroundStyle(.secondary).lineLimit(2)
            }
            Spacer(minLength: 8)
            Button(action: close) {
                Image(systemName: "xmark")
                    .font(.system(size: 10, weight: .bold))
                    .foregroundStyle(.secondary)
                    .frame(width: 22, height: 22)
                    .background(Color.white.opacity(0.07), in: Circle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(closeLabel)
        }
    }
}

struct SectionLabel: View {
    let title: String
    var trailing: String?
    var body: some View {
        HStack {
            Text(title).font(.system(size: 11, weight: .semibold)).tracking(0.5).textCase(.uppercase)
            Spacer()
            if let trailing { Text(trailing).font(.system(size: 11)).monospacedDigit() }
        }
        .foregroundStyle(.secondary)
    }
}

/// Three-up row of small labeled values separated by hairlines above and below.
private struct StatRow: View {
    let items: [(String, String)]
    var body: some View {
        HStack(alignment: .top, spacing: 12) {
            ForEach(items, id: \.0) { item in
                VStack(alignment: .leading, spacing: 3) {
                    Text(item.0).font(.system(size: 11)).foregroundStyle(.secondary)
                    Text(item.1).font(.system(size: 14, weight: .semibold, design: .rounded)).monospacedDigit()
                        .lineLimit(1).minimumScaleFactor(0.75)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .accessibilityElement(children: .combine)
            }
        }
        .padding(.vertical, 12)
        .overlay(alignment: .top) { Rectangle().fill(.white.opacity(0.06)).frame(height: 1) }
        .overlay(alignment: .bottom) { Rectangle().fill(.white.opacity(0.06)).frame(height: 1) }
    }
}

struct NodeInspector: View {
    @Environment(AppModel.self) private var model
    let node: NodeView

    var body: some View {
        InspectorHeader(title: node.name,
                        subtitle: ([node.anchor ? "Anchor" : nil, node.os.nilIfEmpty, node.version.isEmpty ? nil : "Orbit \(node.version)"]
                                   .compactMap { $0 }).joined(separator: " · "),
                        close: { model.selection = nil })
        if let m = node.metrics {
            HStack(spacing: 8) {
                RingGauge(value: m.cpuPct / 100, label: "CPU", detail: String(format: "load %.2f", m.load1), color: OrbitTheme.cpu)
                RingGauge(value: m.memFraction, label: "Memory", detail: "\(Fmt.shortBytes(m.memUsed)) of \(Fmt.shortBytes(m.memTotal))",
                          color: OrbitTheme.memory)
                RingGauge(value: m.diskFraction, label: "Disk", detail: "\(Fmt.shortBytes(m.diskUsed)) of \(Fmt.shortBytes(m.diskTotal))",
                          color: OrbitTheme.disk)
            }
            let history = model.nodeHistory[node.name] ?? []
            VStack(alignment: .leading, spacing: 8) {
                SectionLabel(title: "CPU · recent", trailing: history.isEmpty ? nil : "peak \(Fmt.pct(history.map(\.cpu).max() ?? 0))")
                Sparkline(points: history, value: \.cpu, color: OrbitTheme.cpu, label: "CPU %")
                    .frame(height: 52)
            }
            StatRow(items: [
                ("Network", Fmt.ratePair(m.netRxBps, m.netTxBps)),
                ("Latency", node.latencyMs.map { String(format: $0 < 10 ? "%.1f ms" : "%.0f ms", $0) } ?? "—"),
                ("Uptime", Fmt.uptime(m.uptimeSecs)),
            ])
        } else {
            Label(node.online ? "Waiting for metrics" : "Offline — services on this node are unreachable",
                  systemImage: node.online ? "hourglass" : "bolt.horizontal.circle")
                .font(.callout).foregroundStyle(.secondary)
        }
        let services = model.services(on: node.name).sorted { ($0.state == .failed ? 0 : 1, $0.name) < ($1.state == .failed ? 0 : 1, $1.name) }
        if !services.isEmpty {
            VStack(alignment: .leading, spacing: 4) {
                SectionLabel(title: "Services", trailing: "\(services.count)")
                ForEach(Array(services.enumerated()), id: \.element.id) { i, s in
                    Button { model.selection = .service(s.name) } label: {
                        HStack(spacing: 10) {
                            StateDot(s.state)
                            Text(s.name).font(.system(size: 13)).lineLimit(1)
                            Spacer(minLength: 8)
                            if s.state == .running, let h = model.serviceHistory[s.name], h.count > 1 {
                                Sparkline(points: h, value: \.cpu, color: OrbitTheme.running.opacity(0.75), label: "\(s.name) CPU", fill: false)
                                    .frame(width: 70, height: 18)
                            }
                            StateLabel(service: s).frame(minWidth: 52, alignment: .trailing)
                        }
                        .padding(.vertical, 8)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    if i < services.count - 1 { Rectangle().fill(.white.opacity(0.045)).frame(height: 1) }
                }
            }
        }
        ForEach(services.compactMap { model.glance(for: $0.name) }) { g in
            GlanceRow(glance: g)
        }
    }
}

struct ServiceInspector: View {
    @Environment(AppModel.self) private var model
    let service: ServiceState

    var body: some View {
        InspectorHeader(title: service.name, subtitle: "\(service.runtime) on \(service.node)",
                        leading: AnyView(ServiceGlyph(service: service, size: 40)),
                        close: { model.selection = .node(service.node) }, closeLabel: "Back to node")
        HStack(spacing: 8) {
            StateBadge(service.state)
            if service.desired.rawValue != service.state.rawValue && service.state != .starting {
                Text("should be \(service.desired.rawValue)").font(.caption).foregroundStyle(OrbitTheme.starting)
            }
        }
        if !service.detail.isEmpty {
            Text(service.detail).font(.callout).foregroundStyle(.secondary).lineLimit(4)
        }
        if let description = model.config.services[service.name]?.description, !description.isEmpty {
            Text(description).font(.callout).foregroundStyle(.secondary)
        }
        let history = model.serviceHistory[service.name] ?? []
        if service.state == .running {
            VStack(alignment: .leading, spacing: 8) {
                SectionLabel(title: "CPU · recent", trailing: history.isEmpty ? nil : "peak \(Fmt.pct(history.map(\.cpu).max() ?? 0))")
                Sparkline(points: history, value: \.cpu, color: OrbitTheme.color(service.state), label: "CPU %")
                    .frame(height: 44)
            }
        }
        StatRow(items: [
            ("CPU", Fmt.pct(service.cpuPct)),
            ("Memory", service.memBytes > 0 ? Fmt.shortBytes(service.memBytes) : "—"),
            (service.state == .running ? "Up since" : "Since", service.sinceUnix > 0 ? Fmt.relative(service.sinceUnix * 1000) : "—"),
        ])
        ServiceActionButtons(service: service, compact: true)
        Button {
            model.servicePath = [service.name]
        } label: {
            Label("Open \(service.name)", systemImage: "arrow.up.right").frame(maxWidth: .infinity)
        }
        .buttonStyle(.borderedProminent)
        .controlSize(.large)
        if let g = model.glance(for: service.name) { GlanceRow(glance: g) }
    }
}

struct ClientInspector: View {
    @Environment(AppModel.self) private var model
    var body: some View {
        InspectorHeader(title: model.config.devices[model.api.deviceID]?.name ?? "This device",
                        subtitle: "Client device · \(model.backendKind.label)", close: { model.selection = nil })
        VStack(alignment: .leading, spacing: 6) {
            SectionLabel(title: "Device ID")
            Text(model.api.deviceID).font(.caption.monospaced()).textSelection(.enabled).foregroundStyle(.secondary)
        }
        Button("Device Settings") { model.screen = .settings }
            .buttonStyle(PillButtonStyle())
    }
}

// MARK: - Pieces

/// Circular gauge with the value in the middle and a label + detail below.
struct RingGauge: View {
    let value: Double
    let label: String
    let detail: String
    let color: Color

    var body: some View {
        VStack(spacing: 6) {
            ZStack {
                Circle().stroke(.white.opacity(0.08), lineWidth: 6)
                Circle()
                    .trim(from: 0, to: max(0.005, min(1, value)))
                    .stroke(color, style: StrokeStyle(lineWidth: 6, lineCap: .round))
                    .rotationEffect(.degrees(-90))
                Text(Fmt.pct(value * 100))
                    .font(.system(size: 16, weight: .semibold, design: .rounded))
                    .monospacedDigit()
            }
            .frame(width: 70, height: 70)
            .animation(.easeInOut(duration: 0.6), value: value)
            Text(label).font(.system(size: 11)).foregroundStyle(.secondary)
            Text(detail).font(.system(size: 11)).foregroundStyle(.tertiary).lineLimit(1).minimumScaleFactor(0.8)
                .padding(.top, -4)
        }
        .frame(maxWidth: .infinity)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(label)
        .accessibilityValue("\(Fmt.pct(value * 100)), \(detail)")
    }
}

/// Tiny ring used in the sidebar and list headers.
struct MiniRing: View {
    let value: Double
    var online = true
    var body: some View {
        ZStack {
            Circle().stroke(.white.opacity(0.12), lineWidth: 2)
            if online {
                Circle().trim(from: 0, to: max(0.02, min(1, value)))
                    .stroke(OrbitTheme.running, style: StrokeStyle(lineWidth: 2, lineCap: .round))
                    .rotationEffect(.degrees(-90))
            }
        }
        .frame(width: 12, height: 12)
        .accessibilityHidden(true)
    }
}

/// The service's icon on a small glass disc, matching the beads on the map.
struct ServiceGlyph: View {
    @Environment(AppModel.self) private var model
    let service: ServiceState
    var size: CGFloat = 28

    var body: some View {
        let icon = model.config.services[service.name]?.icon.nilIfEmpty ?? TopologyScene.guessIcon(service)
        ZStack {
            Circle().fill(RadialGradient(colors: [Color(red: 0.27, green: 0.29, blue: 0.38), Color(red: 0.13, green: 0.15, blue: 0.23),
                                                  Color(red: 0.09, green: 0.10, blue: 0.15)],
                                         center: UnitPoint(x: 0.35, y: 0.28), startRadius: 0, endRadius: size * 0.75))
            Circle().strokeBorder(service.state == .failed ? AnyShapeStyle(OrbitTheme.failed.opacity(0.8))
                                  : AnyShapeStyle(LinearGradient(colors: [.white.opacity(0.35), .white.opacity(0.03)],
                                                                 startPoint: .top, endPoint: .bottom)), lineWidth: 1)
            Image(systemName: icon)
                .font(.system(size: size * 0.42, weight: .medium))
                .foregroundStyle(service.state == .failed ? OrbitTheme.failed : service.state == .stopped ? Color.secondary : Color.primary)
        }
        .frame(width: size, height: size)
        .opacity(service.state == .stopped ? 0.7 : 1)
        .accessibilityHidden(true)
    }
}

/// "4%" for running services, the state otherwise.
struct StateLabel: View {
    let service: ServiceState
    var body: some View {
        Group {
            if service.state == .running {
                Text(Fmt.pct(service.cpuPct)).monospacedDigit().foregroundStyle(.secondary)
            } else {
                Text(service.state.rawValue).foregroundStyle(service.state == .failed ? OrbitTheme.failed : .secondary)
            }
        }
        .font(.system(size: 11))
    }
}

/// Compact adapter glance: title + summary with the headline metric on the right.
struct GlanceRow: View {
    let glance: Glance
    var body: some View {
        HStack(spacing: 12) {
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    if glance.level != "ok" { Circle().fill(OrbitTheme.color(level: glance.level)).frame(width: 6, height: 6) }
                    Text(glance.title).font(.system(size: 13, weight: .semibold))
                }
                Text(glance.summary).font(.system(size: 12)).foregroundStyle(.secondary).lineLimit(2)
            }
            Spacer(minLength: 8)
            if let m = glance.metrics.first {
                VStack(alignment: .trailing, spacing: 0) {
                    Text(m.value).font(.system(size: 20, weight: .semibold, design: .rounded)).monospacedDigit()
                    Text(m.label.lowercased()).font(.system(size: 10)).foregroundStyle(.secondary)
                }
            }
        }
        .padding(12)
        .background(.white.opacity(0.04), in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        .accessibilityElement(children: .combine)
    }
}

/// Swift Charts sparkline; `fill: false` draws just the line (for inline rows).
struct Sparkline: View {
    let points: [MetricPoint]
    let value: KeyPath<MetricPoint, Double>
    let color: Color
    let label: String
    var fill = true

    var body: some View {
        Chart(points) { p in
            if fill {
                AreaMark(x: .value("Time", p.ts), y: .value(label, p[keyPath: value]))
                    .foregroundStyle(LinearGradient(colors: [color.opacity(0.28), color.opacity(0)], startPoint: .top, endPoint: .bottom))
                    .interpolationMethod(.monotone)
            }
            LineMark(x: .value("Time", p.ts), y: .value(label, p[keyPath: value]))
                .foregroundStyle(color)
                .lineStyle(StrokeStyle(lineWidth: fill ? 1.5 : 1.2))
                .interpolationMethod(.monotone)
        }
        .chartXAxis(.hidden)
        .chartYAxis(.hidden)
        .chartYScale(domain: .automatic(includesZero: fill))
        .accessibilityLabel(label)
        .accessibilityValue(points.last.map { String(format: "%.1f", $0[keyPath: value]) } ?? "no data")
    }
}

extension String {
    var nilIfEmpty: String? { isEmpty ? nil : self }
}
