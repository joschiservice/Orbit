import CoreImage
import OrbitKit
import SwiftUI
#if os(iOS)
import VisionKit
#endif

/// Settings / Devices: enrollment, devices with revoke, conflicts, history, notifications, backend.
public struct SettingsView: View {
    @Environment(AppModel.self) private var model
    @State private var history: [ChangeInfo] = []
    @State private var revoke: (id: String, device: Device)?
    @State private var invite: EnrollToken?
    @State private var syncing = false
    public init() {}

    public var body: some View {
        @Bindable var model = model
        NavigationStack {
            Form {
                #if os(iOS)
                Section {
                    NavigationLink {
                        AppsView()
                    } label: {
                        LabeledContent {
                            Text([AppID.llm, .mail].filter { model.isInstalled($0) }.map(\.title).joined(separator: ", ").nilIfEmpty ?? "None installed")
                        } label: {
                            Label("Apps", systemImage: Screen.apps.symbol)
                        }
                    }
                }
                #endif
                Section("This device") {
                    LabeledContent("Name", value: model.config.devices[model.api.deviceID]?.name ?? "—")
                    LabeledContent("Device ID") {
                        Text(model.api.deviceID).font(.caption.monospaced()).textSelection(.enabled).lineLimit(1).truncationMode(.middle)
                    }
                    LabeledContent("Enrollment", value: model.isEnrolled ? "Enrolled" : "Not enrolled")
                    LabeledContent("Backend") {
                        Label(model.backendKind.label, systemImage: model.backendKind == .mock ? "theatermasks" : "bolt.horizontal")
                            .foregroundStyle(model.backendKind == .mock ? .orange : .green)
                    }
                    if !BackendFactory.coreAvailable {
                        Text("OrbitCore.xcframework isn't linked in this build, so a simulated Orbit is shown.")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                    Toggle("Notifications", isOn: $model.notificationsEnabled)
                }

                if !model.isEnrolled {
                    Section("Join your Orbit") { EnrollmentForm() }
                }

                AmbientSettingsSection()

                if !model.conflicts.isEmpty {
                    Section {
                        ForEach(model.conflicts) { ConflictRow(conflict: $0) }
                    } header: {
                        Label("Config conflicts", systemImage: "exclamationmark.arrow.triangle.2.circlepath").foregroundStyle(.orange)
                    } footer: {
                        Text("Two devices changed the same setting while apart. Orbit picked one; confirm it or choose the other.")
                    }
                }

                Section("Nodes") {
                    ForEach(model.config.nodes, id: \.id) { entry in
                        deviceRow(entry.id, entry.device)
                    }
                }
                Section {
                    ForEach(model.config.devices.filter { $0.value.kind == .client }.sorted { $0.value.name < $1.value.name }, id: \.key) { id, d in
                        deviceRow(id, d)
                    }
                    Button { createInvite() } label: { Label("Invite a Device…", systemImage: "person.badge.plus") }
                } header: { Text("Client devices") }

                Section {
                    LabeledContent("Quick tier", value: model.config.models.quick.model)
                    LabeledContent("Work tier", value: model.config.models.work.model)
                    LabeledContent("Unload work tier after", value: Trigger.duration(model.config.models.workIdleUnloadSecs) + " idle")
                } header: {
                    Text("Models")
                } footer: {
                    Button("Change models in Apps → Local AI") {
                        model.selectedApp = .llm
                        model.screen = .apps
                    }
                    .font(.caption)
                }

                Section("Grants") {
                    if model.config.grants.isEmpty { Text("No standing grants.").foregroundStyle(.secondary) }
                    ForEach(model.config.grants.values.sorted { $0.createdMs > $1.createdMs }) { g in
                        HStack {
                            Text(g.intent).font(.callout.monospaced())
                            if !g.taskID.isEmpty { Text("task \(g.taskID)").font(.caption).foregroundStyle(.secondary) }
                            Spacer()
                            PermissionBadge(g.permission)
                            Button(role: .destructive) {
                                model.perform("Grant removed") {
                                    try await model.api.editConfig(ConfigEdit(ops: [.delete(path: ["grants", g.id])], message: "remove grant \(g.intent)"))
                                    model.config = try await model.api.config()
                                }
                            } label: { Image(systemName: "minus.circle") }
                            .buttonStyle(.borderless)
                            .accessibilityLabel("Remove grant")
                        }
                    }
                }

                Section {
                    ForEach(history) { h in
                        VStack(alignment: .leading, spacing: 2) {
                            Text(h.message).font(.callout)
                            Text("\(h.authorName) · \(Fmt.relative(h.tsMs)) · \(String(h.hash.prefix(8)))")
                                .font(.caption.monospaced()).foregroundStyle(.secondary)
                        }
                    }
                } header: {
                    HStack {
                        Text("Config history")
                        Spacer()
                        Button { sync() } label: {
                            if syncing { ProgressView().controlSize(.mini) } else { Label("Sync", systemImage: "arrow.triangle.2.circlepath") }
                        }
                        .buttonStyle(.borderless)
                        .font(.caption)
                    }
                }
            }
            .formStyle(.grouped)
            .navigationTitle("Settings")
            .task(id: model.config.devices.count) { history = (try? await model.api.history(limit: 30)) ?? history }
            .task { model.conflicts = (try? await model.api.conflicts()) ?? model.conflicts }
            .confirmationDialog("Revoke \(revoke?.device.name ?? "")?", isPresented: Binding(get: { revoke != nil }, set: { if !$0 { revoke = nil } }),
                                titleVisibility: .visible) {
                Button("Revoke Device", role: .destructive) {
                    if let r = revoke {
                        model.perform("Revoked \(r.device.name)") {
                            try await model.api.revoke(deviceID: r.id)
                            model.config = try await model.api.config()
                        }
                    }
                }
            } message: {
                Text("It can no longer connect or sign config changes. This can't be undone; re-enroll it with a new token.")
            }
            .sheet(item: Binding(get: { invite.map { InviteBox(token: $0) } }, set: { invite = $0?.token })) { box in
                InviteSheet(token: box.token)
            }
        }
    }

    private func deviceRow(_ id: String, _ d: Device) -> some View {
        HStack {
            Image(systemName: d.kind == .node ? (d.os.contains("mac") ? "desktopcomputer" : "server.rack") : (d.os.contains("ios") ? "iphone" : "laptopcomputer"))
                .foregroundStyle(d.revoked ? Color.secondary : OrbitTheme.accent)
                .frame(width: 24)
            VStack(alignment: .leading, spacing: 2) {
                HStack {
                    Text(d.name).strikethrough(d.revoked)
                    if d.anchor { Text("anchor").font(.caption2.bold()).foregroundStyle(.purple) }
                    if id == model.api.deviceID { Text("this device").font(.caption2.bold()).foregroundStyle(.green) }
                    if !d.pushToken.isEmpty { Image(systemName: "bell.badge").font(.caption).foregroundStyle(.secondary).accessibilityLabel("Push enabled") }
                }
                Text("\(d.os.isEmpty ? d.kind.rawValue : d.os) · \(String(id.prefix(10)))…").font(.caption.monospaced()).foregroundStyle(.secondary)
            }
            Spacer()
            if d.revoked {
                Text("revoked").font(.caption).foregroundStyle(.red)
            } else if id != model.api.deviceID {
                Button("Revoke", role: .destructive) { revoke = (id, d) }
                    .buttonStyle(.borderless)
            }
        }
        .accessibilityElement(children: .combine)
    }

    private func createInvite() {
        model.perform {
            invite = try await model.api.createEnrollToken(name: "New device", kind: .client)
        }
    }

    private func sync() {
        syncing = true
        model.perform {
            defer { syncing = false }
            let r = try await model.api.sync()
            model.show("Synced: pulled \(r.pulled), pushed \(r.pushed)")
            history = try await model.api.history(limit: 30)
        }
    }
}

private struct InviteBox: Identifiable {
    let token: EnrollToken
    var id: String { token.token }
}

private struct InviteSheet: View {
    let token: EnrollToken
    @Environment(\.dismiss) private var dismiss
    var body: some View {
        NavigationStack {
            VStack(spacing: 16) {
                if let img = QRCode.image(token.token) {
                    img.interpolation(.none).resizable().scaledToFit().frame(width: 220, height: 220)
                        .padding().background(.white, in: RoundedRectangle(cornerRadius: 12))
                        .accessibilityLabel("QR code for the join token")
                }
                Text(token.token).font(.callout.monospaced()).textSelection(.enabled).multilineTextAlignment(.center)
                Text("Expires \(Fmt.relative(token.expiresMs)). Scan it in Orbit on the new device, or paste it under Settings → Join.")
                    .font(.caption).foregroundStyle(.secondary).multilineTextAlignment(.center)
            }
            .padding()
            .navigationTitle("Invite")
            .toolbar { ToolbarItem(placement: .confirmationAction) { Button("Done") { dismiss() } } }
        }
        #if os(macOS)
        .frame(minWidth: 380, minHeight: 440)
        #endif
    }
}

/// Paste or scan a join token → `join`.
public struct EnrollmentForm: View {
    @Environment(AppModel.self) private var model
    @State private var token = ""
    @State private var name = EnrollmentForm.defaultName
    @State private var joining = false
    @State private var error: String?
    @State private var scanning = false

    public init() {}

    public static var defaultName: String {
        #if os(macOS)
        return Host.current().localizedName ?? "Mac"
        #else
        return UIDevice.current.name
        #endif
    }

    public var body: some View {
        TextField("Device name", text: $name)
        TextField("Join token", text: $token, axis: .vertical)
            .font(.body.monospaced())
            .lineLimit(1...3)
            .autocorrectionDisabled()
            #if os(iOS)
            .textInputAutocapitalization(.never)
            #endif
        HStack {
            Button {
                join()
            } label: {
                if joining { ProgressView().controlSize(.small) } else { Text("Join") }
            }
            .buttonStyle(.borderedProminent)
            .disabled(token.isEmpty || name.isEmpty || joining)
            #if os(iOS)
            if DataScannerViewController.isSupported {
                Button { scanning = true } label: { Label("Scan QR", systemImage: "qrcode.viewfinder") }
                    .buttonStyle(.bordered)
            }
            #endif
        }
        if let error { Text(error).foregroundStyle(.red).font(.caption) }
        Text("Create a token on your owner device with `orbit enroll --client`, or Settings → Invite a Device.")
            .font(.caption).foregroundStyle(.secondary)
            #if os(iOS)
            .sheet(isPresented: $scanning) {
                QRScanner { code in
                    token = code
                    scanning = false
                }
                .ignoresSafeArea()
            }
            #endif
    }

    private func join() {
        joining = true
        error = nil
        Task {
            defer { joining = false }
            do {
                try await model.join(token: token.trimmingCharacters(in: .whitespacesAndNewlines), name: name)
                model.show("Welcome to your Orbit")
            } catch {
                self.error = (error as? OrbitError)?.message ?? error.localizedDescription
            }
        }
    }
}

struct ConflictRow: View {
    @Environment(AppModel.self) private var model
    let conflict: Conflict

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(conflict.path.joined(separator: " › ")).font(.callout.monospaced().weight(.medium))
            ForEach(Array(conflict.candidates.enumerated()), id: \.offset) { _, c in
                HStack {
                    Image(systemName: c.value == conflict.winner ? "checkmark.circle.fill" : "circle")
                        .foregroundStyle(c.value == conflict.winner ? .green : .secondary)
                    VStack(alignment: .leading) {
                        Text(c.value.displayString).font(.body.monospaced())
                        Text("by \(c.author)\(c.value == conflict.winner ? " · in effect" : "")").font(.caption).foregroundStyle(.secondary)
                    }
                    Spacer()
                    Button(c.value == conflict.winner ? "Keep" : "Use This") { model.resolve(conflict, with: c.value) }
                        .buttonStyle(.bordered)
                }
                .accessibilityElement(children: .combine)
                .accessibilityAction(named: "Choose") { model.resolve(conflict, with: c.value) }
            }
        }
        .padding(.vertical, 4)
    }
}

#if os(iOS)
/// QR scanner for join tokens (VisionKit live text / barcode scanner).
struct QRScanner: UIViewControllerRepresentable {
    let onCode: (String) -> Void
    func makeCoordinator() -> Coordinator { Coordinator(onCode: onCode) }
    func makeUIViewController(context: Context) -> DataScannerViewController {
        let vc = DataScannerViewController(recognizedDataTypes: [.barcode(symbologies: [.qr])], qualityLevel: .balanced,
                                           isHighlightingEnabled: true)
        vc.delegate = context.coordinator
        try? vc.startScanning()
        return vc
    }
    func updateUIViewController(_ vc: DataScannerViewController, context: Context) {}

    final class Coordinator: NSObject, DataScannerViewControllerDelegate {
        let onCode: (String) -> Void
        var done = false
        init(onCode: @escaping (String) -> Void) { self.onCode = onCode }
        func dataScanner(_ scanner: DataScannerViewController, didAdd items: [RecognizedItem], allItems: [RecognizedItem]) {
            guard !done else { return }
            for item in items {
                if case .barcode(let b) = item, let s = b.payloadStringValue {
                    done = true
                    scanner.stopScanning()
                    onCode(s)
                    return
                }
            }
        }
    }
}
#endif

/// Core Image QR rendering.
enum QRCode {
    static func image(_ text: String) -> Image? {
        guard let filter = CIFilter(name: "CIQRCodeGenerator") else { return nil }
        filter.setValue(Data(text.utf8), forKey: "inputMessage")
        filter.setValue("M", forKey: "inputCorrectionLevel")
        guard let out = filter.outputImage?.transformed(by: CGAffineTransform(scaleX: 8, y: 8)),
              let cg = CIContext().createCGImage(out, from: out.extent) else { return nil }
        return Image(decorative: cg, scale: 1)
    }
}

/// Settings → Ambient mode.
struct AmbientSettingsSection: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        @Bindable var settings = model.ambient.settings
        Section {
            Picker("Layout", selection: $settings.layout) {
                ForEach(AmbientLayout.allCases) { Text($0.title).tag($0) }
            }
            Toggle("Dim at night", isOn: $settings.nightDimming)
            if settings.nightDimming {
                Picker("From", selection: $settings.nightStartHour) {
                    ForEach(0..<24, id: \.self) { Text(Self.hour($0)).tag($0) }
                }
                Picker("Until", selection: $settings.nightEndHour) {
                    ForEach(0..<24, id: \.self) { Text(Self.hour($0)).tag($0) }
                }
            }
            #if os(iOS)
            if UIDevice.current.userInterfaceIdiom == .pad {
                Toggle("Start when charging and idle", isOn: $settings.autoStartWhenCharging)
            }
            #endif
            Button { model.enterAmbient() } label: { Label("Enter Ambient Mode", systemImage: "photo.tv") }
        } header: {
            Text("Ambient mode")
        } footer: {
            Text("A calm fullscreen screen with a NASA photo, the time and one thing from your assistant at a time. Press L or swipe up to switch layouts, Esc to leave.")
        }
    }

    static func hour(_ h: Int) -> String {
        var c = DateComponents(); c.hour = h; c.minute = 0
        return Calendar.current.date(from: c)?.formatted(date: .omitted, time: .shortened) ?? "\(h):00"
    }
}
