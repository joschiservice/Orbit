import OrbitKit
import SwiftUI
import UniformTypeIdentifiers
import WebKit

// MARK: - Web UI fallback

/// WKWebView wrapper for a service's `web_ui`.
public struct WebUIView: View {
    let url: URL
    @State private var reloadToken = 0
    @Environment(\.openURL) private var openURL

    public init(url: URL) { self.url = url }

    public var body: some View {
        VStack(spacing: 0) {
            HStack {
                Image(systemName: url.scheme == "https" ? "lock.fill" : "globe").foregroundStyle(.secondary)
                Text(url.absoluteString).font(.caption.monospaced()).lineLimit(1).truncationMode(.middle)
                Spacer()
                Button { reloadToken += 1 } label: { Image(systemName: "arrow.clockwise") }
                    .accessibilityLabel("Reload")
                Button { openURL(url) } label: { Image(systemName: "safari") }
                    .accessibilityLabel("Open in browser")
            }
            .buttonStyle(.borderless)
            .padding(8)
            .background(.ultraThinMaterial)
            WebViewRepresentable(url: url, reloadToken: reloadToken)
        }
    }
}

#if os(macOS)
struct WebViewRepresentable: NSViewRepresentable {
    let url: URL
    let reloadToken: Int
    func makeCoordinator() -> Coordinator { Coordinator() }
    func makeNSView(context: Context) -> WKWebView {
        let v = WKWebView(frame: .zero, configuration: WKWebViewConfiguration())
        v.allowsBackForwardNavigationGestures = true
        v.load(URLRequest(url: url))
        context.coordinator.loaded = (url, reloadToken)
        return v
    }
    func updateNSView(_ v: WKWebView, context: Context) { context.coordinator.update(v, url, reloadToken) }
}
#else
struct WebViewRepresentable: UIViewRepresentable {
    let url: URL
    let reloadToken: Int
    func makeCoordinator() -> Coordinator { Coordinator() }
    func makeUIView(context: Context) -> WKWebView {
        let v = WKWebView(frame: .zero, configuration: WKWebViewConfiguration())
        v.allowsBackForwardNavigationGestures = true
        v.load(URLRequest(url: url))
        context.coordinator.loaded = (url, reloadToken)
        return v
    }
    func updateUIView(_ v: WKWebView, context: Context) { context.coordinator.update(v, url, reloadToken) }
}
#endif

extension WebViewRepresentable {
    @MainActor final class Coordinator {
        var loaded: (URL, Int)?
        func update(_ v: WKWebView, _ url: URL, _ token: Int) {
            guard let loaded else { return }
            if loaded.0 != url { v.load(URLRequest(url: url)) } else if loaded.1 != token { v.reload() }
            self.loaded = (url, token)
        }
    }
}

// MARK: - Paperless

/// Native paperless adapter view: search & document list, upload.
struct PaperlessView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.openURL) private var openURL
    let service: ServiceState
    @State private var query = ""
    @State private var result = PaperlessSearchResult(count: 0, documents: [])
    @State private var loading = false
    @State private var importing = false

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
                TextField("Search documents", text: $query).textFieldStyle(.plain)
                    .onSubmit { Task { await search() } }
                if loading { ProgressView().controlSize(.small) }
                Button { importing = true } label: { Label("Upload", systemImage: "square.and.arrow.up") }
            }
            .padding(10)
            .background(.ultraThinMaterial)
            List(result.documents) { d in
                Button {
                    if let url = URL(string: d.url) { openURL(url) }
                } label: {
                    VStack(alignment: .leading, spacing: 4) {
                        HStack {
                            Image(systemName: "doc.text").foregroundStyle(OrbitTheme.accent)
                            Text(d.title).font(.body.weight(.medium))
                            Spacer()
                            Text(d.created).font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                        }
                        if !d.correspondent.isEmpty { Text(d.correspondent).font(.caption).foregroundStyle(.secondary) }
                        if !d.snippet.isEmpty { Text(d.snippet).font(.callout).foregroundStyle(.secondary).lineLimit(2) }
                        if !d.tags.isEmpty {
                            HStack { ForEach(d.tags, id: \.self) { t in Text(t).font(.caption2).padding(.horizontal, 6).padding(.vertical, 2).background(.blue.opacity(0.15), in: Capsule()) } }
                        }
                    }
                    .padding(.vertical, 4)
                }
                .buttonStyle(.plain)
            }
            .overlay {
                if result.documents.isEmpty && !loading {
                    ContentUnavailableView.search(text: query)
                }
            }
        }
        .task(id: query) {
            try? await Task.sleep(nanoseconds: 300_000_000)
            await search()
        }
        .fileImporter(isPresented: $importing, allowedContentTypes: [.pdf, .image, .data], allowsMultipleSelection: true) { r in
            if case .success(let urls) = r { for u in urls { CaptureSupport.capture(fileURL: u, model: model) } }
        }
        .dropDestination(for: URL.self) { urls, _ in
            for u in urls { CaptureSupport.capture(fileURL: u, model: model) }
            return true
        }
    }

    private func search() async {
        loading = true
        defer { loading = false }
        do { result = try await model.api.paperlessSearch(query.isEmpty ? "*" : query, limit: 50) } catch { model.report(error) }
    }
}

// MARK: - LM Studio

/// Native LM Studio adapter view: models with load / unload.
struct LMStudioView: View {
    @Environment(AppModel.self) private var model
    let service: ServiceState
    @State private var models: [LMStudioModel] = []
    @State private var busy: Set<String> = []

    var body: some View {
        List {
            if let ms = model.modelsStatus {
                Section("Tiers") {
                    tierRow("Quick", ms.quick, model.config.models.quick)
                    tierRow("Work", ms.work, model.config.models.work)
                }
            }
            Section("Downloaded models") {
                ForEach(models) { m in
                    HStack {
                        Image(systemName: m.type == "embedding" ? "point.3.connected.trianglepath.dotted" : "brain")
                            .foregroundStyle(m.loaded ? .teal : .secondary)
                        VStack(alignment: .leading) {
                            HStack {
                                Text(m.displayName).font(.body.weight(.medium))
                                if let t = m.tier { TierBadge(t) }
                            }
                            Text("\(m.key) · \(Fmt.bytes(m.sizeBytes))").font(.caption.monospaced()).foregroundStyle(.secondary)
                        }
                        Spacer()
                        if busy.contains(m.key) {
                            ProgressView().controlSize(.small)
                        } else {
                            Button(m.loaded ? "Unload" : "Load") { toggle(m) }
                                .buttonStyle(.bordered)
                                .tint(m.loaded ? .orange : .teal)
                        }
                    }
                    .accessibilityElement(children: .combine)
                    .accessibilityAction(named: m.loaded ? "Unload" : "Load") { toggle(m) }
                }
            }
        }
        .task { await load() }
    }

    private func tierRow(_ name: String, _ s: ModelsStatus.TierStatus, _ cfg: TierConfig) -> some View {
        HStack {
            Circle().fill(s.available ? Color.teal : Color.orange).frame(width: 8, height: 8)
            Text(name).font(.body.weight(.medium))
            Text(cfg.model).font(.caption.monospaced()).foregroundStyle(.secondary)
            Spacer()
            Text(s.available ? "ready on \(s.node)" : (cfg.resident ? "offline" : "loads on demand")).font(.caption).foregroundStyle(.secondary)
        }
    }

    private func load() async {
        do { models = try await model.api.lmstudioModels() } catch { model.report(error) }
    }

    private func toggle(_ m: LMStudioModel) {
        busy.insert(m.key)
        Task {
            defer { busy.remove(m.key) }
            do {
                _ = try await model.api.invoke(m.loaded ? "lmstudio.unload_model" : "lmstudio.load_model", ["model": .string(m.key)])
                await load()
                model.modelsStatus = try? await model.api.modelsStatus()
            } catch { model.report(error) }
        }
    }
}

// MARK: - Capture helpers

public enum CaptureSupport {
    /// Reads a file (security-scoped if needed) and sends it to paperless via `capture`.
    @MainActor
    public static func capture(fileURL: URL, model: AppModel, tags: [String] = []) {
        let scoped = fileURL.startAccessingSecurityScopedResource()
        defer { if scoped { fileURL.stopAccessingSecurityScopedResource() } }
        guard let data = try? Data(contentsOf: fileURL) else {
            model.show("Couldn't read \(fileURL.lastPathComponent)", error: true)
            return
        }
        model.capture(filename: fileURL.lastPathComponent, data: data,
                      title: fileURL.deletingPathExtension().lastPathComponent, tags: tags)
    }
}
