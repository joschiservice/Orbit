import Charts
import OrbitKit
import SwiftUI

/// Service surface: status, actions, live metrics, logs, glance, web UI and native adapter views.
public struct ServiceDetailView: View {
    @Environment(AppModel.self) private var model
    let serviceName: String
    @State private var tab: Tab = .overview

    enum Tab: String, CaseIterable, Identifiable {
        case overview = "Overview", logs = "Logs", web = "Web UI", adapter = "App"
        var id: String { rawValue }
    }

    public init(serviceName: String) { self.serviceName = serviceName }

    private var service: ServiceState? { model.service(serviceName) }

    private var tabs: [Tab] {
        guard let s = service else { return [.overview] }
        var t: [Tab] = [.overview, .logs]
        if !s.webUI.isEmpty { t.append(.web) }
        if s.adapter == "paperless" || s.adapter == "lmstudio" { t.insert(.adapter, at: 1) }
        return t
    }

    public var body: some View {
        Group {
            if let s = service {
                VStack(spacing: 0) {
                    header(s)
                    Picker("Section", selection: $tab) {
                        ForEach(tabs) { t in
                            Text(t == .adapter ? (s.adapter == "paperless" ? "Documents" : "Models") : t.rawValue).tag(t)
                        }
                    }
                    .pickerStyle(.segmented)
                    .labelsHidden()
                    .padding(.horizontal).padding(.bottom, 8)
                    content(s)
                }
            } else {
                ContentUnavailableView("Service not found", systemImage: "questionmark.app", description: Text(serviceName))
            }
        }
        .orbitBackground()
        .navigationTitle(serviceName)
        #if os(iOS)
        .navigationBarTitleDisplayMode(.inline)
        #endif
        .onAppear { model.selection = .service(serviceName) }
    }

    private func header(_ s: ServiceState) -> some View {
        HStack(alignment: .center, spacing: 14) {
            Image(systemName: model.config.services[s.name]?.icon.nilIfEmpty ?? "shippingbox")
                .font(.system(size: 30))
                .foregroundStyle(OrbitTheme.color(s.state))
                .frame(width: 48, height: 48)
                .background(OrbitTheme.color(s.state).opacity(0.12), in: RoundedRectangle(cornerRadius: 12))
            VStack(alignment: .leading, spacing: 4) {
                HStack {
                    Text(s.name).font(.title2.bold())
                    StateBadge(s.state)
                }
                Text(model.config.services[s.name]?.runtime.summary ?? s.runtime).font(.caption.monospaced()).foregroundStyle(.secondary)
                Text("on \(s.node)\(s.sinceUnix > 0 ? " · since \(Fmt.relative(s.sinceUnix * 1000))" : "")")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Spacer()
            ServiceActionButtons(service: s, compact: false)
        }
        .padding()
    }

    @ViewBuilder
    private func content(_ s: ServiceState) -> some View {
        switch tab {
        case .overview: ServiceOverview(service: s)
        case .logs: LogsView(service: s.name)
        case .web:
            if let url = model.webURL(for: s) {
                WebUIView(url: url)
            } else {
                ContentUnavailableView("No web UI", systemImage: "globe")
            }
        case .adapter:
            if s.adapter == "paperless" { PaperlessView(service: s) } else { LMStudioView(service: s) }
        }
    }
}

/// Start / stop / restart / update with confirmation for stop.
struct ServiceActionButtons: View {
    @Environment(AppModel.self) private var model
    let service: ServiceState
    let compact: Bool
    @State private var confirmStop = false
    @State private var confirmUpdate = false

    var body: some View {
        HStack(spacing: 8) {
            if service.state == .running || service.state == .starting {
                Button(role: .destructive) { confirmStop = true } label: { Label("Stop", systemImage: "stop.fill") }
                Button { model.serviceAction(service.name, "restart") } label: { Label("Restart", systemImage: "arrow.clockwise") }
            } else {
                Button { model.serviceAction(service.name, "start") } label: { Label("Start", systemImage: "play.fill") }
                    .tint(.green)
            }
            Menu {
                Button { confirmUpdate = true } label: { Label("Update…", systemImage: "arrow.down.circle") }
                if let url = model.webURL(for: service) {
                    Link(destination: url) { Label("Open Web UI in Browser", systemImage: "safari") }
                }
                Button { model.servicePath = [service.name] } label: { Label("Show Details", systemImage: "info.circle") }
            } label: {
                Label("More", systemImage: "ellipsis.circle")
            }
            .menuIndicator(.hidden)
            .fixedSize()
        }
        .labelStyle(.iconOnly)
        .buttonStyle(.bordered)
        .controlSize(compact ? .regular : .large)
        .disabled(service.state == .starting)
        .confirmationDialog("Stop \(service.name)?", isPresented: $confirmStop, titleVisibility: .visible) {
            Button("Stop \(service.name)", role: .destructive) { model.serviceAction(service.name, "stop") }
        } message: {
            Text("The desired state becomes “stopped” on \(service.node) and stays that way until you start it again.")
        }
        .confirmationDialog("Update \(service.name)?", isPresented: $confirmUpdate, titleVisibility: .visible) {
            Button("Pull & Restart") { model.serviceAction(service.name, "update") }
        } message: {
            Text("Pulls the latest version and restarts the service.")
        }
    }
}

struct ServiceOverview: View {
    @Environment(AppModel.self) private var model
    let service: ServiceState

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                if !service.detail.isEmpty {
                    Card { Label(service.detail, systemImage: "info.circle").font(.callout) }
                }
                if let g = model.glance(for: service.name) { GlanceCard(g) }
                Card {
                    VStack(alignment: .leading, spacing: 12) {
                        HStack {
                            MetricTile("CPU", Fmt.pct(service.cpuPct), symbol: "cpu")
                            MetricTile("Memory", Fmt.bytes(service.memBytes), symbol: "memorychip")
                            MetricTile("Health", service.health.isEmpty ? "—" : service.health, symbol: "heart.text.square")
                        }
                        MetricsChart(points: model.serviceHistory[service.name] ?? [])
                            .frame(height: 180)
                    }
                }
                if let spec = model.config.services[service.name] {
                    Card {
                        VStack(alignment: .leading, spacing: 6) {
                            Text("Configuration").font(.headline)
                            if !spec.description.isEmpty { Text(spec.description).foregroundStyle(.secondary) }
                            LabeledContent("Runtime", value: spec.runtime.summary)
                            LabeledContent("Desired", value: spec.desired.rawValue)
                            if !spec.webUI.isEmpty { LabeledContent("Web UI", value: spec.webUI) }
                            if !spec.healthURL.isEmpty { LabeledContent("Health URL", value: spec.healthURL) }
                            if !spec.adapter.isEmpty { LabeledContent("Adapter", value: spec.adapter) }
                        }
                        .font(.callout)
                    }
                }
            }
            .padding()
        }
    }
}

/// CPU / memory / network chart from the live history.
struct MetricsChart: View {
    let points: [MetricPoint]
    @State private var metric: Metric = .cpu

    enum Metric: String, CaseIterable, Identifiable {
        case cpu = "CPU", mem = "Memory", net = "Network"
        var id: String { rawValue }
    }

    var body: some View {
        VStack(alignment: .leading) {
            Picker("Metric", selection: $metric) {
                ForEach(Metric.allCases) { Text($0.rawValue).tag($0) }
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .frame(maxWidth: 280)
            if points.count < 2 {
                ContentUnavailableView("Collecting samples…", systemImage: "waveform.path.ecg")
            } else {
                Chart {
                    ForEach(points) { p in
                        switch metric {
                        case .cpu:
                            LineMark(x: .value("Time", p.ts), y: .value("CPU %", p.cpu)).foregroundStyle(.teal)
                                .interpolationMethod(.monotone)
                        case .mem:
                            AreaMark(x: .value("Time", p.ts), y: .value("MB", p.mem / 1_048_576))
                                .foregroundStyle(.blue.opacity(0.35)).interpolationMethod(.monotone)
                        case .net:
                            LineMark(x: .value("Time", p.ts), y: .value("KB/s", p.rx / 1024), series: .value("Dir", "rx"))
                                .foregroundStyle(by: .value("Direction", "Download"))
                            LineMark(x: .value("Time", p.ts), y: .value("KB/s", p.tx / 1024), series: .value("Dir", "tx"))
                                .foregroundStyle(by: .value("Direction", "Upload"))
                        }
                    }
                }
                .chartXAxis { AxisMarks(values: .stride(by: .minute)) { _ in AxisGridLine(); AxisValueLabel(format: .dateTime.hour().minute()) } }
            }
        }
    }
}

/// Tail of service logs with auto-scroll and search.
struct LogsView: View {
    @Environment(AppModel.self) private var model
    let service: String
    @State private var lines: [LogLineView] = []
    @State private var query = ""
    @State private var follow = true
    @State private var stderrOnly = false

    private var filtered: [LogLineView] {
        lines.filter { l in
            (!stderrOnly || l.stream == "stderr") && (query.isEmpty || l.line.localizedCaseInsensitiveContains(query))
        }
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
                TextField("Search logs", text: $query).textFieldStyle(.plain)
                Toggle("stderr", isOn: $stderrOnly).toggleStyle(.button).controlSize(.small)
                Toggle(isOn: $follow) { Label("Follow", systemImage: "arrow.down.to.line") }
                    .toggleStyle(.button).controlSize(.small)
            }
            .padding(10)
            .background(.ultraThinMaterial)
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 1) {
                        ForEach(Array(filtered.enumerated()), id: \.offset) { i, l in
                            HStack(alignment: .firstTextBaseline, spacing: 8) {
                                Text(Fmt.date(l.tsMs), format: .dateTime.hour().minute().second())
                                    .foregroundStyle(.tertiary)
                                Text(l.line)
                                    .foregroundStyle(l.stream == "stderr" ? Color.red.opacity(0.9) : (l.stream == "system" ? Color.orange : Color.primary))
                                    .textSelection(.enabled)
                            }
                            .font(.caption.monospaced())
                            .padding(.horizontal, 10).padding(.vertical, 1)
                            .id(i)
                        }
                    }
                    .padding(.vertical, 6)
                }
                .onChange(of: filtered.count) { _, n in
                    if follow, n > 0 { proxy.scrollTo(n - 1, anchor: .bottom) }
                }
            }
        }
        .task(id: service) {
            while !Task.isCancelled {
                if let l = try? await model.api.logs(service, lines: 400) { lines = l }
                try? await Task.sleep(nanoseconds: 2_000_000_000)
            }
        }
    }
}
