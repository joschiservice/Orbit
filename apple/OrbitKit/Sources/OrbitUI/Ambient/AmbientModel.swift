import Foundation
import Observation
import OrbitKit
import SwiftUI

/// The two ambient layouts (same data).
public enum AmbientLayout: String, CaseIterable, Identifiable, Sendable {
    case editorial, instrument
    public var id: String { rawValue }
    public var title: String { self == .editorial ? "Editorial" : "Instrument" }
    public var toggled: AmbientLayout { self == .editorial ? .instrument : .editorial }
}

/// Persisted ambient preferences (Settings → Ambient mode).
@MainActor @Observable
public final class AmbientSettings {
    private static let defaults = AppGroup.defaults

    public var layout: AmbientLayout { didSet { Self.defaults.set(layout.rawValue, forKey: "ambient.layout") } }
    public var nightDimming: Bool { didSet { Self.defaults.set(nightDimming, forKey: "ambient.nightDimming") } }
    /// Hours (0…23) when night dimming starts / ends.
    public var nightStartHour: Int { didSet { Self.defaults.set(nightStartHour, forKey: "ambient.nightStart") } }
    public var nightEndHour: Int { didSet { Self.defaults.set(nightEndHour, forKey: "ambient.nightEnd") } }
    /// iPad: start ambient mode when charging and idle for 2 minutes.
    public var autoStartWhenCharging: Bool { didSet { Self.defaults.set(autoStartWhenCharging, forKey: "ambient.autoStart") } }

    init() {
        let d = Self.defaults
        layout = AmbientLayout(rawValue: d.string(forKey: "ambient.layout") ?? "") ?? .editorial
        nightDimming = d.object(forKey: "ambient.nightDimming") as? Bool ?? true
        nightStartHour = d.object(forKey: "ambient.nightStart") as? Int ?? 22
        nightEndHour = d.object(forKey: "ambient.nightEnd") as? Int ?? 7
        autoStartWhenCharging = d.bool(forKey: "ambient.autoStart")
        if let env = ProcessInfo.processInfo.environment["ORBIT_AMBIENT_LAYOUT"], let l = AmbientLayout(rawValue: env) { layout = l }
    }

    public func isNight(_ date: Date, calendar: Calendar = .current) -> Bool {
        nightDimming && Self.isNight(hour: calendar.component(.hour, from: date), start: nightStartHour, end: nightEndHour)
    }

    /// `start..<end` in hours, wrapping midnight when `start > end`.
    public nonisolated static func isNight(hour h: Int, start: Int, end: Int) -> Bool {
        guard start != end else { return false }
        return start > end ? (h >= start || h < end) : (h >= start && h < end)
    }
}

/// State and timing of ambient mode: the feed, item rotation, the photo rotation and actions.
@MainActor @Observable
public final class AmbientModel {
    public static let itemSeconds: Double = 8
    public static let imageSeconds: Double = 600
    public static let feedSeconds: Double = 60
    public static let controlsSeconds: Double = 5

    @ObservationIgnored unowned let app: AppModel
    public let settings = AmbientSettings()

    // Data
    public private(set) var feed: AmbientFeed?
    public private(set) var photo: AmbientPhoto?
    public private(set) var rotation: [NasaImage] = []
    public private(set) var rotationIndex = 0
    /// Items hidden optimistically (decided approvals), by item id.
    public private(set) var resolved: [String: String] = [:]
    public private(set) var itemErrors: [String: String] = [:]

    // Rotation
    public private(set) var index = 0
    /// 0…1 progress of the current item.
    public private(set) var progress: Double = 0
    public var controlsVisible = false { didSet { if controlsVisible { scheduleHideControls() } } }
    public var webURL: URL?
    /// Pointer hovering / finger down (pauses rotation).
    public var interacting = false

    // Burn-in protection
    public private(set) var shift: CGSize = .zero
    public var forcedNight: Bool?

    @ObservationIgnored private var tasks: [Task<Void, Never>] = []
    @ObservationIgnored private var hideTask: Task<Void, Never>?
    @ObservationIgnored private var maxDim = 2560
    @ObservationIgnored private var running = false
    /// Debug snapshots: freeze rotation/drift at deterministic values.
    @ObservationIgnored public var frozen = false

    init(app: AppModel) {
        self.app = app
        AmbientImageStore.registerMockProvider()
    }

    // MARK: derived

    public var paused: Bool { controlsVisible || webURL != nil || interacting }

    /// The feed's items minus resolved ones; the fact item follows the photo on screen.
    public var items: [AmbientItem] {
        guard let feed else { return fallbackItems }
        var list = feed.items.filter { resolved[$0.id] == nil || resolved[$0.id] == "pending" }
        if let photo, let i = list.firstIndex(where: { $0.kind == .fact }), feed.image?.id != photo.meta.id {
            list[i].text = photo.meta.displayFact
        }
        if !list.contains(where: { $0.kind == .fact }), let photo, !photo.meta.displayFact.isEmpty {
            list.append(factItem(photo.meta))
        }
        return list
    }

    /// Without `ambient.feed` (older anchor, offline): pending approvals + the image fact.
    private var fallbackItems: [AmbientItem] {
        var list: [AmbientItem] = app.pendingApprovals.prefix(3).map { a in
            AmbientItem(id: "approval-\(a.id)", kind: .approval, kicker: "Waiting for you",
                        text: a.summary.hasSuffix("?") ? a.summary : a.summary + "?", tsMs: a.createdMs,
                        source: AmbientSource(approvalID: a.id),
                        actions: [AmbientAction(label: "Approve", kind: .approve, approvalID: a.id),
                                  AmbientAction(label: "Not now", kind: .deny, approvalID: a.id)])
        }.filter { resolved[$0.id] == nil }
        if let photo { list.append(factItem(photo.meta)) }
        return list
    }

    private func factItem(_ meta: NasaImage) -> AmbientItem {
        AmbientItem(id: "fact-\(meta.id)", kind: .fact, kicker: "About this image", text: meta.displayFact, tsMs: Clock.nowMs)
    }

    public var currentItem: AmbientItem? {
        let list = items
        guard !list.isEmpty else { return nil }
        return list[min(index, list.count - 1)]
    }

    public var currentIndex: Int { min(index, max(0, items.count - 1)) }

    public var palette: AmbientPalette { photo?.palette ?? .fallback }

    public var status: AmbientStatus {
        if let s = feed?.status { return s }
        return AmbientStatus(nodesOnline: app.nodes.filter(\.online).count, nodesTotal: app.nodes.count,
                             approvalsPending: app.pendingApprovals.count, quickModelAvailable: app.modelsStatus?.quick.available ?? false,
                             nodes: app.nodes.map { AmbientNodeStatus(name: $0.name, online: $0.online, cpuPct: $0.metrics?.cpuPct ?? 0,
                                                                      memPct: ($0.metrics?.memFraction ?? 0) * 100) })
    }

    public func isNight(_ date: Date) -> Bool { forcedNight ?? settings.isNight(date) }

    // MARK: lifecycle

    /// - Parameter maxDim: the screen's pixel width (images are requested at that size).
    public func start(maxDim: Int) {
        self.maxDim = max(1024, min(maxDim, 3840))
        guard !running else { return }
        running = true
        index = 0; progress = 0; resolved = [:]; itemErrors = [:]
        // Debug / demo: ORBIT_AMBIENT_NIGHT=0|1 overrides the night schedule.
        switch ProcessInfo.processInfo.environment["ORBIT_AMBIENT_NIGHT"] {
        case "0": forcedNight = false
        case "1": forcedNight = true
        default: break
        }
        if photo == nil, let first = AmbientImageStore.bundled.first {
            photo = AmbientImageStore.loadBundled(first, maxDim: self.maxDim)
        }
        tasks.append(Task { [weak self] in
            while !Task.isCancelled {
                await self?.refreshFeed()
                try? await Task.sleep(for: .seconds(Self.feedSeconds))
            }
        })
        tasks.append(Task { [weak self] in
            guard let stream = self?.app.api.events(["approvals.created", "approvals.decided", "tasks.run", "assistant.updated"]) else { return }
            for await _ in stream {
                guard let self else { return }
                try? await Task.sleep(for: .milliseconds(400))   // let the anchor settle
                await self.refreshFeed()
            }
        })
        tasks.append(Task { [weak self] in
            await self?.loadRotation()
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(Self.imageSeconds))
                await self?.advanceImage()
            }
        })
        tasks.append(Task { [weak self] in
            let step = 0.1
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(step))
                self?.tick(step)
            }
        })
        tasks.append(Task { [weak self] in
            while !Task.isCancelled {
                self?.moveShift()
                try? await Task.sleep(for: .seconds(180))
            }
        })
    }

    public func stop() {
        running = false
        tasks.forEach { $0.cancel() }
        tasks = []
        hideTask?.cancel()
        controlsVisible = false
        webURL = nil
    }

    // MARK: timing

    private func tick(_ dt: Double) {
        guard !frozen, !paused else { return }
        let n = items.count
        guard n > 0 else { progress = 0; return }
        progress += dt / Self.itemSeconds
        if progress >= 1 { next() }
    }

    public func next() {
        let n = items.count
        guard n > 0 else { return }
        withAnimation(.easeInOut(duration: 0.8)) { index = (currentIndex + 1) % n }
        progress = 0
    }

    public func previous() {
        let n = items.count
        guard n > 0 else { return }
        withAnimation(.easeInOut(duration: 0.8)) { index = (currentIndex - 1 + n) % n }
        progress = 0
    }

    public func show(index i: Int, progress p: Double = 0) {
        index = i; progress = p
    }

    /// Up to ±6 pt every 3 minutes, animated over a minute so it is imperceptible.
    private func moveShift() {
        guard !frozen else { return }
        let target = CGSize(width: .random(in: -6...6), height: .random(in: -6...6))
        withAnimation(.easeInOut(duration: 60)) { shift = target }
    }

    public func revealControls() {
        controlsVisible = true
        scheduleHideControls()
    }

    private func scheduleHideControls() {
        hideTask?.cancel()
        hideTask = Task { [weak self] in
            try? await Task.sleep(for: .seconds(Self.controlsSeconds))
            guard !Task.isCancelled, let self, self.webURL == nil else { return }
            withAnimation(.easeInOut(duration: 0.5)) { self.controlsVisible = false }
        }
    }

    public func toggleLayout() {
        withAnimation(.easeInOut(duration: 0.9)) { settings.layout = settings.layout.toggled }
    }

    // MARK: data

    public func refreshFeed() async {
        do {
            let f = try await app.api.ambientFeed()
            let currentID = currentItem?.id
            feed = f
            // Keep showing the same item when the list changes underneath.
            if let currentID, let i = items.firstIndex(where: { $0.id == currentID }) { index = i } else { index = min(index, max(0, items.count - 1)) }
            resolved = resolved.filter { id, _ in f.items.contains { $0.id == id } }
        } catch {
            // Offline or an anchor without `ambient.feed`: keep the last feed; the fallback list covers a cold start.
        }
    }

    func loadRotation() async {
        var list: [NasaImage] = []
        if let r = try? await app.api.nasaRotation(limit: 12), !r.isEmpty { list = r }
        if list.isEmpty {
            var today = feed?.image
            if today == nil { today = try? await app.api.nasaToday() }
            if let today, !today.id.isEmpty { list = [today] }
        }
        rotation = list
        rotationIndex = 0
        if !list.isEmpty { await show(imageAt: 0) }
    }

    func advanceImage() async {
        if rotation.isEmpty {
            // Bundled rotation.
            let b = AmbientImageStore.bundled
            guard !b.isEmpty else { return }
            let current = b.firstIndex { $0.id == photo?.meta.id } ?? -1
            if let p = AmbientImageStore.loadBundled(b[(current + 1) % b.count], maxDim: maxDim) { setPhoto(p) }
            return
        }
        rotationIndex = (rotationIndex + 1) % rotation.count
        await show(imageAt: rotationIndex)
    }

    private func show(imageAt i: Int) async {
        let meta = rotation[i]
        if let p = try? await AmbientImageStore.load(meta, api: app.api, maxDim: maxDim) {
            setPhoto(p)
            AmbientImageStore.prune()
        } else if photo == nil || photo?.bundled == false {
            // Adapter missing or offline: fall back to the bundled photos.
            let b = AmbientImageStore.bundled
            if let p = AmbientImageStore.loadBundled(b[i % b.count], maxDim: maxDim) { setPhoto(p) }
        }
    }

    public func setPhoto(_ p: AmbientPhoto) {
        if let cur = photo, cur.id == p.id, cur.bundled == p.bundled { return }
        withAnimation(.easeInOut(duration: 2.4)) { photo = p }
    }

    /// Debug / snapshot: show a specific bundled image.
    public func useBundled(id: String) {
        guard let meta = AmbientImageStore.bundled.first(where: { $0.id == id || $0.id.contains(id) }),
              let p = AmbientImageStore.loadBundled(meta, maxDim: maxDim) else { return }
        photo = p
    }

    // MARK: actions

    public func perform(_ action: AmbientAction, on item: AmbientItem) {
        switch action.kind {
        case .approve, .deny:
            guard let id = action.approvalID ?? item.approvalID else { return }
            decide(item: item, approvalID: id, approve: action.kind == .approve)
        case .openURL:
            guard let s = action.url, let url = URL(string: s) else { return }
            webURL = url
        case .openTask:
            exit()
            app.screen = .tasks
            app.selectedTaskID = action.taskID ?? item.source.taskID
        case .openApproval:
            exit()
            app.screen = .approvals
        case .unknown:
            break
        }
    }

    /// Optimistic: the item shows the outcome at once and leaves the rotation shortly after.
    private func decide(item: AmbientItem, approvalID: String, approve: Bool) {
        resolved[item.id] = "pending"
        itemErrors[item.id] = nil
        outcome[item.id] = approve ? "Approved" : "Declined"
        Task {
            do {
                _ = try await app.api.decide(approvalID, approve: approve, remember: false)
                try? await Task.sleep(for: .seconds(1.6))
                withAnimation(.easeInOut(duration: 0.8)) {
                    resolved[item.id] = approve ? "approved" : "denied"
                    index = min(index, max(0, items.count - 1))
                    progress = 0
                }
                await app.refreshApprovals()
                await refreshFeed()
            } catch {
                resolved[item.id] = nil
                outcome[item.id] = nil
                itemErrors[item.id] = (error as? OrbitError)?.message ?? error.localizedDescription
            }
        }
    }

    /// Outcome label shown in place of the actions while a decision is in flight.
    public private(set) var outcome: [String: String] = [:]

    public func exit() {
        app.exitAmbient()
    }
}
