import CoreGraphics
import OrbitKit
import SwiftUI

// MARK: - Geometry shared by the photo layer, the scrim and the glass

enum AmbientGeometry {
    /// Seconds for one drift sweep (it then reverses), like the mockup's `alternate` keyframes.
    static let driftPeriod: Double = 90

    /// 0…1…0 ease-in-out drift phase.
    static func driftPhase(_ date: Date) -> Double {
        let t = date.timeIntervalSinceReferenceDate / driftPeriod
        return 0.5 - 0.5 * cos(.pi * t)
    }

    /// Where the photo is drawn: 108 % box, aspect-filled, then scale(1 → 1.07) and translate(0 → -1.5 %, -1 %).
    static func photoRect(screen: CGSize, aspect: CGFloat, phase: Double) -> CGRect {
        let box = CGSize(width: screen.width * 1.08, height: screen.height * 1.08)
        var size = box
        if box.width / box.height > aspect { size.height = box.width / aspect } else { size.width = box.height * aspect }
        let s = 1 + 0.07 * phase
        size.width *= s; size.height *= s
        let center = CGPoint(x: screen.width / 2 - 0.015 * box.width * phase * s, y: screen.height / 2 - 0.01 * box.height * phase * s)
        return CGRect(x: center.x - size.width / 2, y: center.y - size.height / 2, width: size.width, height: size.height)
    }

    /// The instrument layout's colour field: aspect-filled and scaled 1.25.
    static func fieldRect(screen: CGSize, aspect: CGFloat) -> CGRect {
        var size = screen
        if screen.width / screen.height > aspect { size.height = screen.width / aspect } else { size.width = screen.height * aspect }
        size.width *= 1.25; size.height *= 1.25
        return CGRect(x: (screen.width - size.width) / 2, y: (screen.height - size.height) / 2, width: size.width, height: size.height)
    }

    /// A screen rect expressed in the image's unit coordinates (for luminance checks).
    static func unitRect(_ r: CGRect, in imageRect: CGRect) -> CGRect {
        CGRect(x: (r.minX - imageRect.minX) / imageRect.width, y: (r.minY - imageRect.minY) / imageRect.height,
               width: r.width / imageRect.width, height: r.height / imageRect.height)
            .intersection(CGRect(x: 0, y: 0, width: 1, height: 1))
    }
}

/// The editorial scrim: a left-to-right and a bottom-to-top gradient of the photo's deep colour.
/// Strengthened per photo until the sentence reaches WCAG AA contrast.
struct ScrimSpec: Hashable {
    var color: RGB
    var left0 = 0.88, leftMid = 0.45, leftMidX = 0.38, leftEndX = 0.66
    var bottom0 = 0.70, bottomEnd = 0.42

    /// Combined opacity at a screen unit point.
    func alpha(x: Double, y: Double) -> Double {
        let aL = x < leftMidX ? left0 + (leftMid - left0) * max(0, x / leftMidX)
                              : leftMid * (1 - min(1, max(0, (x - leftMidX) / (leftEndX - leftMidX))))
        let aB = bottom0 * min(1, max(0, 1 - (1 - y) / bottomEnd))
        return 1 - (1 - aL) * (1 - aB)
    }

    /// Checks the text regions (unit screen rects) and raises the gradients where needed.
    static func adapted(palette: AmbientPalette, sample: ImageSample, photoRect: CGRect, screen: CGSize,
                        textRegions: [CGRect]) -> ScrimSpec {
        var spec = ScrimSpec(color: palette.deep)
        for _ in 0..<6 {
            var worst = 0.0
            for region in textRegions {
                // Check the region's corners and centre: the scrim is weakest top-right.
                let pts = [CGPoint(x: region.maxX, y: region.minY), CGPoint(x: region.midX, y: region.midY),
                           CGPoint(x: region.maxX, y: region.maxY), CGPoint(x: region.minX, y: region.minY)]
                for p in pts {
                    let cell = CGRect(x: p.x * screen.width - screen.width * 0.06, y: p.y * screen.height - screen.height * 0.06,
                                      width: screen.width * 0.12, height: screen.height * 0.12)
                    let unit = AmbientGeometry.unitRect(cell, in: photoRect)
                    guard !unit.isEmpty else { continue }
                    let bg = sample.brightLuminance(in: unit)
                    let need = AmbientContrast.requiredScrim(deep: palette.deep, bgLuminance: bg)
                    worst = max(worst, need - spec.alpha(x: p.x, y: p.y))
                }
            }
            guard worst > 0.01 else { break }
            spec.leftMid = min(0.72, spec.leftMid + worst * 0.7)
            spec.bottom0 = min(0.86, spec.bottom0 + worst * 0.7)
            spec.leftEndX = min(0.78, spec.leftEndX + 0.03)
            spec.bottomEnd = min(0.55, spec.bottomEnd + 0.03)
        }
        return spec
    }

    var leftGradient: LinearGradient {
        LinearGradient(stops: [.init(color: color.color.opacity(left0), location: 0),
                               .init(color: color.color.opacity(leftMid), location: leftMidX),
                               .init(color: color.color.opacity(0), location: leftEndX)],
                       startPoint: .leading, endPoint: .trailing)
    }
    var bottomGradient: LinearGradient {
        LinearGradient(stops: [.init(color: color.color.opacity(bottom0), location: 0),
                               .init(color: color.color.opacity(0), location: bottomEnd)],
                       startPoint: .bottom, endPoint: .top)
    }
}

// MARK: - Glass clock

/// Caches the last glass render so the view re-renders only when its inputs change
/// (minute, size, backdrop position, palette). Rendering happens synchronously during layout
/// so `ImageRenderer` snapshots include it.
@MainActor
final class GlassImageCache {
    struct Key: Hashable {
        var metrics: GlassClockMetrics
        var scale: CGFloat
        var origin: CGPoint
        var backdrop: ObjectIdentifier
        var rect: CGRect
        var style: GlassStyle
        var scrim: ScrimSpec?
        var screen: CGSize

        static func q(_ v: CGFloat) -> CGFloat { (v * 4).rounded() / 4 }
        static func == (a: Key, b: Key) -> Bool {
            a.metrics == b.metrics && a.scale == b.scale && a.backdrop == b.backdrop && a.style == b.style && a.scrim == b.scrim
                && q(a.origin.x) == q(b.origin.x) && q(a.origin.y) == q(b.origin.y)
                && q(a.rect.minX) == q(b.rect.minX) && q(a.rect.minY) == q(b.rect.minY) && q(a.rect.width) == q(b.rect.width)
                && a.screen == b.screen
        }
        func hash(into h: inout Hasher) { h.combine(metrics); h.combine(scale); h.combine(backdrop) }
    }

    private var key: Key?
    private var image: CGImage?
    private(set) var renders = 0

    func image(for key: Key, backdrop: GlassBackdrop) -> CGImage? {
        if key == self.key, let image { return image }
        guard let renderer = GlassRenderer.shared else { return nil }
        let img = renderer.render(metrics: key.metrics, scale: key.scale, origin: key.origin, backdrop: backdrop, style: key.style,
                                  scrim: key.scrim, screen: key.screen)
        self.key = key
        image = img
        renders += 1
        return img
    }
}

/// The time as thick, clear glass glyphs sitting on the photo. Metal when available, else a
/// layered SwiftUI approximation (previews, tests, `ORBIT_NO_METAL_GLASS=1`).
struct GlassClock: View {
    let metrics: GlassClockMetrics
    /// Top-left of the *text box* in the ambient view's coordinate space.
    let origin: CGPoint
    let backdrop: GlassBackdrop
    let style: GlassStyle
    var scrim: ScrimSpec?
    var screen: CGSize
    var accessibilityTime: String

    @Environment(\.displayScale) private var scale
    @State private var cache = GlassImageCache()

    var body: some View {
        let imageOrigin = CGPoint(x: origin.x - metrics.pad, y: origin.y - metrics.pad)
        let key = GlassImageCache.Key(metrics: metrics, scale: scale, origin: imageOrigin, backdrop: ObjectIdentifier(backdrop.image),
                                      rect: backdrop.rect, style: style, scrim: scrim, screen: screen)
        Group {
            if let img = cache.image(for: key, backdrop: backdrop) {
                Image(decorative: img, scale: scale)
                    .resizable()
            } else {
                GlassFallbackClock(metrics: metrics, origin: imageOrigin, backdrop: backdrop, style: style)
            }
        }
        .frame(width: metrics.size.width, height: metrics.size.height)
        .offset(x: imageOrigin.x, y: imageOrigin.y)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .allowsHitTesting(false)
        .accessibilityElement()
        .accessibilityLabel(accessibilityTime)
        .accessibilityAddTraits(.updatesFrequently)
    }
}

/// Non-Metal glass: the backdrop magnified inside the glyphs, an adaptive tint, a bevel gradient,
/// a rim and a soft contact shadow, all as masked SwiftUI layers.
struct GlassFallbackClock: View {
    let metrics: GlassClockMetrics
    let origin: CGPoint
    let backdrop: GlassBackdrop
    let style: GlassStyle

    private var font: Font { .system(size: metrics.fontSize, weight: .heavy, design: .rounded).monospacedDigit() }

    private func glyphs() -> some View {
        Text(metrics.text)
            .font(font)
            .tracking(GlassClockMetrics.tracking(metrics.fontSize))
            .fixedSize()
            .frame(width: metrics.size.width, height: metrics.size.height)
    }

    var body: some View {
        let fs = metrics.fontSize
        ZStack {
            glyphs().foregroundStyle(style.shadow.color.opacity(style.shadowOpacity))
                .blur(radius: fs * 0.05)
                .offset(x: fs * 0.018, y: fs * 0.035)
            Image(decorative: backdrop.image, scale: 1)
                .resizable()
                .frame(width: backdrop.rect.width, height: backdrop.rect.height)
                .offset(x: backdrop.rect.minX - origin.x, y: backdrop.rect.minY - origin.y)
                .frame(width: metrics.size.width, height: metrics.size.height, alignment: .topLeading)
                .scaleEffect(1.06)
                .brightness(0.04)
                .saturation(1.15)
                .mask(glyphs())
            glyphs().foregroundStyle(style.tint.color.opacity(style.tintAmount))
            glyphs().foregroundStyle(LinearGradient(colors: [.white.opacity(0.42), .white.opacity(0.04), .black.opacity(0.28)],
                                                    startPoint: .topLeading, endPoint: .bottomTrailing))
                .blendMode(.overlay)
            // Rim: the glyphs minus a slightly blurred, offset copy → a bright top-left edge.
            glyphs().foregroundStyle(.white.opacity(0.55))
                .mask {
                    ZStack {
                        glyphs().foregroundStyle(.white)
                        glyphs().foregroundStyle(.black).blur(radius: fs * 0.012).offset(x: fs * 0.012, y: fs * 0.016)
                    }
                    .compositingGroup()
                    .luminanceToAlpha()
                }
        }
        .compositingGroup()
    }
}
