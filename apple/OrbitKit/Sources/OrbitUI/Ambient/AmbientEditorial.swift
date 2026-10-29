import OrbitKit
import SwiftUI

/// Editorial: full-bleed photo with a very slow drift, date + glass time top-left, one item
/// bottom-left as a sentence with story-style progress, a quiet status bottom-right.
struct EditorialStage: View {
    let model: AmbientModel
    let photo: AmbientPhoto
    let size: CGSize
    let now: Date
    let drift: Bool
    let night: Bool
    let reduceMotion: Bool

    private var m: AmbientMetrics { AmbientMetrics(size: size) }

    var body: some View {
        let palette = model.palette
        let shift = model.shift
        // Scrim is computed at the drift's mid position so it stays stable while the photo moves.
        let midRect = AmbientGeometry.photoRect(screen: size, aspect: photo.aspect, phase: drift ? 0.5 : 0)
        let scrim = ScrimSpec.adapted(palette: palette, sample: photo.sample, photoRect: midRect, screen: size,
                                      textRegions: textRegions)
        let rect = AmbientGeometry.photoRect(screen: size, aspect: photo.aspect, phase: drift ? AmbientGeometry.driftPhase(now) : 0)
        let clock = clockLayout
        let clockOrigin = CGPoint(x: clock.origin.x + shift.width, y: clock.origin.y + shift.height)
        let style = glassStyle(rect: rect, scrim: scrim, clock: clock)

        ZStack(alignment: .topLeading) {
            DriftingPhoto(photo: photo, size: size, drift: drift)
                .id(photo.id)
                .transition(.opacity)
            Rectangle().fill(scrim.leftGradient).allowsHitTesting(false)
            Rectangle().fill(scrim.bottomGradient).allowsHitTesting(false)

            GlassClock(metrics: clock.metrics, origin: clockOrigin, backdrop: GlassBackdrop(image: photo.image, rect: rect),
                       style: style, scrim: scrim, screen: size, accessibilityTime: AmbientFormat.spokenTime(now))
                .id(photo.id)
                .transition(.opacity)

            content(clock: clock, palette: palette)
                .offset(shift)
        }
        .frame(width: size.width, height: size.height)
        .clipped()
    }

    // MARK: layout

    struct ClockLayout {
        var metrics: GlassClockMetrics
        var origin: CGPoint
        var dateTop: CGFloat
    }

    private var clockLayout: ClockLayout {
        let fs = m.portrait ? m.W * 0.25 : min(m.W * 0.138, m.H * 0.3)
        let metrics = GlassClockMetrics(text: AmbientFormat.time(now), fontSize: fs)
        let top = m.portrait ? m.H * 0.07 : m.H * 0.08
        let dateHeight = m.meta * 1.3
        return ClockLayout(metrics: metrics, origin: CGPoint(x: m.margin, y: top + dateHeight + m.meta * 1.7), dateTop: top)
    }

    private var storyWidth: CGFloat { m.portrait ? m.W * 0.84 : m.W * 0.5 }

    /// Unit screen rects that hold text (contrast is checked against the scrim there).
    private var textRegions: [CGRect] {
        let sw = storyWidth / m.W
        let storyTop = m.portrait ? 0.6 : 0.6
        return [CGRect(x: m.margin / m.W, y: storyTop, width: sw, height: 0.915 - storyTop),
                CGRect(x: m.margin / m.W, y: 0.07, width: 0.16, height: 0.04),
                CGRect(x: 0.76, y: 0.84, width: 0.18, height: 0.08)]
    }

    private func glassStyle(rect: CGRect, scrim: ScrimSpec, clock: ClockLayout) -> GlassStyle {
        let box = CGRect(origin: clock.origin, size: clock.metrics.textSize)
        let unit = AmbientGeometry.unitRect(box, in: rect)
        let bg = photo.sample.mean(in: unit)
        let a = scrim.alpha(x: box.midX / m.W, y: box.midY / m.H)
        let lum = bg.luminance * (1 - a) + scrim.color.luminance * a
        return GlassStyle.adaptive(palette: model.palette, backdropLuminance: lum)
    }

    @ViewBuilder
    private func content(clock: ClockLayout, palette: AmbientPalette) -> some View {
        let items = model.items
        ZStack(alignment: .topLeading) {
            MetaText(text: AmbientFormat.date(now), size: m.meta)
                .padding(.leading, m.margin)
                .padding(.top, clock.dateTop)
                .accessibilityLabel(now.formatted(date: .complete, time: .omitted))

            VStack(alignment: .leading, spacing: 0) {
                Spacer(minLength: 0)
                StorySegments(count: items.count, current: model.currentIndex, progress: model.progress,
                              accent: palette.accent.color, still: night || model.frozen)
                    .frame(width: storyWidth)
                    .padding(.bottom, m.typeW * 0.016)
                if let item = model.currentItem {
                    ZStack(alignment: .bottomLeading) {
                        StoryItem(model: model, item: item, metrics: m, palette: palette)
                            .id(item.id)
                            .transition(reduceMotion ? .opacity : .opacity.combined(with: .offset(y: 6)))
                    }
                    .frame(width: storyWidth, alignment: .bottomLeading)
                    .frame(minHeight: m.typeW * 0.12, alignment: .bottomLeading)
                }
                if m.portrait {
                    StatusBlock(status: model.status, metrics: m, accent: palette.accent.color, inline: true)
                        .padding(.top, m.typeW * 0.03)
                }
            }
            .padding(.leading, m.margin)
            .padding(.bottom, m.H * 0.085)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .bottomLeading)

            if !m.portrait {
                StatusBlock(status: model.status, metrics: m, accent: palette.accent.color)
                    .padding(.trailing, m.W * 0.06)
                    .padding(.bottom, m.H * 0.085)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .bottomTrailing)
            }
        }
        .shadow(color: palette.deep.color.opacity(0.45), radius: m.typeW * 0.008)
    }
}

/// The photo layer: 108 % box, aspect-filled, drifting (30 fps cap; paused with Reduce Motion).
struct DriftingPhoto: View {
    let photo: AmbientPhoto
    let size: CGSize
    let drift: Bool

    var body: some View {
        TimelineView(.animation(minimumInterval: 1.0 / 30.0, paused: !drift)) { ctx in
            let rect = AmbientGeometry.photoRect(screen: size, aspect: photo.aspect, phase: drift ? AmbientGeometry.driftPhase(ctx.date) : 0)
            Image(decorative: photo.image, scale: 1)
                .resizable()
                .interpolation(.high)
                .frame(width: rect.width, height: rect.height)
                .offset(x: rect.minX, y: rect.minY)
                .frame(width: size.width, height: size.height, alignment: .topLeading)
        }
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}

/// Story-style hairline progress segments.
struct StorySegments: View {
    let count: Int
    let current: Int
    let progress: Double
    let accent: Color
    /// Night / snapshots: no motion (the current segment is shown whole).
    let still: Bool

    var body: some View {
        HStack(spacing: 5) {
            ForEach(0..<max(count, 0), id: \.self) { i in
                GeometryReader { g in
                    ZStack(alignment: .leading) {
                        Capsule().fill(RGB.paper.color.opacity(0.22))
                        if i < current {
                            Capsule().fill(RGB.paper.color.opacity(0.85))
                        } else if i == current {
                            Capsule().fill(accent)
                                .frame(width: g.size.width * (still ? 1 : min(1, max(0, progress))))
                                .animation(still ? nil : .linear(duration: 0.1), value: progress)
                        }
                    }
                }
                .frame(height: 1.5)
            }
        }
        .accessibilityHidden(true)
    }
}

/// One item: kicker, the sentence, actions as underlined words.
struct StoryItem: View {
    let model: AmbientModel
    let item: AmbientItem
    let metrics: AmbientMetrics
    let palette: AmbientPalette

    var body: some View {
        let m = metrics
        VStack(alignment: .leading, spacing: 0) {
            MetaText(text: item.kicker, size: m.meta, color: palette.accent.color, opacity: 1)
                .padding(.bottom, m.typeW * 0.0085)
            Text(item.text)
                .font(.system(size: m.sentence, weight: .medium, design: .rounded))
                .lineSpacing(m.sentence * 0.12)
                .tracking(-0.005 * m.sentence)
                .foregroundStyle(RGB.paper.color)
                .lineLimit(4)
                .minimumScaleFactor(0.75)
                .fixedSize(horizontal: false, vertical: true)
            ItemActions(model: model, item: item, metrics: m, palette: palette)
                .padding(.top, m.typeW * 0.012)
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("\(item.kicker). \(item.text)")
        .accessibilityActions {
            ForEach(item.actions, id: \.self) { a in
                Button(a.label) { model.perform(a, on: item) }
            }
        }
    }
}

/// Underlined action words; tappable while the controls are revealed.
struct ItemActions: View {
    let model: AmbientModel
    let item: AmbientItem
    let metrics: AmbientMetrics
    let palette: AmbientPalette

    var body: some View {
        let m = metrics
        let live = model.controlsVisible
        if let outcome = model.outcome[item.id] {
            MetaText(text: outcome, size: m.meta, color: palette.accent.color, opacity: 1)
        } else if let error = model.itemErrors[item.id] {
            Text(error).font(.system(size: m.action, weight: .medium, design: .rounded)).foregroundStyle(Color(red: 1, green: 0.55, blue: 0.5))
        } else if !item.actions.isEmpty {
            HStack(spacing: m.typeW * 0.016) {
                ForEach(item.actions, id: \.self) { a in
                    Button { model.perform(a, on: item) } label: {
                        Text(a.label)
                            .font(.system(size: m.action, weight: .semibold, design: .rounded))
                            .foregroundStyle(RGB.paper.color.opacity(live ? 1 : 0.8))
                            .padding(.bottom, 3)
                            .overlay(alignment: .bottom) {
                                Rectangle().fill(palette.accent.color.opacity(live ? 1 : 0.7)).frame(height: 1)
                            }
                            .padding(.vertical, live ? 6 : 0)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                }
            }
            .allowsHitTesting(live)
        }
    }
}

/// Quiet status: node load and what's waiting.
struct StatusBlock: View {
    let status: AmbientStatus
    let metrics: AmbientMetrics
    let accent: Color
    /// One line (portrait), else two right-aligned lines.
    var inline = false

    var body: some View {
        let nodes = status.nodes.map { $0.online ? "\($0.name) \(Int($0.cpuPct.rounded()))%" : "\($0.name) offline" }
        let headline = MetaText(text: Self.headline(status), size: metrics.meta, color: status.approvalsPending > 0 ? accent : RGB.paper.color,
                                opacity: status.approvalsPending > 0 ? 1 : 0.66)
        Group {
            if inline {
                HStack(spacing: 0) {
                    if !nodes.isEmpty { MetaText(text: nodes.joined(separator: " · ") + " · ", size: metrics.meta) }
                    headline
                }
            } else {
                VStack(alignment: .trailing, spacing: metrics.meta * 0.7) {
                    if !nodes.isEmpty { MetaText(text: nodes.joined(separator: " · "), size: metrics.meta) }
                    headline
                }
            }
        }
        .accessibilityElement(children: .combine)
    }

    static func headline(_ s: AmbientStatus) -> String {
        if s.approvalsPending > 0 { return s.approvalsPending == 1 ? "1 approval waiting" : "\(s.approvalsPending) approvals waiting" }
        if s.nodesTotal > 0 && s.nodesOnline < s.nodesTotal { return "\(s.nodesTotal - s.nodesOnline) node offline" }
        if !s.quickModelAvailable { return "assistant model offline" }
        return "all quiet"
    }
}
