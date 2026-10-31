import OrbitKit
import SwiftUI
#if os(macOS)
import AppKit
#endif

/// Apps: Orbit-managed services with an adapter (Mail, Local AI). Browse what's
/// installed, install on a node, watch the install, change models, remove.
public struct AppsView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.horizontalSizeClass) private var sizeClass

    public init() {}

    private var compact: Bool { sizeClass == .compact }
    private let catalog: [AppID] = [.llm, .mail, .paperless, .zettelrobbe]
    private var installed: [AppID] { catalog.filter { model.isInstalled($0) } }
    private var available: [AppID] { catalog.filter { !model.isInstalled($0) } }

    public var body: some View {
        Group {
            if compact { compactBody } else { regularBody }
        }
        .sheet(item: Binding(get: { model.installSheet }, set: { model.installSheet = $0 })) { app in
            InstallSheet(app: app)
                #if os(iOS)
                .presentationDetents([.large])
                #endif
        }
        .task {
            // Probes are cheap; poll while the tab is visible (jobs also arrive as events).
            while !Task.isCancelled {
                await model.refreshApps()
                try? await Task.sleep(nanoseconds: 8_000_000_000)
            }
        }
    }

    // MARK: layouts

    private var regularBody: some View {
        ZStack(alignment: .topLeading) {
            OrbitTheme.canvas.ignoresSafeArea()
            ScrollView {
                VStack(alignment: .leading, spacing: 0) {
                    header
                    grid
                }
                .padding(.horizontal, 32).padding(.top, 24).padding(.bottom, 32)
                .padding(.trailing, model.selectedApp != nil ? 388 : 0)
            }
            .scrollIndicators(.hidden)
            if let app = model.selectedApp {
                HStack {
                    Spacer()
                    AppInspector(app: app, install: { model.installSheet = app }, close: { model.selectedApp = nil })
                        .frame(width: 372)
                        .orbitPanel()
                        .padding(.vertical, 16).padding(.trailing, 16)
                }
                .transition(.move(edge: .trailing).combined(with: .opacity))
            }
        }
        .animation(.spring(duration: 0.3), value: model.selectedApp)
    }

    private var compactBody: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                header
                ForEach(sections, id: \.0) { title, apps in
                    SectionLabel(title: title).padding(.top, 22).padding(.bottom, 10)
                    VStack(spacing: 10) {
                        ForEach(apps) { app in
                            NavigationLink {
                                ScrollView {
                                    AppInspector(app: app, install: { model.installSheet = app }, close: nil).padding(.horizontal, 4)
                                }
                                .background(OrbitTheme.canvas)
                                .navigationTitle(app.title)
                            } label: {
                                AppTile(app: app, selected: false, install: { model.installSheet = app })
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
            }
            .padding(16)
        }
        .background(OrbitTheme.canvas)
        .navigationTitle("Apps")
    }

    private var sections: [(String, [AppID])] {
        [("Installed", installed), ("Available", available)].filter { !$0.1.isEmpty }
    }

    private var header: some View {
        VStack(alignment: .leading, spacing: 6) {
            if !compact { Text("Apps").font(.system(size: 12)).foregroundStyle(.secondary) }
            Text(headline)
                .font(.system(size: compact ? 22 : 30, weight: .semibold))
                .lineLimit(2)
            Text("Apps are services Orbit installs, starts and updates for you, with an adapter so the assistant and your tasks can use them.")
                .font(.system(size: 13)).foregroundStyle(.secondary)
                .frame(maxWidth: 520, alignment: .leading)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private var headline: String {
        let running = catalog.compactMap { model.job(for: $0) }.filter { !$0.state.finished }
        if let j = running.first { return "\(j.title) on \(j.node)…" }
        switch (installed.count, available.count) {
        case (_, 0): return "All apps installed"
        case (0, let a): return "\(a) apps ready to add"
        case (let i, let a): return "\(i) installed, \(a) ready to add"
        }
    }

    private var grid: some View {
        ForEach(sections, id: \.0) { title, apps in
            SectionLabel(title: title).padding(.top, 26).padding(.bottom, 10)
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 260, maximum: 340), spacing: 12, alignment: .top)],
                      alignment: .leading, spacing: 12) {
                ForEach(apps) { app in
                    AppTile(app: app, selected: model.selectedApp == app, install: { model.installSheet = app })
                        .onTapGesture { model.selectedApp = model.selectedApp == app ? nil : app }
                }
            }
        }
    }
}

// MARK: - Tile

struct AppIcon: View {
    let app: AppID
    var size: CGFloat = 44
    var body: some View {
        RoundedRectangle(cornerRadius: size * 0.27, style: .continuous)
            .fill(RadialGradient(colors: [Color(red: 0.27, green: 0.29, blue: 0.38), Color(red: 0.13, green: 0.15, blue: 0.23),
                                          Color(red: 0.09, green: 0.10, blue: 0.15)],
                                 center: UnitPoint(x: 0.35, y: 0.28), startRadius: 0, endRadius: size))
            .overlay(RoundedRectangle(cornerRadius: size * 0.27, style: .continuous)
                .strokeBorder(LinearGradient(colors: [.white.opacity(0.22), .white.opacity(0.02)], startPoint: .top, endPoint: .bottom)))
            .overlay(Image(systemName: app.symbol).font(.system(size: size * 0.42, weight: .medium)).foregroundStyle(.primary))
            .frame(width: size, height: size)
            .shadow(color: .black.opacity(0.35), radius: 5, y: 3)
            .accessibilityHidden(true)
    }
}

struct AppTile: View {
    @Environment(AppModel.self) private var model
    let app: AppID
    let selected: Bool
    let install: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .top, spacing: 12) {
                AppIcon(app: app)
                VStack(alignment: .leading, spacing: 3) {
                    Text(app.title).font(.system(size: 15, weight: .semibold))
                    Text(app.summary).font(.system(size: 12)).foregroundStyle(.secondary)
                        .lineLimit(3).fixedSize(horizontal: false, vertical: true)
                }
            }
            if let job = model.job(for: app), !job.state.finished {
                JobSummary(job: job)
            } else if model.isInstalled(app) {
                installedMeta
            } else {
                availableMeta
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .orbitPanel()
        .overlay(RoundedRectangle(cornerRadius: 14, style: .continuous)
            .strokeBorder(OrbitTheme.cpu.opacity(selected ? 0.45 : 0), lineWidth: 1))
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isButton)
    }

    @ViewBuilder private var installedMeta: some View {
        let svc = model.appService(app)
        let node = model.appNode(app) ?? "?"
        HStack(spacing: 14) {
            HStack(spacing: 6) {
                StateDot(svc?.state ?? .unknown)
                Text((svc?.state ?? .unknown).rawValue.capitalized)
            }
            if app == .llm {
                Text("\(model.localAIRuntime?.title ?? "Runtime") on ") + Text(node).foregroundStyle(.primary)
            } else {
                Text("on ") + Text(node).foregroundStyle(.primary)
            }
        }
        .font(.system(size: 12)).foregroundStyle(.secondary)
        if app == .llm {
            HStack(spacing: 14) {
                Text("Quick ") + Text(shortModel(model.config.models.quick.model)).foregroundStyle(.primary)
                Text("Work ") + Text(shortModel(model.config.models.work.model)).foregroundStyle(.primary)
            }
            .font(.system(size: 12)).foregroundStyle(.secondary).lineLimit(1)
        } else if app == .mail {
            let n = mailAccountCount(model)
            Text(n == 0 ? "No accounts yet" : n == 1 ? "1 account" : "\(n) accounts")
                .font(.system(size: 12)).foregroundStyle(.secondary)
        } else if app == .zettelrobbe {
            Text(model.isInstalled(.llm) ? "Uses Local AI · tags new documents" : "Tags new documents")
                .font(.system(size: 12)).foregroundStyle(.secondary)
        }
    }

    @ViewBuilder private var availableMeta: some View {
        HStack(spacing: 14) {
            switch app {
            case .mail: Text("Gmail, any IMAP"); Text("Best on an always-on node")
            case .llm:
                if let n = model.nodeApps.first(where: { $0.runtimes.lmstudio.installed }) {
                    Text("LM Studio found on ") + Text(n.node).foregroundStyle(.primary)
                } else {
                    Text("Ollama, installed by Orbit")
                }
            case .paperless: Text("Runs in Docker"); Text("OCR in your languages")
            case .zettelrobbe:
                if model.isInstalled(.paperless) {
                    Text("Connects to Paperless-ngx") + Text(model.isInstalled(.llm) ? " and Local AI" : "")
                } else {
                    Text("Needs Paperless-ngx first")
                }
            case .unknown: EmptyView()
            }
        }
        .font(.system(size: 12)).foregroundStyle(.secondary)
        if let job = model.job(for: app), job.state == .failed {
            Label(job.message, systemImage: "exclamationmark.triangle.fill")
                .font(.system(size: 12)).foregroundStyle(OrbitTheme.failed).lineLimit(2)
        }
        Button(model.job(for: app)?.state == .failed ? "Try Again…" : "Install…", action: install)
            .buttonStyle(PillButtonStyle(prominent: true))
    }
}

func shortModel(_ id: String) -> String {
    id.split(separator: "/").last.map(String.init) ?? id
}

@MainActor func mailAccountCount(_ model: AppModel) -> Int {
    model.adapter(for: .mail)?.config.settings["accounts"].arrayValue?.count ?? 0
}

/// Progress line for a running job: current step + bar.
struct JobSummary: View {
    let job: AppJob
    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack {
                Text(job.current?.title ?? job.title).font(.system(size: 12, weight: .medium)).lineLimit(1)
                Spacer()
                Text(Fmt.pct(job.progress * 100)).font(.system(size: 11)).monospacedDigit().foregroundStyle(.secondary)
            }
            ProgressView(value: job.progress).tint(OrbitTheme.cpu)
            if let d = job.current?.detail, !d.isEmpty {
                Text(d).font(.system(size: 11)).foregroundStyle(.secondary).lineLimit(1)
            }
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("\(job.title), \(Int(job.progress * 100)) percent")
    }
}

// MARK: - Job steps

struct JobStepsView: View {
    @Environment(AppModel.self) private var model
    let job: AppJob

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            ForEach(job.steps) { step in
                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 10) {
                        icon(step.state).frame(width: 16, height: 16)
                        Text(step.title).font(.system(size: 13))
                            .foregroundStyle(step.state == .pending || step.state == .skipped ? .secondary : .primary)
                            .lineLimit(1)
                        Spacer(minLength: 0)
                    }
                    if step.progress == nil, !step.detail.isEmpty, step.state != .failed {
                        Text(step.detail).font(.system(size: 11)).foregroundStyle(.secondary)
                            .lineLimit(1).truncationMode(.middle).padding(.leading, 26)
                    }
                    if step.state == .running, let p = step.progress {
                        ProgressView(value: p).tint(OrbitTheme.cpu).padding(.leading, 26)
                        Text(step.detail).font(.system(size: 11)).foregroundStyle(.secondary).monospacedDigit().padding(.leading, 26)
                    }
                }
                .padding(.vertical, 6)
                .accessibilityElement(children: .combine)
            }
            if job.state == .failed, !job.message.isEmpty {
                Text(job.message)
                    .font(.system(size: 12)).foregroundStyle(OrbitTheme.failed)
                    .padding(10).frame(maxWidth: .infinity, alignment: .leading)
                    .background(OrbitTheme.failed.opacity(0.1), in: RoundedRectangle(cornerRadius: 8))
                    .padding(.top, 6)
                    .textSelection(.enabled)
            } else if job.state == .done, !job.message.isEmpty {
                Label(job.message, systemImage: "checkmark.circle.fill")
                    .font(.system(size: 12)).foregroundStyle(OrbitTheme.running).padding(.top, 6)
            }
        }
    }

    @ViewBuilder private func icon(_ s: JobState) -> some View {
        switch s {
        case .done:
            Image(systemName: "checkmark").font(.system(size: 9, weight: .bold)).foregroundStyle(OrbitTheme.running)
                .frame(width: 16, height: 16).background(OrbitTheme.running.opacity(0.16), in: Circle())
        case .running: ProgressView().controlSize(.mini)
        case .failed:
            Image(systemName: "xmark").font(.system(size: 9, weight: .bold)).foregroundStyle(OrbitTheme.failed)
                .frame(width: 16, height: 16).background(OrbitTheme.failed.opacity(0.16), in: Circle())
        case .skipped, .cancelled:
            Image(systemName: "minus").font(.system(size: 9, weight: .bold)).foregroundStyle(.secondary)
                .frame(width: 16, height: 16).background(Color.white.opacity(0.06), in: Circle())
        case .pending: Circle().strokeBorder(Color.white.opacity(0.18), lineWidth: 1.5)
        }
    }
}

// MARK: - Inspector

struct AppInspector: View {
    @Environment(AppModel.self) private var model
    let app: AppID
    let install: () -> Void
    let close: (() -> Void)?
    @State private var confirmRemove = false

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                if let close {
                    InspectorHeader(title: app.title, subtitle: subtitle, leading: AnyView(AppIcon(app: app, size: 38)), close: close)
                } else {
                    HStack(spacing: 12) {
                        AppIcon(app: app, size: 38)
                        Text(subtitle).font(.system(size: 13)).foregroundStyle(.secondary)
                    }
                }
                if let job = model.job(for: app), !job.state.finished || recent(job) {
                    VStack(alignment: .leading, spacing: 8) {
                        SectionLabel(title: job.state.finished ? "Last setup" : job.title,
                                     trailing: job.state.finished ? nil : Fmt.pct(job.progress * 100))
                        JobStepsView(job: job)
                        if !job.state.finished {
                            Button("Cancel") { Task { await model.cancel(job) } }.buttonStyle(PillButtonStyle())
                        }
                    }
                }
                if model.isInstalled(app) {
                    switch app {
                    case .llm: LocalAIDetails()
                    case .mail: MailDetails()
                    case .paperless, .zettelrobbe: WebAppDetails(app: app)
                    case .unknown: EmptyView()
                    }
                    actions
                } else {
                    notInstalled
                }
            }
            .padding(20)
        }
        .scrollIndicators(.hidden)
        .confirmationDialog("Remove \(app.title)?", isPresented: $confirmRemove, titleVisibility: .visible) {
            Button("Remove \(app.title)", role: .destructive) { Task { await model.remove(app) } }
        } message: {
            Text(removeMessage)
        }
    }

    private func recent(_ job: AppJob) -> Bool {
        job.state == .failed || Clock.nowMs - (job.finishedMs ?? 0) < 10 * 60 * 1000
    }

    private var subtitle: String {
        if let job = model.job(for: app), !job.state.finished { return "\(job.title) on \(job.node)" }
        guard model.isInstalled(app) else { return "Not installed" }
        let state = model.appService(app)?.state.rawValue.capitalized ?? "Installed"
        let node = model.appNode(app) ?? "?"
        if app == .llm, let rt = model.localAIRuntime {
            let version = model.probe(node)?.runtimes[rt].version.map { " \($0)" } ?? ""
            return "\(state) on \(node) · \(rt.title)\(version)"
        }
        return "\(state) on \(node)"
    }

    private var notInstalled: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text(app.summary).font(.system(size: 13)).foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            SectionLabel(title: "On your nodes")
            ForEach(model.nodeApps) { n in
                HStack {
                    Text(n.node).font(.system(size: 13))
                    if n.anchor { Text("always on").font(.system(size: 11)).foregroundStyle(.tertiary) }
                    Spacer()
                    Text(nodeNote(n)).font(.system(size: 12)).foregroundStyle(.secondary)
                }
            }
            if model.job(for: app)?.state.finished != false {
                Button(model.job(for: app)?.state == .failed ? "Try Again…" : "Install…", action: install)
                    .buttonStyle(PillButtonStyle(prominent: true))
            }
        }
    }

    private var removeMessage: String {
        let node = model.appNode(app) ?? "the node"
        switch app {
        case .mail: return "Orbit stops orbit-mail and forgets its accounts. Archived mail stays on \(node)."
        case .llm: return "Orbit stops managing the model runtime. Downloaded models stay on disk."
        case .paperless: return "Orbit stops the containers and unregisters Paperless-ngx. Its documents stay in Docker volumes on \(node)."
        case .zettelrobbe: return "Orbit stops the container. Its data stays in a Docker volume on \(node)."
        case .unknown: return ""
        }
    }

    private func nodeNote(_ n: NodeApps) -> String {
        switch app {
        case .paperless: return n.docker.available ? "Docker \(n.docker.version ?? "")" : "No Docker"
        case .zettelrobbe:
            if !n.docker.available { return "No Docker" }
            return model.appNode(.paperless) == n.node ? "Runs here, next to Paperless" : "—"
        case .mail: return n.mail.binary == nil ? "orbit-mail not found" : "Ready"
        case .llm:
            if n.runtimes.lmstudio.installed { return "LM Studio found" }
            if n.runtimes.ollama.installed { return "Ollama found" }
            return n.runtimes.ollama.downloadable ? "Can install Ollama" : "Not supported"
        case .unknown: return ""
        }
    }

    private var actions: some View {
        HStack(spacing: 8) {
            #if os(macOS)
            if app == .llm, model.localAIRuntime == .lmstudio {
                Button("Open LM Studio") {
                    NSWorkspace.shared.open(URL(fileURLWithPath: "/Applications/LM Studio.app"))
                }
                .buttonStyle(PillButtonStyle())
            }
            #endif
            if let svc = model.appService(app), let url = model.webURL(for: svc), app.needsDocker {
                Link("Open \(app.title)", destination: url)
                    .buttonStyle(PillButtonStyle(prominent: true))
            }
            if let svc = model.appService(app) {
                Button("Logs") {
                    model.screen = .mission
                    model.selection = .service(svc.name)
                    model.servicePath = [svc.name]
                }
                .buttonStyle(PillButtonStyle())
            }
            Spacer()
            Button("Remove…") { confirmRemove = true }
                .buttonStyle(PillButtonStyle())
                .foregroundStyle(OrbitTheme.failed)
        }
        .padding(.top, 4)
    }
}

// MARK: Local AI

struct LocalAIDetails: View {
    @Environment(AppModel.self) private var model
    @State private var models: LocalModels?
    @State private var quick = ""
    @State private var work = ""
    @State private var switchTo: LLMRuntime?

    var body: some View {
        let runtime = model.localAIRuntime ?? .lmstudio
        let node = model.appNode(.llm) ?? ""
        let probe = model.probe(node)
        VStack(alignment: .leading, spacing: 20) {
            VStack(alignment: .leading, spacing: 6) {
                SectionLabel(title: "Runtime")
                ForEach(LLMRuntime.allCases) { r in
                    RuntimeOption(runtime: r, node: node, probe: probe, selected: r == runtime) {
                        if r != runtime { switchTo = r }
                    }
                }
            }
            VStack(alignment: .leading, spacing: 4) {
                SectionLabel(title: "Models", trailing: freeSpace(node))
                tierRow("Quick", tier: .quick, selection: $quick, current: model.config.models.quick.model)
                Divider().opacity(0.4)
                tierRow("Work", tier: .work, selection: $work, current: model.config.models.work.model)
                if pendingChange {
                    HStack {
                        Text("Missing models are downloaded first.").font(.system(size: 11)).foregroundStyle(.secondary)
                        Spacer()
                        Button("Revert") { quick = model.config.models.quick.model; work = model.config.models.work.model }
                            .buttonStyle(PillButtonStyle())
                        Button("Apply") { Task { await model.setModels(quick: quick, work: work) } }
                            .buttonStyle(PillButtonStyle(prominent: true))
                    }
                    .padding(.top, 6)
                }
                if let m = models, !m.reachable {
                    Text("\(runtime.title) isn't answering on \(node)\(m.error.map { ": \($0)" } ?? "").")
                        .font(.system(size: 11)).foregroundStyle(OrbitTheme.starting).padding(.top, 4)
                }
            }
            if let svc = model.appService(.llm) {
                VStack(alignment: .leading, spacing: 4) {
                    SectionLabel(title: "Service")
                    row("Address", runtime == .lmstudio ? "127.0.0.1:1234" : "127.0.0.1:11434")
                    row("Service", "\(svc.name) · \(svc.runtime)")
                    if let s = model.modelsStatus {
                        row("Quick tier", s.quick.available ? "Available" : "Unavailable")
                        row("Work tier", s.work.available ? "Available" : "Unavailable")
                    }
                }
            }
        }
        .task(id: "\(runtime.rawValue)|\(model.config.models.quick.model)|\(model.config.models.work.model)") {
            quick = model.config.models.quick.model
            work = model.config.models.work.model
            models = try? await model.api.localModels()
        }
        .sheet(item: $switchTo) { r in
            InstallSheet(app: .llm, runtime: r, node: node)
        }
    }

    private var pendingChange: Bool {
        !quick.isEmpty && !work.isEmpty
            && (quick != model.config.models.quick.model || work != model.config.models.work.model)
            && model.job(for: .llm)?.state.finished != false
    }

    private func freeSpace(_ node: String) -> String? {
        guard let m = model.node(node)?.metrics, m.diskTotal > 0 else { return nil }
        return "\(Fmt.shortBytes(m.diskTotal - min(m.diskUsed, m.diskTotal))) free on \(node)"
    }

    @ViewBuilder
    private func tierRow(_ label: String, tier: Tier, selection: Binding<String>, current: String) -> some View {
        let downloaded = models?.downloaded ?? []
        let have = downloaded.first { $0.id.caseInsensitiveCompare(selection.wrappedValue) == .orderedSame }
        let step = model.job(for: .llm).flatMap { j in j.state.finished ? nil : j.steps.first { $0.id == "model-\(tier.rawValue)" && $0.state == .running } }
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Text(label).font(.system(size: 12)).foregroundStyle(.secondary).frame(width: 44, alignment: .leading)
            VStack(alignment: .leading, spacing: 4) {
                Menu {
                    if !downloaded.isEmpty {
                        Section("Downloaded") {
                            ForEach(downloaded) { m in
                                Button { selection.wrappedValue = m.id } label: {
                                    Text("\(m.title) · \(Fmt.shortBytes(m.sizeBytes))")
                                }
                            }
                        }
                    }
                    let suggested = (models?.suggested ?? []).filter { s in !downloaded.contains { $0.id == s.id } }
                    if !suggested.isEmpty {
                        Section("Download") {
                            ForEach(suggested) { s in
                                Button { selection.wrappedValue = s.id } label: { Text("\(s.title) — \(s.note)") }
                            }
                        }
                    }
                } label: {
                    HStack(spacing: 8) {
                        Circle().fill(have?.loaded == true ? OrbitTheme.running : have != nil ? OrbitTheme.stopped : OrbitTheme.cpu)
                            .frame(width: 6, height: 6)
                        Text(shortModel(selection.wrappedValue)).font(.system(size: 12.5)).lineLimit(1)
                        Spacer(minLength: 4)
                        Image(systemName: "chevron.up.chevron.down").font(.system(size: 9)).foregroundStyle(.secondary)
                    }
                    .padding(.horizontal, 10).padding(.vertical, 6)
                    .background(Color.white.opacity(0.06), in: RoundedRectangle(cornerRadius: 8))
                }
                .menuStyle(.button)
                .buttonStyle(.plain)
                if let step, let p = step.progress {
                    ProgressView(value: p).tint(OrbitTheme.cpu)
                    Text(step.detail).font(.system(size: 11)).foregroundStyle(.secondary).monospacedDigit()
                } else {
                    Text(note(have, tier: tier, selected: selection.wrappedValue, current: current))
                        .font(.system(size: 11)).foregroundStyle(.secondary)
                }
            }
        }
        .padding(.vertical, 6)
    }

    private func note(_ have: LocalModels.Model?, tier: Tier, selected: String, current: String) -> String {
        guard let have else { return models == nil ? " " : "Not downloaded yet" }
        var parts = [Fmt.shortBytes(have.sizeBytes)]
        if !have.format.isEmpty { parts.append(have.format) }
        if selected == current {
            parts.insert(have.loaded ? (tier == .quick ? "Stays loaded" : "Loaded") : (tier == .quick ? "Loads on first use" : "Loads on demand"), at: 0)
        }
        return parts.joined(separator: " · ")
    }

    private func row(_ k: String, _ v: String) -> some View {
        HStack {
            Text(k).font(.system(size: 12.5))
            Spacer()
            Text(v).font(.system(size: 12.5)).foregroundStyle(.secondary).monospacedDigit().lineLimit(1)
        }
        .padding(.vertical, 3)
    }
}

struct RuntimeOption: View {
    let runtime: LLMRuntime
    let node: String
    let probe: NodeApps?
    let selected: Bool
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack(alignment: .top, spacing: 10) {
                Circle()
                    .strokeBorder(selected ? OrbitTheme.cpu : Color.secondary, lineWidth: selected ? 4 : 1.5)
                    .frame(width: 14, height: 14).padding(.top, 2)
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 8) {
                        Text(runtime.title).font(.system(size: 13, weight: .medium))
                        if let tag { Tag(text: tag.0, positive: tag.1) }
                    }
                    Text(runtime == .lmstudio
                         ? "Uses the LM Studio you already have. MLX and GGUF models; manage them in its app too."
                         : "Open source and runs without an app. Orbit downloads and runs it. Good for Linux nodes.")
                        .font(.system(size: 12)).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                }
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 12).padding(.vertical, 10)
            .background(selected ? OrbitTheme.cpu.opacity(0.06) : .clear, in: RoundedRectangle(cornerRadius: 10))
            .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(selected ? OrbitTheme.cpu.opacity(0.5) : .white.opacity(0.07)))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }

    private var tag: (String, Bool)? {
        guard let probe else { return nil }
        let p = probe.runtimes[runtime]
        switch runtime {
        case .lmstudio: return p.installed ? ("Found on \(node)", true) : ("Not on \(node)", false)
        case .ollama:
            if p.managed { return ("Installed by Orbit", true) }
            if p.installed { return ("Found on \(node)", true) }
            return p.downloadable ? ("Orbit installs it", false) : ("Not available", false)
        }
    }
}

struct Tag: View {
    let text: String
    var positive = true
    var body: some View {
        Text(text)
            .font(.system(size: 10.5, weight: .medium))
            .padding(.horizontal, 6).padding(.vertical, 1)
            .foregroundStyle(positive ? OrbitTheme.running : .secondary)
            .background(positive ? OrbitTheme.running.opacity(0.14) : Color.white.opacity(0.08), in: RoundedRectangle(cornerRadius: 5))
    }
}

// MARK: Mail

struct MailDetails: View {
    @Environment(AppModel.self) private var model
    @State private var accounts: [JSONValue] = []
    @State private var semantic: JSONValue = .null
    @State private var adding = false

    var body: some View {
        VStack(alignment: .leading, spacing: 20) {
            VStack(alignment: .leading, spacing: 6) {
                SectionLabel(title: "Accounts", trailing: accounts.isEmpty ? nil : "\(accounts.count)")
                if accounts.isEmpty {
                    Text(mailAccountCount(model) == 0 ? "No accounts yet. Add one to start syncing." : "Loading…")
                        .font(.system(size: 12)).foregroundStyle(.secondary)
                }
                ForEach(accounts.indices, id: \.self) { i in accountRow(accounts[i]) }
                Button("Add Account…") { adding = true }.buttonStyle(PillButtonStyle()).padding(.top, 4)
            }
            if semantic != .null { semanticIndex }
            if let svc = model.appService(.mail) {
                VStack(alignment: .leading, spacing: 4) {
                    SectionLabel(title: "Service")
                    HStack { Text("API").font(.system(size: 12.5)); Spacer(); Text("127.0.0.1:7480").font(.system(size: 12.5)).foregroundStyle(.secondary) }
                    HStack { Text("Runtime").font(.system(size: 12.5)); Spacer(); Text(svc.runtime).font(.system(size: 12.5)).foregroundStyle(.secondary) }
                }
            }
        }
        .task(id: mailAccountCount(model)) {
            while !Task.isCancelled {
                if let v = try? await model.api.invoke("mail.accounts"), let list = v["accounts"].arrayValue {
                    accounts = list
                    semantic = v["semantic"]
                }
                try? await Task.sleep(nanoseconds: 10_000_000_000)
            }
        }
        .sheet(isPresented: $adding) { AddMailAccountSheet() }
    }

    /// Embedding progress of semantic search (orbit-mail's `semantic` status).
    private var semanticIndex: some View {
        let state = semantic["state"].stringValue ?? ""
        let done = semantic["done"].doubleValue ?? 0, total = semantic["total"].doubleValue ?? 0
        let model = semantic["model"].stringValue ?? ""
        let (label, color): (String, Color) = switch state {
        case "ready": ("Ready", OrbitTheme.running)
        case "indexing": ("Indexing", OrbitTheme.cpu)
        case "error": ("Paused", OrbitTheme.failed)
        default: ("Waiting for Local AI", OrbitTheme.starting)
        }
        return VStack(alignment: .leading, spacing: 6) {
            SectionLabel(title: "Search by meaning")
            HStack {
                Circle().fill(color).frame(width: 6, height: 6)
                Text(label).font(.system(size: 13))
                Spacer()
                if total > 0 {
                    Text("\(Int(done).formatted()) of \(Int(total).formatted()) messages")
                        .font(.system(size: 12)).foregroundStyle(.secondary).monospacedDigit()
                }
            }
            if state == "indexing", total > 0 {
                ProgressView(value: done, total: total).tint(OrbitTheme.cpu)
            }
            Text(state == "waiting" || state == "error"
                 ? (semantic["error"].stringValue ?? "")
                 : "Finds mail by what it's about, in any language, alongside exact words\(model.isEmpty ? "" : " · \(shortModelName(model))").")
                .font(.system(size: 12)).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        }
    }

    private func accountRow(_ a: JSONValue) -> some View {
        let state = a["state"].stringValue ?? ""
        let done = a["progress"]["done"].doubleValue ?? 0, total = a["progress"]["total"].doubleValue ?? 0
        return VStack(alignment: .leading, spacing: 4) {
            HStack {
                Circle().fill(state == "error" ? OrbitTheme.failed : state == "idle" ? OrbitTheme.running : OrbitTheme.cpu).frame(width: 6, height: 6)
                Text(a["email"].stringValue ?? "").font(.system(size: 13)).lineLimit(1)
                Spacer()
                Text(state.capitalized).font(.system(size: 11)).foregroundStyle(.secondary)
            }
            if state == "backfilling", total > 0 {
                ProgressView(value: done / total).tint(OrbitTheme.cpu)
                Text("\(Int(done).formatted()) of \(Int(total).formatted()) messages").font(.system(size: 11)).foregroundStyle(.secondary)
            } else if let e = a["last_error"].stringValue, !e.isEmpty {
                Text(e).font(.system(size: 11)).foregroundStyle(OrbitTheme.failed).lineLimit(2)
            } else if let n = a["counts"]["messages"].doubleValue {
                Text("\(Int(n).formatted()) messages").font(.system(size: 11)).foregroundStyle(.secondary)
            }
        }
        .padding(.vertical, 5)
    }
}

// MARK: - Install sheet

/// Choose a node (and runtime / account), then watch the install.
struct InstallSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    let app: AppID
    @State private var node: String
    @State private var runtime: LLMRuntime
    @State private var quick = ""
    @State private var work = ""
    @State private var models: LocalModels?
    @State private var account = MailAccountInput()
    @State private var paperless = PaperlessInput(ocrLanguage: PaperlessOptions.defaultOCR)
    @State private var jobID: String?
    @State private var busy = false

    init(app: AppID, runtime: LLMRuntime? = nil, node: String? = nil) {
        self.app = app
        _node = State(initialValue: node ?? "")
        _runtime = State(initialValue: runtime ?? .lmstudio)
        _preset = State(initialValue: runtime != nil)
    }
    @State private var preset: Bool

    private var job: AppJob? { jobID.flatMap { model.jobs[$0] } }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 12) {
                AppIcon(app: app, size: 38)
                VStack(alignment: .leading, spacing: 2) {
                    Text(job?.title ?? "Install \(app.title)").font(.system(size: 20, weight: .semibold))
                    Text(sheetSubtitle)
                        .font(.system(size: 12)).foregroundStyle(.secondary)
                }
            }
            .padding(.bottom, 18)
            ScrollView {
                VStack(alignment: .leading, spacing: 18) {
                    if let job {
                        JobStepsView(job: job)
                    } else {
                        nodePicker
                        if app == .llm { runtimePicker; modelPickers }
                        if app == .mail { mailAccount }
                        if app == .paperless { paperlessForm }
                        if app == .zettelrobbe { zettelrobbeSummary }
                    }
                }
            }
            .scrollIndicators(.hidden)
            footer.padding(.top, 18)
        }
        .padding(26)
        #if os(macOS)
        .frame(width: 560, height: 600)
        #endif
        .background(Color(red: 0.11, green: 0.118, blue: 0.149))
        .task { await setUp() }
        .onChange(of: node) { pickDefaults() }
        .onChange(of: runtime) { Task { await loadModels() } }
    }

    // MARK: form

    private var nodes: [NodeApps] { model.nodeApps }

    private var nodePicker: some View {
        VStack(alignment: .leading, spacing: 8) {
            SectionLabel(title: "Runs on")
            if nodes.isEmpty {
                Text("No node is online.").font(.system(size: 12)).foregroundStyle(.secondary)
            }
            LazyVGrid(columns: [GridItem(.flexible(), spacing: 8), GridItem(.flexible(), spacing: 8)], spacing: 8) {
                ForEach(nodes) { n in
                    Choice(selected: node == n.node, title: n.node, tag: recommended(n) ? ("Recommended", true) : nil,
                           detail: nodeDetail(n)) { node = n.node }
                }
            }
        }
    }

    private func recommended(_ n: NodeApps) -> Bool { n.node == recommendedNode }

    private var recommendedNode: String? {
        switch app {
        case .mail: return (nodes.first { $0.anchor && $0.mail.binary != nil } ?? nodes.first { $0.mail.binary != nil })?.node
        case .llm:
            if let n = nodes.first(where: { $0.runtimes.lmstudio.installed }) { return n.node }
            return nodes.max { (model.node($0.node)?.metrics?.memTotal ?? 0) < (model.node($1.node)?.metrics?.memTotal ?? 0) }?.node
        case .paperless: return (nodes.first { $0.anchor && $0.docker.available } ?? nodes.first { $0.docker.available })?.node
        case .zettelrobbe: return model.appNode(.paperless)
        case .unknown: return nil
        }
    }

    private func nodeDetail(_ n: NodeApps) -> String {
        switch app {
        case .mail:
            if n.mail.binary == nil { return "orbit-mail not found" }
            return n.anchor ? "Always on, so mail keeps syncing" : (n.os == "macos" ? "Syncs only while awake" : "Ready")
        case .llm:
            let mem = model.node(n.node)?.metrics.map { Fmt.shortBytes($0.memTotal) + " memory" } ?? ""
            let found = n.runtimes.lmstudio.installed ? "LM Studio found" : n.runtimes.ollama.installed ? "Ollama found" : ""
            return [found, mem].filter { !$0.isEmpty }.joined(separator: " · ")
        case .paperless:
            guard n.docker.available else { return "Docker isn't installed or running" }
            return n.anchor ? "Always on · Docker \(n.docker.version ?? "")" : "Docker \(n.docker.version ?? "")"
        case .zettelrobbe:
            if model.appNode(.paperless) != n.node { return "Paperless-ngx runs elsewhere" }
            return n.docker.available ? "Next to Paperless-ngx" : "Docker isn't running"
        case .unknown: return ""
        }
    }

    private var runtimePicker: some View {
        VStack(alignment: .leading, spacing: 6) {
            SectionLabel(title: "Runtime")
            ForEach(LLMRuntime.allCases) { r in
                RuntimeOption(runtime: r, node: node, probe: model.probe(node), selected: runtime == r) { runtime = r }
                    .disabled(r == .lmstudio && model.probe(node)?.runtimes.lmstudio.installed != true)
                    .opacity(r == .lmstudio && model.probe(node)?.runtimes.lmstudio.installed != true ? 0.5 : 1)
            }
        }
    }

    private var modelPickers: some View {
        VStack(alignment: .leading, spacing: 8) {
            SectionLabel(title: "Models")
            modelMenu("Quick", $quick)
            modelMenu("Work", $work)
            Text(models?.reachable == true
                 ? "Models that aren't on \(node.isEmpty ? "the node" : node) yet are downloaded as part of the install."
                 : "\(runtime.title) isn't running yet. Orbit uses models already on \(node.isEmpty ? "the node" : node) and downloads these only if there are none.")
                .font(.system(size: 11)).foregroundStyle(.secondary)
        }
    }

    private func modelMenu(_ label: String, _ sel: Binding<String>) -> some View {
        let downloaded = models?.downloaded ?? []
        let suggested = (models?.suggested ?? []).filter { s in !downloaded.contains { $0.id == s.id } }
        return HStack {
            Text(label).font(.system(size: 12)).foregroundStyle(.secondary).frame(width: 44, alignment: .leading)
            Picker(label, selection: sel) {
                if !downloaded.isEmpty {
                    Section("Downloaded") {
                        ForEach(downloaded) { m in Text("\(m.title) · \(Fmt.shortBytes(m.sizeBytes))").tag(m.id) }
                    }
                }
                Section("Download") {
                    ForEach(suggested) { s in Text(s.title).tag(s.id) }
                }
                if !sel.wrappedValue.isEmpty && !downloaded.contains(where: { $0.id == sel.wrappedValue })
                    && !suggested.contains(where: { $0.id == sel.wrappedValue }) {
                    Text(sel.wrappedValue).tag(sel.wrappedValue)
                }
            }
            .labelsHidden()
        }
    }

    private var sheetSubtitle: String {
        switch app {
        case .mail: "orbit-mail · IMAP sync, search and archive"
        case .llm: "Model runtime for the assistant and tasks"
        case .paperless: "Document archive with OCR · runs in Docker"
        case .zettelrobbe: "AI tagging and OCR rescue for Paperless-ngx · runs in Docker"
        case .unknown: ""
        }
    }

    private var paperlessForm: some View {
        VStack(alignment: .leading, spacing: 10) {
            SectionLabel(title: "Admin account")
            HStack(spacing: 8) {
                SheetField(label: "User name") {
                    TextField("", text: $paperless.username, prompt: Text("admin").foregroundStyle(.tertiary)).autocorrectionDisabled()
                }
                SheetField(label: "Password") {
                    SecureField("", text: $paperless.password, prompt: Text("at least 8 characters").foregroundStyle(.tertiary))
                }
            }
            HStack(alignment: .top, spacing: 8) {
                SheetField(label: "OCR languages") {
                    SearchableSelect(
                        summary: PaperlessOptions.languageNames(paperless.ocrLanguage),
                        placeholder: "English",
                        items: PaperlessOptions.languages,
                        selection: PaperlessOptions.codes(paperless.ocrLanguage),
                        multiple: true,
                        title: \.name,
                        detail: { $0.builtIn ? "" : "downloads on the first start" },
                        trailing: \.code,
                        keywords: { [$0.name, $0.code] },
                        onPick: toggleLanguage
                    )
                }
                SheetField(label: "Time zone") {
                    SearchableSelect(
                        summary: paperless.timeZone.isEmpty ? "" : {
                            let z = PaperlessOptions.Zone(id: paperless.timeZone)
                            return "\(z.city) · \(z.offset)"
                        }(),
                        placeholder: "Node's time zone",
                        items: PaperlessOptions.zones,
                        selection: [paperless.timeZone],
                        title: \.city,
                        detail: \.id,
                        trailing: \.offset,
                        keywords: { [$0.id, $0.offset] },
                        onPick: { paperless.timeZone = $0.id }
                    )
                }
            }
            if PaperlessOptions.codes(paperless.ocrLanguage).contains(where: { !PaperlessOptions.builtInOCR.contains($0) }) {
                Note(text: "Languages other than English, German, French, Italian and Spanish are downloaded when Paperless-ngx starts for the first time, which makes that start take a bit longer.")
            }
            Note(text: "You sign in to Paperless-ngx with this account. The password stays on \(node.isEmpty ? "the node" : node); Orbit keeps only an API token there for the assistant.")
        }
    }

    /// Add or remove an OCR language; the first chosen one stays first (it's Paperless's main language).
    private func toggleLanguage(_ lang: PaperlessOptions.Language) {
        var codes = PaperlessOptions.codes(paperless.ocrLanguage)
        if let i = codes.firstIndex(of: lang.code) { codes.remove(at: i) } else { codes.append(lang.code) }
        paperless.ocrLanguage = codes.joined(separator: "+")
    }

    private var zettelrobbeSummary: some View {
        VStack(alignment: .leading, spacing: 8) {
            SectionLabel(title: "Connects to")
            connection("Paperless-ngx", ok: model.isInstalled(.paperless),
                       detail: model.appNode(.paperless).map { "on \($0), with its API token" } ?? "install it first")
            connection("Local AI", ok: model.isInstalled(.llm),
                       detail: model.isInstalled(.llm) ? "through Orbit (quick model), wherever it runs" : "not installed: choose a provider in Zettelrobbe's setup")
            Note(text: "After the install, open Zettelrobbe once to create its login. Its setup page is reachable only from your tailnet.")
        }
    }

    private func connection(_ title: String, ok: Bool, detail: String) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: ok ? "checkmark.circle.fill" : "circle.dashed")
                .foregroundStyle(ok ? OrbitTheme.running : .secondary)
            Text(title).font(.system(size: 13, weight: .medium))
            Text(detail).font(.system(size: 12)).foregroundStyle(.secondary)
        }
    }

    private var mailAccount: some View {
        VStack(alignment: .leading, spacing: 8) {
            SectionLabel(title: "Account", trailing: "optional")
            MailAccountFields(account: $account, node: node)
        }
    }

    // MARK: footer

    @ViewBuilder private var footer: some View {
        HStack(spacing: 8) {
            if let job {
                Text(job.state.finished ? "" : "You can close this; it continues in the background.")
                    .font(.system(size: 12)).foregroundStyle(.secondary)
                Spacer()
                if !job.state.finished {
                    Button("Cancel Install") { Task { await model.cancel(job) } }.buttonStyle(PillButtonStyle())
                }
                if job.state == .failed {
                    Button("Back") { jobID = nil }.buttonStyle(PillButtonStyle())
                }
                Button(job.state.finished ? "Done" : "Hide") { dismiss() }
                    .buttonStyle(PillButtonStyle(prominent: true))
                    .keyboardShortcut(.defaultAction)
            } else {
                Spacer()
                Button("Cancel") { dismiss() }.buttonStyle(PillButtonStyle()).keyboardShortcut(.cancelAction)
                Button(installTitle) { Task { await install() } }
                    .buttonStyle(PillButtonStyle(prominent: true))
                    .keyboardShortcut(.defaultAction)
                    .disabled(!canInstall || busy)
                    .opacity(canInstall && !busy ? 1 : 0.5)
            }
        }
    }

    private var installTitle: String {
        if app == .mail && account.email.trimmingCharacters(in: .whitespaces).isEmpty { return "Install Without Account" }
        if app == .llm && model.isInstalled(.llm) {
            return model.localAIRuntime == runtime && model.appNode(.llm) == node ? "Reinstall" : "Switch to \(runtime.title)"
        }
        return "Install"
    }

    private var canInstall: Bool {
        guard !node.isEmpty else { return false }
        switch app {
        case .mail:
            if model.probe(node)?.mail.binary == nil { return false }
            let email = account.email.trimmingCharacters(in: .whitespaces)
            if email.isEmpty { return true }
            return email.contains("@") && !account.password.isEmpty && (account.provider == "gmail" || !account.host.isEmpty)
        case .llm:
            if runtime == .lmstudio && model.probe(node)?.runtimes.lmstudio.installed != true { return false }
            if runtime == .ollama, let p = model.probe(node)?.runtimes.ollama, !p.installed && !p.downloadable { return false }
            return !quick.isEmpty && !work.isEmpty
        case .paperless:
            return model.probe(node)?.docker.available == true && paperless.password.count >= 8
                && !paperless.password.contains("'") && !paperless.username.trimmingCharacters(in: .whitespaces).isEmpty
        case .zettelrobbe:
            return model.probe(node)?.docker.available == true && model.appNode(.paperless) == node
        case .unknown: return false
        }
    }

    // MARK: actions

    private func setUp() async {
        if model.nodeApps.isEmpty { await model.refreshApps() }
        if node.isEmpty { node = recommendedNode ?? nodes.first?.node ?? "" }
        pickDefaults()
        await loadModels()
    }

    private func pickDefaults() {
        guard app == .llm, !preset else { return }
        let lm = model.probe(node)?.runtimes.lmstudio.installed == true
        runtime = lm ? .lmstudio : .ollama
    }

    private func loadModels() async {
        guard app == .llm else { return }
        let fits: (String) -> Bool = { runtime == .lmstudio ? ($0.contains("/") && !$0.contains(":")) : (!$0.contains("/") || $0.contains(":")) }
        // Downloaded models only when the runtime already runs there; suggestions otherwise.
        let m = try? await model.api.localModels(node: node.isEmpty ? nil : node, runtime: runtime)
        models = m
        let current = (model.config.models.quick.model, model.config.models.work.model)
        let suggested = m?.suggested ?? []
        let downloaded = m?.downloaded ?? []
        let has: (String) -> Bool = { id in downloaded.contains { $0.id.caseInsensitiveCompare(id) == .orderedSame } }
        // Prefer models that are already on the node over downloading the defaults.
        let picked = Self.pickDownloaded(downloaded)
        quick = has(current.0) ? current.0 : picked.quick ?? (fits(current.0) ? current.0 : suggested.first?.id ?? "")
        work = has(current.1) ? current.1 : picked.work ?? (fits(current.1) ? current.1 : (suggested.dropFirst().first ?? suggested.first)?.id ?? "")
    }

    /// Quick: a mixture-of-experts (`…-a3b`) or the smallest model; work: the largest dense one
    /// (same rule as the agent's `pick_downloaded`).
    static func pickDownloaded(_ have: [LocalModels.Model]) -> (quick: String?, work: String?) {
        let llms = have.filter { !$0.id.lowercased().contains("embed") }
        func moe(_ id: String) -> Bool {
            id.lowercased().split(whereSeparator: { "-_/:".contains($0) }).contains { p in
                p.count >= 3 && p.first == "a" && p.last == "b" && p.dropFirst().dropLast().allSatisfy(\.isNumber)
            }
        }
        let quick = (llms.filter { moe($0.id) }.min { $0.sizeBytes < $1.sizeBytes } ?? llms.min { $0.sizeBytes < $1.sizeBytes })?.id
        let rest = llms.filter { $0.id != quick }
        let work = (rest.filter { !moe($0.id) }.max { $0.sizeBytes < $1.sizeBytes } ?? rest.max { $0.sizeBytes < $1.sizeBytes })?.id ?? quick
        return (quick, work)
    }

    private func install() async {
        busy = true
        defer { busy = false }
        let job: AppJob?
        switch app {
        case .mail:
            var a = account
            a.email = a.email.trimmingCharacters(in: .whitespaces)
            job = await model.installMail(node: node, account: a.email.isEmpty ? nil : a)
        case .llm:
            // Runtime not running yet: let the agent choose once it can see what's downloaded.
            let known = models?.reachable == true
            job = await model.installLocalAI(node: node, runtime: runtime, quick: known ? quick : "", work: known ? work : "")
        case .paperless: job = await model.installPaperless(node: node, paperless)
        case .zettelrobbe: job = await model.installZettelrobbe(node: node)
        case .unknown: job = nil
        }
        if let job { jobID = job.id }
    }
}

/// Selectable card (node choice).
struct Choice: View {
    let selected: Bool
    let title: String
    var tag: (String, Bool)?
    var detail: String
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack(alignment: .top, spacing: 10) {
                Circle()
                    .strokeBorder(selected ? OrbitTheme.cpu : Color.secondary, lineWidth: selected ? 4 : 1.5)
                    .frame(width: 14, height: 14).padding(.top, 2)
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 8) {
                        Text(title).font(.system(size: 13, weight: .medium))
                        if let tag { Tag(text: tag.0, positive: tag.1) }
                    }
                    if !detail.isEmpty {
                        Text(detail).font(.system(size: 12)).foregroundStyle(.secondary).lineLimit(2)
                    }
                }
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 12).padding(.vertical, 10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(selected ? OrbitTheme.cpu.opacity(0.06) : .clear, in: RoundedRectangle(cornerRadius: 10))
            .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(selected ? OrbitTheme.cpu.opacity(0.5) : .white.opacity(0.07)))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}

/// Gmail / IMAP account fields. The password is sent only to the node running orbit-mail.
struct MailAccountFields: View {
    @Binding var account: MailAccountInput
    var node: String

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Picker("Provider", selection: $account.provider) {
                    Text("Gmail").tag("gmail")
                    Text("Other IMAP").tag("imap")
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
                Spacer()
            }
            HStack(spacing: 8) {
                field("Address") {
                    TextField("", text: $account.email, prompt: Text(account.provider == "gmail" ? "you@gmail.com" : "you@example.org").foregroundStyle(.tertiary))
                        .textContentType(.emailAddress)
                        #if os(iOS)
                        .keyboardType(.emailAddress).textInputAutocapitalization(.never)
                        #endif
                        .autocorrectionDisabled()
                }
                field(account.provider == "gmail" ? "App password" : "Password") {
                    SecureField("", text: $account.password, prompt: Text(account.provider == "gmail" ? "xxxx xxxx xxxx xxxx" : "").foregroundStyle(.tertiary))
                }
            }
            if account.provider == "imap" {
                HStack(spacing: 8) {
                    field("IMAP server") {
                        TextField("", text: $account.host, prompt: Text("imap.example.org").foregroundStyle(.tertiary))
                            .autocorrectionDisabled()
                            #if os(iOS)
                            .textInputAutocapitalization(.never)
                            #endif
                    }
                    field("Port") {
                        TextField("", value: $account.port, format: .number.grouping(.never), prompt: Text(account.starttls ? "143" : "993"))
                    }
                    .frame(width: 90)
                }
                Toggle("Use STARTTLS", isOn: $account.starttls).font(.system(size: 12))
            }
            HStack(alignment: .top, spacing: 8) {
                Image(systemName: "lock.fill").font(.system(size: 11)).foregroundStyle(.secondary)
                VStack(alignment: .leading, spacing: 4) {
                    Text("The password goes straight to \(node.isEmpty ? "the node" : node) and is stored only there, outside the shared config.")
                    if account.provider == "gmail" {
                        Link("How to create a Gmail app password", destination: URL(string: "https://myaccount.google.com/apppasswords")!)
                    }
                }
                .font(.system(size: 12)).foregroundStyle(.secondary)
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Color.white.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
        }
    }

    private func field<C: View>(_ label: String, @ViewBuilder _ content: () -> C) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            Text(label).font(.system(size: 12)).foregroundStyle(.secondary)
            content()
                .textFieldStyle(.plain)
                .font(.system(size: 13))
                .padding(.horizontal, 10).padding(.vertical, 7)
                .background(Color.black.opacity(0.25), in: RoundedRectangle(cornerRadius: 8))
                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(.white.opacity(0.09)))
        }
    }
}

struct AddMailAccountSheet: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var account = MailAccountInput()
    @State private var jobID: String?

    private var job: AppJob? { jobID.flatMap { model.jobs[$0] } }

    var body: some View {
        VStack(alignment: .leading, spacing: 18) {
            HStack(spacing: 12) {
                AppIcon(app: .mail, size: 38)
                Text("Add a Mail Account").font(.system(size: 20, weight: .semibold))
            }
            if let job {
                JobStepsView(job: job)
            } else {
                MailAccountFields(account: $account, node: model.appNode(.mail) ?? "")
            }
            Spacer(minLength: 0)
            HStack {
                Spacer()
                if let job {
                    if job.state == .failed { Button("Back") { jobID = nil }.buttonStyle(PillButtonStyle()) }
                    Button(job.state.finished ? "Done" : "Hide") { dismiss() }.buttonStyle(PillButtonStyle(prominent: true))
                } else {
                    Button("Cancel") { dismiss() }.buttonStyle(PillButtonStyle()).keyboardShortcut(.cancelAction)
                    Button("Add Account") {
                        Task {
                            var a = account
                            a.email = a.email.trimmingCharacters(in: .whitespaces)
                            if let j = await model.addMailAccount(a) { jobID = j.id }
                        }
                    }
                    .buttonStyle(PillButtonStyle(prominent: true))
                    .keyboardShortcut(.defaultAction)
                    .disabled(!account.email.contains("@") || account.password.isEmpty)
                }
            }
        }
        .padding(26)
        #if os(macOS)
        .frame(width: 520, height: 420)
        #endif
        .background(Color(red: 0.11, green: 0.118, blue: 0.149))
    }
}

// MARK: - Docker apps

struct WebAppDetails: View {
    @Environment(AppModel.self) private var model
    let app: AppID

    var body: some View {
        VStack(alignment: .leading, spacing: 20) {
            if app == .paperless, let g = model.glance(for: model.appService(.paperless)?.name ?? "paperless") {
                VStack(alignment: .leading, spacing: 8) {
                    SectionLabel(title: "Archive")
                    GlanceRow(glance: g)
                }
            }
            if app == .zettelrobbe {
                VStack(alignment: .leading, spacing: 6) {
                    SectionLabel(title: "Connected to")
                    row("Paperless-ngx", model.isInstalled(.paperless) ? "on \(model.appNode(.paperless) ?? "?")" : "Not installed")
                    row("AI", model.isInstalled(.llm) ? "Local AI via Orbit (quick model)" : "Set in Zettelrobbe")
                }
            }
            if let svc = model.appService(app) {
                VStack(alignment: .leading, spacing: 4) {
                    SectionLabel(title: "Service")
                    if let url = model.webURL(for: svc) { row("Address", url.absoluteString) }
                    row("Runtime", "Docker Compose · orbit-\(app.rawValue)")
                    if svc.memBytes > 0 { row("Memory", Fmt.shortBytes(svc.memBytes)) }
                    if !svc.detail.isEmpty { row("Status", svc.detail) }
                }
            }
        }
    }

    private func row(_ k: String, _ v: String) -> some View {
        HStack {
            Text(k).font(.system(size: 12.5))
            Spacer()
            Text(v).font(.system(size: 12.5)).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
        }
        .padding(.vertical, 3)
    }
}

/// Labeled text field used in install sheets.
struct SheetField<Content: View>: View {
    let label: String
    @ViewBuilder let content: Content
    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            Text(label).font(.system(size: 12)).foregroundStyle(.secondary)
            content
                .textFieldStyle(.plain)
                .font(.system(size: 13))
                .padding(.horizontal, 10).padding(.vertical, 7)
                .background(Color.black.opacity(0.25), in: RoundedRectangle(cornerRadius: 8))
                .overlay(RoundedRectangle(cornerRadius: 8).strokeBorder(.white.opacity(0.09)))
        }
    }
}

/// Small explanatory box with a lock.
struct Note: View {
    let text: String
    var body: some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: "lock.fill").font(.system(size: 11)).foregroundStyle(.secondary)
            Text(text).font(.system(size: 12)).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.white.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
    }
}
