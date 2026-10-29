import OrbitKit
import SwiftUI
import UIKit
import UniformTypeIdentifiers

/// Share sheet → `capture` → paperless. Uses the app-group data dir so it acts as the
/// same enrolled device as the app.
@objc(ShareViewController)
final class ShareViewController: UIViewController {
    private let state = ShareState()

    override func viewDidLoad() {
        super.viewDidLoad()
        let host = UIHostingController(rootView: ShareView(state: state, done: { [weak self] in self?.finish() },
                                                           cancel: { [weak self] in self?.cancel() }))
        addChild(host)
        host.view.frame = view.bounds
        host.view.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        view.addSubview(host.view)
        host.didMove(toParent: self)
        let providers = (extensionContext?.inputItems as? [NSExtensionItem] ?? []).flatMap { $0.attachments ?? [] }
        Task { await state.load(providers) }
    }

    private func finish() { extensionContext?.completeRequest(returningItems: nil) }
    private func cancel() { extensionContext?.cancelRequest(withError: CocoaError(.userCancelled)) }
}

struct SharedFile: Identifiable, Sendable {
    let id = UUID()
    var filename: String
    var data: Data
    var title: String
}

@MainActor @Observable
final class ShareState {
    var files: [SharedFile] = []
    var loading = true
    var sending = false
    var sent = false
    var error: String?
    var tags = ""

    let api: OrbitAPI = {
        let (backend, kind) = BackendFactory.make(dataDir: AppGroup.dataDirectory)
        return OrbitAPI(backend: backend, kind: kind)
    }()

    func load(_ providers: [NSItemProvider]) async {
        defer { loading = false }
        for p in providers {
            let type = [UTType.pdf, .image, .fileURL, .data].first { p.hasItemConformingToTypeIdentifier($0.identifier) } ?? .data
            if let file = await Self.read(p, type) { files.append(file) }
        }
        if files.isEmpty { error = "Nothing to capture — share a PDF, image or file." }
    }

    private static func read(_ p: NSItemProvider, _ type: UTType) async -> SharedFile? {
        let suggested = p.suggestedName
        return await withCheckedContinuation { (c: CheckedContinuation<SharedFile?, Never>) in
            _ = p.loadFileRepresentation(forTypeIdentifier: type.identifier) { url, _ in
                guard let url, let data = try? Data(contentsOf: url) else { c.resume(returning: nil); return }
                var name = suggested ?? url.deletingPathExtension().lastPathComponent
                let ext = url.pathExtension.isEmpty ? (type.preferredFilenameExtension ?? "bin") : url.pathExtension
                if !name.hasSuffix("." + ext) { name += "." + ext }
                c.resume(returning: SharedFile(filename: name, data: data, title: (name as NSString).deletingPathExtension))
            }
        }
    }

    func send() async {
        guard api.isEnrolled else { error = "Open Orbit and join your Orbit first."; return }
        sending = true
        defer { sending = false }
        let tagList = tags.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
        do {
            for f in files { _ = try await api.capture(filename: f.filename, data: f.data, title: f.title, tags: tagList) }
            sent = true
        } catch {
            self.error = (error as? OrbitError)?.message ?? error.localizedDescription
        }
    }
}

struct ShareView: View {
    @Bindable var state: ShareState
    let done: () -> Void
    let cancel: () -> Void

    var body: some View {
        NavigationStack {
            Form {
                if state.loading {
                    ProgressView("Reading items…")
                }
                Section("To paperless") {
                    ForEach($state.files) { $f in
                        VStack(alignment: .leading) {
                            TextField("Title", text: $f.title)
                            Text("\(f.filename) · \(ByteCountFormatter.string(fromByteCount: Int64(f.data.count), countStyle: .file))")
                                .font(.caption).foregroundStyle(.secondary)
                        }
                    }
                }
                Section("Tags") {
                    TextField("inbox, invoices", text: $state.tags)
                        .textInputAutocapitalization(.never)
                }
                if let e = state.error { Section { Label(e, systemImage: "exclamationmark.triangle").foregroundStyle(.orange) } }
                if state.sent { Section { Label("Sent. Paperless will OCR and file it.", systemImage: "checkmark.circle.fill").foregroundStyle(.green) } }
                if state.api.kind == .mock {
                    Section { Text("Simulated Orbit (Rust core not linked).").font(.caption).foregroundStyle(.secondary) }
                }
            }
            .navigationTitle("Capture to Orbit")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel", action: cancel) }
                ToolbarItem(placement: .confirmationAction) {
                    if state.sent {
                        Button("Done", action: done)
                    } else {
                        Button { Task { await state.send(); if state.sent { try? await Task.sleep(nanoseconds: 700_000_000); done() } } } label: {
                            if state.sending { ProgressView() } else { Text("Send") }
                        }
                        .disabled(state.files.isEmpty || state.sending)
                    }
                }
            }
        }
        .preferredColorScheme(.dark)
    }
}
