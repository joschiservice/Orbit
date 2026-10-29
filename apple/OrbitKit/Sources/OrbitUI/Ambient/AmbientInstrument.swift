import CoreGraphics
import OrbitKit
import SwiftUI

/// Instrument: the photo blurred into a grainy colour field, a hairline orbit diagram on the
/// left (rings for nodes, slowly moving service dots, the time in the centre, a leader line from
/// the item's service to its label) and today's timetable on the right.
struct InstrumentStage: View {
    let model: AmbientModel
    let app: AppModel
    let photo: AmbientPhoto
    let size: CGSize
    let now: Date
    let night: Bool
    let reduceMotion: Bool

    private var m: AmbientMetrics { AmbientMetrics(size: size) }

    /// The dial's square box (points).
    private var dial: CGRect {
        if m.portrait {
            let d = m.W * 0.94
            return CGRect(x: (m.W - d) / 2, y: m.H * 0.04, width: d, height: d)
        }
        let d = min(m.W * (m.W / m.H < 1.5 ? 0.56 : 0.52), m.H * 1.02)
        return CGRect(x: m.W * 0.03, y: (m.H - d) / 2, width: d, height: d)
    }

    var body: some View {
        let palette = model.palette
        let fieldRect = AmbientGeometry.fieldRect(screen: size, aspect: photo.aspect)
        let shift = model.shift
        let clock = GlassClockMetrics(text: AmbientFormat.time(now), fontSize: dial.width * 0.122)
        let u = dial.width / 100
        let clockCenter = CGPoint(x: dial.minX + 50 * u + shift.width, y: dial.minY + 48.6 * u + shift.height)
        let clockOrigin = CGPoint(x: clockCenter.x - clock.textSize.width / 2, y: clockCenter.y - clock.textSize.height / 2)
        let clockUnit = AmbientGeometry.unitRect(CGRect(origin: clockOrigin, size: clock.textSize), in: fieldRect)
        let style = GlassStyle.adaptive(palette: palette, backdropLuminance: photo.fieldSample.mean(in: clockUnit).luminance)
        let darken = panelDarkening(fieldRect: fieldRect, palette: palette)

        ZStack(alignment: .topLeading) {
            ZStack {
                Image(decorative: photo.field, scale: 1)
                    .resizable()
                    .frame(width: fieldRect.width, height: fieldRect.height)
                    .offset(x: fieldRect.minX, y: fieldRect.minY)
                    .frame(width: size.width, height: size.height, alignment: .topLeading)
                Grain.layer.opacity(0.16).blendMode(.overlay)
                palette.deep.color.opacity(darken)
            }
            .id(photo.id)
            .transition(.opacity)
            .allowsHitTesting(false)
            .accessibilityHidden(true)

            OrbitDial(model: model, app: app, dial: dial, palette: palette, reduceMotion: reduceMotion, metrics: m)
                .offset(shift)

            GlassClock(metrics: clock, origin: clockOrigin, backdrop: GlassBackdrop(image: photo.field, rect: fieldRect),
                       style: style, screen: size, accessibilityTime: AmbientFormat.spokenTime(now))
                .id(photo.id)
                .transition(.opacity)

            MetaText(text: AmbientFormat.date(now), size: max(9.5, dial.width * 0.02))
                .fixedSize()
                .position(x: dial.minX + 50 * u, y: clockOrigin.y + clock.textSize.height - shift.height + dial.width * 0.05)
                .offset(shift)

            TimetablePanel(model: model, metrics: m, palette: palette, night: night)
                .frame(width: panelRect.width, height: panelRect.height, alignment: .topLeading)
                .offset(x: panelRect.minX, y: panelRect.minY)
                .offset(shift)
        }
        .frame(width: size.width, height: size.height)
        .clipped()
    }

    private var panelRect: CGRect {
        if m.portrait {
            let top = dial.maxY + m.H * 0.01
            return CGRect(x: m.W * 0.08, y: top, width: m.W * 0.84, height: m.H * 0.95 - top)
        }
        return CGRect(x: m.W * 0.58, y: m.H * 0.13, width: m.W * 0.35, height: m.H * 0.75)
    }

    /// Extra deep-colour wash so the timetable stays at WCAG AA on bright fields.
    private func panelDarkening(fieldRect: CGRect, palette: AmbientPalette) -> Double {
        let unit = AmbientGeometry.unitRect(panelRect, in: fieldRect)
        guard !unit.isEmpty else { return 0 }
        let bg = photo.fieldSample.brightLuminance(in: unit)
        return min(0.6, AmbientContrast.requiredScrim(deep: palette.deep, bgLuminance: bg) * 1.1)
    }
}

/// Film grain for the colour field (generated once).
enum Grain {
    static let image: CGImage? = {
        let n = 192
        var rng = SystemRandomNumberGenerator()
        var bytes = [UInt8](repeating: 0, count: n * n)
        for i in bytes.indices {
            // Sum of uniforms ≈ gaussian, centred on mid grey.
            let v = (Int(UInt8.random(in: 0...255, using: &rng)) + Int(UInt8.random(in: 0...255, using: &rng))) / 2
            bytes[i] = UInt8(v)
        }
        guard let provider = CGDataProvider(data: Data(bytes) as CFData) else { return nil }
        return CGImage(width: n, height: n, bitsPerComponent: 8, bitsPerPixel: 8, bytesPerRow: n, space: CGColorSpaceCreateDeviceGray(),
                       bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.none.rawValue), provider: provider, decode: nil,
                       shouldInterpolate: false, intent: .defaultIntent)
    }()

    @ViewBuilder static var layer: some View {
        if let image {
            Image(decorative: image, scale: 2).resizable(resizingMode: .tile)
        }
    }
}

// MARK: - Orbit diagram

struct OrbitDial: View {
    let model: AmbientModel
    let app: AppModel
    let dial: CGRect
    let palette: AmbientPalette
    let reduceMotion: Bool
    let metrics: AmbientMetrics

    struct Ring {
        var name: String
        var rx: Double, ry: Double
        var speed: Double
        var dim: Bool
        var services: [(name: String, state: RunState)]
    }

    static let tilt = -14.0 * .pi / 180

    /// Rings: the anchor outermost, other nodes inside, a dashed outer ring for this device.
    private var rings: [Ring] {
        let status = model.status
        var nodeNames = status.nodes.map(\.name)
        if nodeNames.isEmpty { nodeNames = app.nodes.map(\.name) }
        if let anchor = app.anchorName, let i = nodeNames.firstIndex(of: anchor) { nodeNames.insert(nodeNames.remove(at: i), at: 0) }
        let radii: [(Double, Double, Double)] = [(41, 15.5, 0.045), (27, 10.2, 0.07), (34, 12.8, 0.055)]
        var out: [Ring] = []
        for (i, name) in nodeNames.prefix(3).enumerated() {
            let online = status.nodes.first { $0.name == name }?.online ?? app.node(name)?.online ?? true
            var svcs = app.services(on: name).map { (name: $0.name, state: $0.state) }
            if svcs.isEmpty { svcs = [(name: name, state: online ? .running : .stopped)] }
            out.append(Ring(name: name, rx: radii[i].0, ry: radii[i].1, speed: radii[i].2, dim: !online, services: svcs))
        }
        #if os(macOS)
        let me = "this mac"
        #else
        let me = "this device"
        #endif
        out.append(Ring(name: me, rx: 49, ry: 19, speed: 0.02, dim: true, services: [(name: "", state: .running)]))
        return out
    }

    static func point(_ rx: Double, _ ry: Double, _ th: Double) -> CGPoint {
        let c = cos(tilt), s = sin(tilt)
        return CGPoint(x: 50 + rx * cos(th) * c - ry * sin(th) * s, y: 50 + rx * cos(th) * s + ry * sin(th) * c)
    }

    /// Ring + dot index the current item belongs to.
    private func target(_ rings: [Ring]) -> (ring: Int, dot: Int)? {
        guard let item = model.currentItem, item.kind != .fact else { return nil }
        if let svc = item.source.service {
            for (ri, r) in rings.enumerated() { if let di = r.services.firstIndex(where: { $0.name == svc }) { return (ri, di) } }
        }
        let node = item.source.node ?? app.anchorName
        if let node, let ri = rings.firstIndex(where: { $0.name == node }) { return (ri, 0) }
        return rings.isEmpty ? nil : (0, 0)
    }

    static func angle(ring ri: Int, dot di: Int, of count: Int, speed: Double, t: Double) -> Double {
        4.2 + Double(ri) * 1.7 + Double(di) * 2 * .pi / Double(max(1, count)) + t * speed
    }

    /// Rightmost point of a tilted ellipse (where its label goes).
    static func rightmost(_ rx: Double, _ ry: Double) -> CGPoint {
        point(rx, ry, atan(-ry * sin(tilt) / (rx * cos(tilt))))
    }

    static func time(_ date: Date, reduceMotion: Bool) -> Double {
        reduceMotion ? 0 : date.timeIntervalSinceReferenceDate.truncatingRemainder(dividingBy: 100_000)
    }

    var body: some View {
        let rings = rings
        let target = target(rings)
        let u = dial.width / 100
        let accent = palette.accent.color
        let paper = RGB.paper.color
        // The label sits top-right of the dial, or top-left when the item's dot is on the right
        // half, so the leader never runs through the text.
        let labelY = 14.0
        let targetX: Double = target.map { tg in
            let r = rings[tg.ring]
            return Self.point(r.rx, r.ry, Self.angle(ring: tg.ring, dot: tg.dot, of: r.services.count, speed: r.speed,
                                                     t: Self.time(Date(), reduceMotion: reduceMotion))).x
        } ?? 30
        let onRight = targetX < 54
        let anchorX = onRight ? 58.5 : 41.5
        let labelWidth = 38.0
        let kicker = max(9.5, dial.width * 0.019)

        ZStack(alignment: .topLeading) {
            // Rings and their labels (static).
            ForEach(Array(rings.enumerated()), id: \.offset) { i, r in
                Ellipse()
                    .stroke(paper.opacity(r.dim ? 0.16 : 0.38), style: StrokeStyle(lineWidth: 1, dash: r.dim ? [2 * u * 0.4, 3 * u * 0.4] : []))
                    .frame(width: r.rx * 2 * u, height: r.ry * 2 * u)
                    .rotationEffect(.radians(Self.tilt))
                    .position(x: 50 * u, y: 50 * u)
                let isOuter = i == rings.count - 1
                let lp = isOuter ? Self.point(r.rx, r.ry, .pi / 2) : Self.rightmost(r.rx, r.ry)
                MetaText(text: r.name, size: max(8.5, dial.width * 0.0165), opacity: r.dim ? 0.42 : 0.62)
                    .fixedSize()
                    .frame(width: 0, height: 0, alignment: isOuter ? .center : .leading)
                    .position(x: lp.x * u + (isOuter ? 0 : 1.4 * u), y: lp.y * u + (isOuter ? 2.6 * u : 0))
            }

            // Moving dots + leader line.
            TimelineView(.animation(minimumInterval: 1.0 / 20.0, paused: reduceMotion)) { ctx in
                let t = Self.time(ctx.date, reduceMotion: reduceMotion)
                ZStack(alignment: .topLeading) {
                    ForEach(Array(rings.enumerated()), id: \.offset) { ri, r in
                        ForEach(Array(r.services.enumerated()), id: \.offset) { di, svc in
                            let p = Self.point(r.rx, r.ry, Self.angle(ring: ri, dot: di, of: r.services.count, speed: r.speed, t: t))
                            let isTarget = target.map { $0.ring == ri && $0.dot == di } ?? false
                            let radius = (isTarget ? 1.15 : (r.dim ? 0.6 : 0.85)) * u
                            Group {
                                if svc.state == .failed && !isTarget {
                                    Circle().stroke(paper.opacity(0.7), lineWidth: 1)
                                } else {
                                    Circle().fill(isTarget ? accent : paper.opacity(r.dim || svc.state != .running ? 0.45 : 0.95))
                                }
                            }
                            .frame(width: radius * 2, height: radius * 2)
                            .shadow(color: isTarget ? accent.opacity(0.8) : .clear, radius: isTarget ? 6 : 0)
                            .position(x: p.x * u, y: p.y * u)
                            if isTarget {
                                let halo = (2.4 + (reduceMotion ? 0 : 0.45 * sin(t * 2))) * u
                                Circle().stroke(accent, lineWidth: 0.8)
                                    .frame(width: halo * 2, height: halo * 2)
                                    .position(x: p.x * u, y: p.y * u)
                                Path { path in
                                    // Leave the halo, rise to the label's line, then run to the label.
                                    let dy = labelY - p.y, dx = (anchorX - p.x) * 0.35
                                    let len = max(0.001, (dx * dx + dy * dy).squareRoot())
                                    path.move(to: CGPoint(x: (p.x + dx / len * 2.9) * u, y: (p.y + dy / len * 2.9) * u))
                                    path.addLine(to: CGPoint(x: (p.x + dx) * u, y: labelY * u))
                                    path.addLine(to: CGPoint(x: anchorX * u, y: labelY * u))
                                }
                                .stroke(accent, lineWidth: 1)
                            }
                        }
                    }
                }
            }
            .accessibilityHidden(true)

            // Leader label: kicker + sentence.
            if let item = model.currentItem {
                VStack(alignment: onRight ? .leading : .trailing, spacing: dial.width * 0.009) {
                    MetaText(text: item.kicker, size: kicker, color: accent, opacity: 1)
                    Text(item.shortLabel)
                        .font(.system(size: max(13, dial.width * 0.03), weight: .medium, design: .rounded))
                        .foregroundStyle(paper)
                        .multilineTextAlignment(onRight ? .leading : .trailing)
                        .lineLimit(2)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .frame(width: labelWidth * u, alignment: onRight ? .leading : .trailing)
                .offset(x: (onRight ? anchorX + 1.5 : anchorX - 1.5 - labelWidth) * u, y: labelY * u - kicker * 0.72)
                .id("\(item.id)-\(onRight)")
                .transition(.opacity)
                .animation(.easeInOut(duration: 0.8), value: onRight)
                .accessibilityHidden(true)   // the active timetable row carries the full item
            }
        }
        .frame(width: dial.width, height: dial.height, alignment: .topLeading)
        .offset(x: dial.minX, y: dial.minY)
    }
}

// MARK: - Timetable

struct TimetablePanel: View {
    let model: AmbientModel
    let metrics: AmbientMetrics
    let palette: AmbientPalette
    let night: Bool

    var body: some View {
        let m = metrics
        let rows = Array(model.items.filter { $0.kind != .fact }.prefix(5))
        let current = model.currentItem?.id
        let pending = model.status.approvalsPending
        let rowText = max(12, m.typeW * 0.0158)
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 0) {
                MetaText(text: "Today", size: m.meta)
                if pending > 0 {
                    MetaText(text: " · " + StatusBlock.headline(model.status), size: m.meta, color: palette.accent.color, opacity: 1)
                }
            }
            .padding(.bottom, m.typeW * 0.02)
            Rectangle().fill(RGB.paper.color.opacity(0.18)).frame(height: 1)
            ForEach(rows) { item in
                let on = item.id == current
                HStack(alignment: .firstTextBaseline, spacing: m.typeW * 0.012) {
                    Text(AmbientFormat.rowTime(item).uppercased())
                        .font(.system(size: max(10, m.typeW * 0.0118), weight: .semibold, design: .rounded))
                        .monospacedDigit()
                        .tracking(m.typeW * 0.0118 * 0.06)
                        .foregroundStyle(RGB.paper.color.opacity(0.7))
                        .frame(width: m.typeW * 0.06, alignment: .leading)
                    VStack(alignment: .leading, spacing: m.typeW * 0.003) {
                        Text(item.text)
                            .font(.system(size: rowText, weight: .medium, design: .rounded))
                            .foregroundStyle(RGB.paper.color)
                            .lineLimit(2)
                            .fixedSize(horizontal: false, vertical: true)
                        Text(AmbientFormat.rowContext(item))
                            .font(.system(size: max(10, m.typeW * 0.0122), weight: .regular, design: .rounded))
                            .foregroundStyle(RGB.paper.color.opacity(0.6))
                            .lineLimit(1)
                        if on && !item.actions.isEmpty || on && model.outcome[item.id] != nil {
                            ItemActions(model: model, item: item, metrics: m, palette: palette)
                                .padding(.top, m.typeW * 0.006)
                                .transition(.opacity)
                        }
                    }
                    Spacer(minLength: 0)
                }
                .padding(.vertical, m.typeW * 0.0125)
                .padding(.leading, m.typeW * 0.012)
                .overlay(alignment: .leading) {
                    Rectangle().fill(palette.accent.color).frame(width: 2).opacity(on ? 1 : 0)
                }
                .opacity(on ? 1 : 0.42)
                .overlay(alignment: .bottom) { Rectangle().fill(RGB.paper.color.opacity(0.12)).frame(height: 1) }
                .animation(.easeInOut(duration: 0.6), value: on)
                .accessibilityElement(children: .combine)
                .accessibilityLabel("\(AmbientFormat.rowTime(item)). \(item.text). \(AmbientFormat.rowContext(item))")
                .accessibilityActions {
                    ForEach(item.actions, id: \.self) { a in Button(a.label) { model.perform(a, on: item) } }
                }
            }
            Spacer(minLength: m.typeW * 0.01)
            HStack(spacing: 10) {
                MetaText(text: model.photo?.meta.title ?? "", size: m.meta, opacity: model.currentItem?.kind == .fact ? 0.9 : 0.6)
                HStack(spacing: 3) {
                    ForEach([palette.deep, palette.mid, palette.accent], id: \.self) { c in
                        RoundedRectangle(cornerRadius: 1.5).fill(c.color)
                            .overlay(RoundedRectangle(cornerRadius: 1.5).strokeBorder(.white.opacity(0.25), lineWidth: 0.5))
                            .frame(width: max(7, m.typeW * 0.0085), height: max(7, m.typeW * 0.0085))
                    }
                }
                .accessibilityHidden(true)
            }
        }
    }
}
