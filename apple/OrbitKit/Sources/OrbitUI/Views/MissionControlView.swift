import Charts
import OrbitKit
import SwiftUI

/// Home: the live topology with native glance cards for the selection.
public struct MissionControlView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.horizontalSizeClass) private var sizeClass
    @State private var fitRequest = 0
    @State private var zoomRequest = 0
    @State private var zoomDelta: CGFloat = 1
    @State private var showList = false

    public init() {}

    private var compact: Bool { sizeClass == .compact }
    private var inspectorWidth: CGFloat { compact ? 0 : 360 }

    public var body: some View {
        @Bindable var model = model
        NavigationStack(path: $model.servicePath) {
            ZStack(alignment: .topLeading) {
                topology
                    .ignoresSafeArea(edges: compact ? [] : .top)
                summaryBar
                    .padding(12)
                if !compact, let sel = model.selection {
                    HStack {
                        Spacer()
                        InspectorPanel(selection: sel)
                            .frame(width: inspectorWidth - 16)
                            .padding(.vertical, 12).padding(.trailing, 12)
                            .transition(.move(edge: .trailing).combined(with: .opacity))
                    }
                }
            }
            .animation(reduceMotion ? nil : .spring(response: 0.45, dampingFraction: 0.85), value: model.selection)
            .sheet(isPresented: Binding(get: { compact && model.selection != nil && model.servicePath.isEmpty },
                                        set: { if !$0 { model.selection = nil } })) {
                if let sel = model.selection {
                    NavigationStack {
                        ScrollView { InspectorPanel(selection: sel).padding() }
                            .orbitBackground()
                    }
                    .presentationDetents([.medium, .large])
                    .presentationBackground(.ultraThinMaterial)
                }
            }
            .sheet(isPresented: $showList) {
                NavigationStack { TopologyListView().navigationTitle("Nodes & Services") }
                    .presentationDetents([.medium, .large])
            }
            .navigationTitle("Mission Control")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar { toolbar }
            .navigationDestination(for: String.self) { name in
                ServiceDetailView(serviceName: name)
            }
        }
    }

    private var topology: some View {
        TopologyMetalView(
            input: TopologyInput(nodes: model.nodes, services: model.services, selection: model.selection,
                                 clientName: model.config.devices[model.api.deviceID]?.name ?? "This device",
                                 reduceMotion: reduceMotion, trailingInset: model.selection == nil ? 0 : inspectorWidth,
                                 fitRequest: fitRequest, zoomRequest: zoomRequest, zoomDelta: zoomDelta),
            onSelect: { sel in model.selection = sel },
            onOpen: { sel in
                if case .service(let name) = sel { model.servicePath = [name] } else { model.selection = sel }
            })
            .background(Color(red: 0.012, green: 0.018, blue: 0.045))
            .accessibilityRepresentation {
                TopologyListView()
            }
            .dropDestination(for: URL.self) { urls, _ in
                for url in urls { CaptureSupport.capture(fileURL: url, model: model) }
                return !urls.isEmpty
            }
    }

    private var summaryBar: some View {
        let online = model.nodes.filter(\.online).count
        let running = model.services.filter { $0.state == .running }.count
        let failing = model.services.filter { $0.state == .failed }.count
        return ScrollView(.horizontal, showsIndicators: false) { HStack(spacing: 8) {
            chip("\(online)/\(model.nodes.count) nodes", "server.rack", .blue)
            chip("\(running)/\(model.services.count) running", "circle.grid.cross", .teal)
            if failing > 0 { chip("\(failing) failing", "exclamationmark.octagon", .red) }
            if let ms = model.modelsStatus {
                chip(ms.quick.available ? "quick model ready" : "quick model offline", "hare", ms.quick.available ? .teal : .orange)
            }
            if !model.pendingApprovals.isEmpty {
                Button { model.screen = .approvals } label: {
                    chip("\(model.pendingApprovals.count) to approve", "checkmark.shield", .orange)
                }
                .buttonStyle(.plain)
            }
        } }
        .scrollClipDisabled()
        .accessibilityElement(children: .contain)
    }

    private func chip(_ text: String, _ symbol: String, _ tint: Color) -> some View {
        Label(text, systemImage: symbol)
            .font(.caption.weight(.medium))
            .lineLimit(1)
            .fixedSize()
            .foregroundStyle(tint)
            .padding(.horizontal, 10).padding(.vertical, 6)
            .background(.ultraThinMaterial, in: Capsule())
    }

    @ToolbarContentBuilder
    private var toolbar: some ToolbarContent {
        ToolbarItemGroup {
            Button { zoomDelta = 1 / 1.25; zoomRequest += 1 } label: { Label("Zoom Out", systemImage: "minus.magnifyingglass") }
            Button { zoomDelta = 1.25; zoomRequest += 1 } label: { Label("Zoom In", systemImage: "plus.magnifyingglass") }
            Button { model.selection = nil; fitRequest += 1 } label: { Label("Fit All", systemImage: "scope") }
                .keyboardShortcut("0", modifiers: .command)
            Button { showList = true } label: { Label("List", systemImage: "list.bullet") }
            #if os(iOS)
            Button { model.enterAmbient() } label: { Label("Ambient Mode", systemImage: "photo.tv") }
            #endif
        }
    }
}

/// Accessible equivalent of the topology (also used as VoiceOver representation).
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
                            HStack {
                                StateDot(s.state)
                                Text(s.name)
                                Spacer()
                                Text(s.state.rawValue).foregroundStyle(.secondary)
                            }
                        }
                        .accessibilityLabel("\(s.name), \(s.state.rawValue) on \(node.name)")
                        .accessibilityHint("Shows service details")
                        .accessibilityAction(named: "Open") { model.servicePath = [s.name] }
                    }
                } header: {
                    Button { model.selection = .node(node.name) } label: {
                        HStack {
                            Text(node.name + (node.anchor ? " (anchor)" : ""))
                            Spacer()
                            if let m = node.metrics {
                                Text("\(Fmt.pct(m.cpuPct)) CPU · \(Fmt.pct(m.memFraction * 100)) mem")
                            } else {
                                Text(node.online ? "online" : "offline")
                            }
                        }
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Node \(node.name), \(node.online ? "online" : "offline")\(node.metrics.map { ", CPU \(Int($0.cpuPct)) percent" } ?? "")")
                }
            }
        }
    }
}

/// Inspector for the selected node / service / client (glance cards etc).
struct InspectorPanel: View {
    @Environment(AppModel.self) private var model
    let selection: TopologySelection

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                switch selection {
                case .node(let name):
                    if let node = model.node(name) { NodeInspector(node: node) }
                case .service(let name):
                    if let s = model.service(name) { ServiceInspector(service: s) }
                case .client:
                    ClientInspector()
                }
            }
        }
        .scrollIndicators(.hidden)
    }
}

struct NodeInspector: View {
    @Environment(AppModel.self) private var model
    let node: NodeView

    var body: some View {
        Card {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Image(systemName: node.os.contains("mac") ? "desktopcomputer" : "server.rack")
                        .font(.title2).foregroundStyle(OrbitTheme.accent)
                    VStack(alignment: .leading) {
                        Text(node.name).font(.title3.bold())
                        Text("\(node.os) · v\(node.version)").font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer()
                    if node.anchor { Label("Anchor", systemImage: "anchor").font(.caption).foregroundStyle(.purple) }
                    closeButton
                }
                if let m = node.metrics {
                    Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 8) {
                        GridRow {
                            MetricTile("CPU", Fmt.pct(m.cpuPct), symbol: "cpu")
                            MetricTile("Memory", "\(Fmt.bytes(m.memUsed)) / \(Fmt.bytes(m.memTotal))", symbol: "memorychip")
                        }
                        GridRow {
                            MetricTile("Network", "↓\(Fmt.rate(m.netRxBps)) ↑\(Fmt.rate(m.netTxBps))", symbol: "arrow.up.arrow.down")
                            MetricTile("Disk", Fmt.pct(m.diskFraction * 100), symbol: "internaldrive")
                        }
                        GridRow {
                            MetricTile("Load", String(format: "%.2f", m.load1), symbol: "gauge.with.dots.needle.33percent")
                            MetricTile("Uptime", Fmt.uptime(m.uptimeSecs), symbol: "clock")
                        }
                    }
                    Sparkline(points: model.nodeHistory[node.name] ?? [], value: \.cpu, color: .teal, label: "CPU %")
                        .frame(height: 54)
                } else {
                    Label(node.online ? "No metrics yet" : "Offline", systemImage: "moon.zzz").foregroundStyle(.secondary)
                }
                if let lat = node.latencyMs {
                    Text("Latency \(String(format: "%.1f", lat)) ms · \(node.addrs.first ?? "")")
                        .font(.caption.monospaced()).foregroundStyle(.secondary)
                }
            }
        }
        Card {
            VStack(alignment: .leading, spacing: 6) {
                Text("Services").font(.headline)
                ForEach(model.services(on: node.name)) { s in
                    Button { model.selection = .service(s.name) } label: {
                        HStack {
                            StateDot(s.state)
                            Text(s.name)
                            Spacer()
                            if s.state == .running { Text(Fmt.pct(s.cpuPct)).font(.caption.monospacedDigit()).foregroundStyle(.secondary) }
                            Image(systemName: "chevron.right").font(.caption).foregroundStyle(.tertiary)
                        }
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .padding(.vertical, 3)
                }
            }
        }
        ForEach(model.services(on: node.name).compactMap { model.glance(for: $0.name) }) { g in
            GlanceCard(g)
        }
    }

    private var closeButton: some View {
        Button { model.selection = nil } label: { Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary) }
            .buttonStyle(.plain)
            .accessibilityLabel("Close")
    }
}

struct ServiceInspector: View {
    @Environment(AppModel.self) private var model
    let service: ServiceState

    var body: some View {
        Card {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Image(systemName: model.config.services[service.name]?.icon.nilIfEmpty ?? "shippingbox")
                        .font(.title2).foregroundStyle(OrbitTheme.color(service.state))
                    VStack(alignment: .leading) {
                        Text(service.name).font(.title3.bold())
                        Text("\(service.runtime) on \(service.node)").font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button { model.selection = .node(service.node) } label: { Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary) }
                        .buttonStyle(.plain).accessibilityLabel("Back to node")
                }
                HStack {
                    StateBadge(service.state)
                    if service.desired.rawValue != service.state.rawValue && service.state != .starting {
                        Text("desired: \(service.desired.rawValue)").font(.caption).foregroundStyle(.orange)
                    }
                }
                if !service.detail.isEmpty {
                    Text(service.detail).font(.callout).foregroundStyle(.secondary).lineLimit(3)
                }
                Sparkline(points: model.serviceHistory[service.name] ?? [], value: \.cpu, color: OrbitTheme.color(service.state), label: "CPU %")
                    .frame(height: 44)
                ServiceActionButtons(service: service, compact: true)
                Button {
                    model.servicePath = [service.name]
                } label: {
                    Label("Open \(service.name)", systemImage: "arrow.up.right.square").frame(maxWidth: .infinity)
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.large)
            }
        }
        if let g = model.glance(for: service.name) { GlanceCard(g) }
    }
}

struct ClientInspector: View {
    @Environment(AppModel.self) private var model
    var body: some View {
        Card {
            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    Image(systemName: "iphone.and.arrow.forward").font(.title2).foregroundStyle(.white)
                    Text(model.config.devices[model.api.deviceID]?.name ?? "This device").font(.title3.bold())
                    Spacer()
                    Button { model.selection = nil } label: { Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary) }
                        .buttonStyle(.plain).accessibilityLabel("Close")
                }
                Text("Client device · \(model.backendKind.label)").font(.caption).foregroundStyle(.secondary)
                Text(model.api.deviceID).font(.caption2.monospaced()).textSelection(.enabled).foregroundStyle(.tertiary)
                Button("Device settings") { model.screen = .settings }
            }
        }
    }
}

/// Minimal Swift Charts sparkline.
struct Sparkline: View {
    let points: [MetricPoint]
    let value: KeyPath<MetricPoint, Double>
    let color: Color
    let label: String

    var body: some View {
        Chart(points) { p in
            AreaMark(x: .value("Time", p.ts), y: .value(label, p[keyPath: value]))
                .foregroundStyle(LinearGradient(colors: [color.opacity(0.35), color.opacity(0.02)], startPoint: .top, endPoint: .bottom))
                .interpolationMethod(.monotone)
            LineMark(x: .value("Time", p.ts), y: .value(label, p[keyPath: value]))
                .foregroundStyle(color)
                .lineStyle(StrokeStyle(lineWidth: 1.5))
                .interpolationMethod(.monotone)
        }
        .chartXAxis(.hidden)
        .chartYAxis(.hidden)
        .accessibilityLabel(label)
        .accessibilityValue(points.last.map { String(format: "%.1f", $0[keyPath: value]) } ?? "no data")
    }
}

extension String {
    var nilIfEmpty: String? { isEmpty ? nil : self }
}
