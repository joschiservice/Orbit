import OrbitKit
import SwiftUI
import UniformTypeIdentifiers
#if canImport(VisionKit) && os(iOS)
import VisionKit
import PDFKit
#endif

/// Capture to paperless: drop zone (Mac), document picker, camera scan (iOS).
public struct CaptureView: View {
    @Environment(AppModel.self) private var model
    @State private var tags = ""
    @State private var importing = false
    @State private var targeted = false
    @State private var scanning = false

    public init() {}

    private var tagList: [String] {
        tags.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
    }

    public var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: 18) {
                    dropZone
                    HStack(spacing: 12) {
                        Button { importing = true } label: {
                            Label("Choose Files…", systemImage: "folder").frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.bordered).controlSize(.large)
                        #if os(iOS)
                        if DocumentScanner.isSupported {
                            Button { scanning = true } label: {
                                Label("Scan Document", systemImage: "doc.viewfinder").frame(maxWidth: .infinity)
                            }
                            .buttonStyle(.borderedProminent).controlSize(.large)
                        }
                        #endif
                    }
                    Card {
                        VStack(alignment: .leading, spacing: 6) {
                            Text("Tags").font(.headline)
                            TextField("inbox, invoices", text: $tags).textFieldStyle(.roundedBorder)
                            Text("Optional, comma separated. Applied to everything you capture here.").font(.caption).foregroundStyle(.secondary)
                        }
                    }
                    if let g = model.glance(for: "paperless") { GlanceCard(g) }
                }
                .padding()
                .frame(maxWidth: 640)
                .frame(maxWidth: .infinity)
            }
            .orbitBackground()
            .navigationTitle("Capture")
            .fileImporter(isPresented: $importing, allowedContentTypes: [.pdf, .image, .plainText, .data], allowsMultipleSelection: true) { r in
                if case .success(let urls) = r { for u in urls { CaptureSupport.capture(fileURL: u, model: model, tags: tagList) } }
            }
            #if os(iOS)
            .fullScreenCover(isPresented: $scanning) {
                DocumentScanner { data in
                    scanning = false
                    if let data {
                        let name = "Scan \(Date().formatted(.iso8601.year().month().day().dateSeparator(.dash).time(includingFractionalSeconds: false).timeSeparator(.omitted))).pdf"
                        model.capture(filename: name, data: data, title: nil, tags: tagList)
                    }
                }
                .ignoresSafeArea()
            }
            #endif
        }
    }

    private var dropZone: some View {
        VStack(spacing: 12) {
            Image(systemName: targeted ? "tray.and.arrow.down.fill" : "tray.and.arrow.down")
                .font(.system(size: 44))
                .foregroundStyle(targeted ? OrbitTheme.accent : .secondary)
                .symbolEffect(.bounce, value: targeted)
            Text("Drop PDFs, images or files here").font(.headline)
            Text("They go straight to paperless on \(model.service("paperless")?.node ?? "your anchor") for OCR and filing.")
                .font(.callout).foregroundStyle(.secondary).multilineTextAlignment(.center)
        }
        .frame(maxWidth: .infinity, minHeight: 200)
        .padding()
        .background(RoundedRectangle(cornerRadius: 18).fill(targeted ? OrbitTheme.accent.opacity(0.12) : Color.white.opacity(0.03)))
        .overlay(RoundedRectangle(cornerRadius: 18).strokeBorder(style: StrokeStyle(lineWidth: 2, dash: [8, 6]))
            .foregroundStyle(targeted ? OrbitTheme.accent : Color.secondary.opacity(0.4)))
        .dropDestination(for: URL.self) { urls, _ in
            for u in urls { CaptureSupport.capture(fileURL: u, model: model, tags: tagList) }
            return !urls.isEmpty
        } isTargeted: { targeted = $0 }
        .accessibilityElement(children: .combine)
        .accessibilityHint("Use Choose Files to pick documents")
    }
}

#if os(iOS)
/// VisionKit document camera → single PDF.
struct DocumentScanner: UIViewControllerRepresentable {
    static var isSupported: Bool { VNDocumentCameraViewController.isSupported }
    let completion: (Data?) -> Void

    func makeCoordinator() -> Coordinator { Coordinator(completion: completion) }

    func makeUIViewController(context: Context) -> VNDocumentCameraViewController {
        let vc = VNDocumentCameraViewController()
        vc.delegate = context.coordinator
        return vc
    }
    func updateUIViewController(_ vc: VNDocumentCameraViewController, context: Context) {}

    final class Coordinator: NSObject, VNDocumentCameraViewControllerDelegate {
        let completion: (Data?) -> Void
        init(completion: @escaping (Data?) -> Void) { self.completion = completion }

        func documentCameraViewController(_ controller: VNDocumentCameraViewController, didFinishWith scan: VNDocumentCameraScan) {
            let pdf = PDFDocument()
            for i in 0..<scan.pageCount {
                if let page = PDFPage(image: scan.imageOfPage(at: i)) { pdf.insert(page, at: pdf.pageCount) }
            }
            completion(pdf.dataRepresentation())
        }
        func documentCameraViewControllerDidCancel(_ controller: VNDocumentCameraViewController) { completion(nil) }
        func documentCameraViewController(_ controller: VNDocumentCameraViewController, didFailWithError error: Error) {
            completion(nil)
        }
    }
}
#endif
