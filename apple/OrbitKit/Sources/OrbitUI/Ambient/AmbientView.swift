import OrbitKit
import SwiftUI

/// Sizes for one screen. Everything scales with the width (like the mockup's `cqw`), so the
/// layout is identical on a 13" iPad and a 32" display; Dynamic Type is capped inside ambient mode.
struct AmbientMetrics {
    let size: CGSize
    var W: CGFloat { size.width }
    var H: CGFloat { size.height }
    var portrait: Bool { size.height > size.width * 1.05 }
    /// Width used for type: on portrait screens, type is sized as for a landscape screen of the same height.
    var typeW: CGFloat { portrait ? min(W * 1.55, H) : W }

    var meta: CGFloat { max(10, typeW * 0.0112) }
    var sentence: CGFloat { max(17, typeW * 0.03) }
    var action: CGFloat { max(12, typeW * 0.0142) }
    var margin: CGFloat { portrait ? W * 0.07 : W * 0.06 }
}

/// Small, tracked, uppercase rounded text at reduced opacity (replaces the mockup's monospace).
struct MetaText: View {
    let text: String
    let size: CGFloat
    var color: Color = RGB.paper.color
    var opacity: Double = 0.66
    var body: some View {
        Text(text.uppercased())
            .font(.system(size: size, weight: .semibold, design: .rounded))
            .monospacedDigit()
            .tracking(size * 0.14)
            .foregroundStyle(color.opacity(opacity))
            .lineLimit(1)
    }
}

enum AmbientFormat {
    static let uses12h: Bool = (DateFormatter.dateFormat(fromTemplate: "j", options: 0, locale: .current) ?? "").contains("a")
    static func time(_ date: Date) -> String {
        let f = DateFormatter()
        f.dateFormat = uses12h ? "h:mm" : "HH:mm"
        return f.string(from: date)
    }
    static func spokenTime(_ date: Date) -> String {
        date.formatted(date: .omitted, time: .shortened)
    }
    static func date(_ date: Date) -> String {
        let f = DateFormatter()
        f.setLocalizedDateFormatFromTemplate("EEEdMMM")
        return f.string(from: date).replacingOccurrences(of: ",", with: "")
    }
    static func rowTime(_ item: AmbientItem) -> String {
        if item.kind == .approval { return "now" }
        guard item.tsMs > 0 else { return "" }
        return time(Date(timeIntervalSince1970: Double(item.tsMs) / 1000))
    }
    /// The kicker without a trailing " · HH:mm" that the time column already shows.
    static func rowContext(_ item: AmbientItem) -> String {
        let t = rowTime(item)
        if !t.isEmpty, item.kicker.hasSuffix(" · \(t)") { return String(item.kicker.dropLast(t.count + 3)) }
        return item.kicker
    }
}

/// Fullscreen ambient mode: a calm photo, the time in glass, one assistant item at a time.
public struct AmbientView: View {
    @Environment(AppModel.self) private var app
    @Environment(\.accessibilityReduceMotion) private var systemReduceMotion
    @Environment(\.displayScale) private var displayScale
    @FocusState private var focused: Bool

    /// Fixed clock for snapshots (nil = live).
    var fixedDate: Date?
    var forceReduceMotion = false

    public init() {}
    init(fixedDate: Date?, reduceMotion: Bool = false) {
        self.fixedDate = fixedDate
        self.forceReduceMotion = reduceMotion
    }

    private var model: AmbientModel { app.ambient }
    private var reduceMotion: Bool { systemReduceMotion || forceReduceMotion }

    public var body: some View {
        GeometryReader { geo in
            let size = geo.size
            ZStack {
                if size.width > 10 && size.height > 10 {
                    stage(size)
                }
            }
            .frame(width: size.width, height: size.height)
            .onAppear { model.start(maxDim: Int(max(size.width, size.height) * displayScale)) }
        }
        .ignoresSafeArea()
        .background(Color.black)
        .fontDesign(.rounded)
        .dynamicTypeSize(.xSmall ... .xLarge)
        .environment(\.colorScheme, .dark)
        .preferredColorScheme(.dark)
        .persistentSystemOverlays(.hidden)
        #if os(iOS)
        .statusBarHidden(true)
        #endif
        .focusable()
        .focusEffectDisabled()
        .focused($focused)
        .onAppear { focused = true }
        .onDisappear { model.stop() }
        .onKeyPress(.escape) { model.exit(); return .handled }
        .onKeyPress(.leftArrow) { model.previous(); return .handled }
        .onKeyPress(.rightArrow) { model.next(); return .handled }
        .onKeyPress(.space) { model.revealControls(); return .handled }
        .onKeyPress(characters: CharacterSet(charactersIn: "lL")) { _ in model.toggleLayout(); return .handled }
        .accessibilityAction(.escape) { model.exit() }
        .accessibilityAction(named: "Switch layout") { model.toggleLayout() }
        .accessibilityAction(named: "Next item") { model.next() }
        .accessibilityAction(named: "Exit ambient mode") { model.exit() }
    }

    @ViewBuilder
    private func stage(_ size: CGSize) -> some View {
        let layout = model.settings.layout
        let drift = layout == .editorial && !reduceMotion && fixedDate == nil
        TimelineView(.periodic(from: .now, by: drift ? 1.0 / 3.0 : 30)) { ctx in
            let now = fixedDate ?? ctx.date
            let night = model.isNight(now)
            ZStack {
                if let photo = model.photo {
                    Group {
                        switch layout {
                        case .editorial:
                            EditorialStage(model: model, photo: photo, size: size, now: now, drift: drift, night: night, reduceMotion: reduceMotion)
                        case .instrument:
                            InstrumentStage(model: model, app: app, photo: photo, size: size, now: now, night: night,
                                            reduceMotion: reduceMotion || fixedDate != nil)
                        }
                    }
                    .id(layout)
                    .transition(.opacity)
                    CreditLabel(photo: photo, metrics: AmbientMetrics(size: size))
                } else {
                    Color.black
                }
                if night {
                    Color.black.opacity(0.62).allowsHitTesting(false)
                }
                AmbientControls(model: model, metrics: AmbientMetrics(size: size))
                    .opacity(model.controlsVisible ? 1 : 0)
                    .allowsHitTesting(model.controlsVisible)
                if let url = model.webURL {
                    AmbientWebPanel(url: url, metrics: AmbientMetrics(size: size)) {
                        withAnimation(.easeInOut(duration: 0.35)) { model.webURL = nil }
                        model.revealControls()
                    }
                    .transition(.opacity.combined(with: .scale(scale: 0.98)))
                }
            }
        }
        .contentShape(Rectangle())
        .onTapGesture {
            withAnimation(.easeInOut(duration: 0.35)) {
                if model.controlsVisible { model.controlsVisible = false } else { model.revealControls() }
            }
        }
        .gesture(DragGesture(minimumDistance: 40).onChanged { _ in model.interacting = true }.onEnded { v in
            model.interacting = false
            let dx = v.translation.width, dy = v.translation.height
            if abs(dy) > abs(dx) * 1.4 { model.toggleLayout() } else if dx < 0 { model.next() } else { model.previous() }
        })
        .animation(.easeInOut(duration: 2.4), value: model.photo?.id)
    }
}

// MARK: - Photo credit (vertical, right edge)

struct CreditLabel: View {
    let photo: AmbientPhoto
    let metrics: AmbientMetrics
    var body: some View {
        let text = photo.meta.title.isEmpty ? photo.meta.credit : "\(photo.meta.title)  —  \(photo.meta.credit)"
        MetaText(text: text, size: max(8.5, metrics.typeW * 0.0088), opacity: 0.5)
            .fixedSize()
            .rotationEffect(.degrees(-90))
            .frame(width: 1, height: 1)
            .position(x: metrics.W - (metrics.portrait ? metrics.W * 0.035 : metrics.W * 0.024), y: metrics.H / 2)
            .allowsHitTesting(false)
            .accessibilityLabel("Photo: \(text)")
    }
}

// MARK: - Controls (revealed by a tap for 5 s)

struct AmbientControls: View {
    @Bindable var model: AmbientModel
    let metrics: AmbientMetrics

    var body: some View {
        let s = max(13, metrics.typeW * 0.0105)
        HStack(spacing: 10) {
            HStack(spacing: 2) {
                ForEach(AmbientLayout.allCases) { l in
                    Button {
                        withAnimation(.easeInOut(duration: 0.9)) { model.settings.layout = l }
                        model.revealControls()
                    } label: {
                        Text(l.title)
                            .font(.system(size: s, weight: .semibold, design: .rounded))
                            .padding(.horizontal, s * 0.95).padding(.vertical, s * 0.5)
                            .background(model.settings.layout == l ? Color.white.opacity(0.18) : .clear, in: Capsule())
                    }
                    .buttonStyle(.plain)
                }
            }
            .padding(3)
            .background(.ultraThinMaterial, in: Capsule())
            Button { model.exit() } label: {
                Label("Exit", systemImage: "xmark")
                    .font(.system(size: s, weight: .semibold, design: .rounded))
                    .padding(.horizontal, s * 0.95).padding(.vertical, s * 0.5 + 3)
                    .background(.ultraThinMaterial, in: Capsule())
            }
            .buttonStyle(.plain)
            .keyboardShortcut(.cancelAction)
        }
        .foregroundStyle(RGB.paper.color)
        .padding(.top, metrics.H * 0.05)
        .padding(.trailing, metrics.W * 0.05)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topTrailing)
        .environment(\.colorScheme, .dark)
    }
}

// MARK: - In-app web surface for `open_url`

struct AmbientWebPanel: View {
    let url: URL
    let metrics: AmbientMetrics
    let close: () -> Void
    var body: some View {
        ZStack {
            Color.black.opacity(0.55).onTapGesture(perform: close)
            VStack(spacing: 0) {
                HStack {
                    Spacer()
                    Button(action: close) {
                        Label("Close", systemImage: "xmark.circle.fill").labelStyle(.iconOnly).font(.title2)
                    }
                    .buttonStyle(.plain)
                    .keyboardShortcut(.cancelAction)
                    .padding(10)
                }
                .background(.ultraThinMaterial)
                WebUIView(url: url)
            }
            .frame(width: metrics.W * (metrics.portrait ? 0.94 : 0.78), height: metrics.H * 0.82)
            .clipShape(RoundedRectangle(cornerRadius: 18, style: .continuous))
            .shadow(color: .black.opacity(0.5), radius: 30)
        }
    }
}
