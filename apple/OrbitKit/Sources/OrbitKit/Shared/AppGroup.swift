import Foundation

/// Shared storage between the app, the share extension and the widget.
public enum AppGroup {
    public static let identifier = "group.dev.orbit"

    /// App group container, or Application Support when the entitlement is missing
    /// (unsigned command-line builds, `swift test`).
    public static var containerURL: URL {
        if let url = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: identifier) {
            return url
        }
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSTemporaryDirectory())
        return base.appendingPathComponent("dev.orbit", isDirectory: true)
    }

    /// `data_dir` handed to `OrbitClient` (device key + local config replica). Shared by
    /// the app and its extensions so they act as the same enrolled device.
    /// `ORBIT_DATA_DIR` overrides it (development / testing against local agents).
    public static var dataDirectory: URL {
        if let dir = ProcessInfo.processInfo.environment["ORBIT_DATA_DIR"], !dir.isEmpty {
            return URL(fileURLWithPath: (dir as NSString).expandingTildeInPath, isDirectory: true)
        }
        return containerURL.appendingPathComponent("orbit", isDirectory: true)
    }

    public static var snapshotURL: URL { containerURL.appendingPathComponent("widget-snapshot.json") }

    public static var defaults: UserDefaults { UserDefaults(suiteName: identifier) ?? .standard }
}

/// Picks the backend: `ORBIT_MOCK=1` (env or `-ORBIT_MOCK 1` launch arg) forces the
/// mock; otherwise the Rust core is used when `OrbitCoreFFI` is linked.
public enum BackendFactory {
    public static var forceMock: Bool {
        let env = ProcessInfo.processInfo.environment["ORBIT_MOCK"]
        if env == "1" || env == "true" { return true }
        let args = ProcessInfo.processInfo.arguments
        if args.contains("--mock") { return true }
        if let i = args.firstIndex(of: "-ORBIT_MOCK"), i + 1 < args.count, args[i + 1] == "1" { return true }
        return UserDefaults.standard.bool(forKey: "ORBIT_MOCK")
    }

    /// Development: `ORBIT_JOIN_TOKEN` (env or `-ORBIT_JOIN_TOKEN <token>`) enrolls an
    /// unenrolled device on launch; `ORBIT_DEVICE_NAME` names it.
    public static var devJoinToken: String? {
        if let t = ProcessInfo.processInfo.environment["ORBIT_JOIN_TOKEN"], !t.isEmpty { return t }
        let args = ProcessInfo.processInfo.arguments
        if let i = args.firstIndex(of: "-ORBIT_JOIN_TOKEN"), i + 1 < args.count { return args[i + 1] }
        return nil
    }
    public static var devDeviceName: String? { ProcessInfo.processInfo.environment["ORBIT_DEVICE_NAME"] }

    /// Why the core backend wasn't used (shown in Settings), if it wasn't.
    nonisolated(unsafe) public private(set) static var coreError: String?

    public static var coreAvailable: Bool {
        #if canImport(OrbitCoreFFI)
        return true
        #else
        return false
        #endif
    }

    public static func make(dataDir: URL = AppGroup.dataDirectory) -> (OrbitBackend, BackendKind) {
        #if canImport(OrbitCoreFFI)
        if !forceMock {
            do { return (try CoreBackend(dataDir: dataDir), .core) } catch { coreError = "\(error.localizedDescription)" }
        }
        #endif
        let unenrolled = ProcessInfo.processInfo.environment["ORBIT_MOCK_UNENROLLED"] == "1"
        return (MockBackend(enrolled: !unenrolled), .mock)
    }

    private static let sharedLock = NSLock()
    nonisolated(unsafe) private static var sharedInstance: (OrbitBackend, BackendKind)?

    /// Process-wide backend (app, App Intents, extensions).
    public static var shared: (OrbitBackend, BackendKind) {
        sharedLock.lock(); defer { sharedLock.unlock() }
        if let s = sharedInstance { return s }
        let s = make()
        sharedInstance = s
        return s
    }
}

/// What the app writes for the widget (`widget-snapshot.json` in the app group).
public struct WidgetSnapshot: Codable, Sendable, Hashable {
    public struct Node: Codable, Sendable, Hashable, Identifiable {
        public var name: String
        public var online: Bool
        public var anchor: Bool
        public var cpuPct: Double
        public var memFraction: Double
        public var servicesRunning: Int
        public var servicesTotal: Int
        public var failing: [String]
        public var id: String { name }
        public init(name: String, online: Bool, anchor: Bool, cpuPct: Double, memFraction: Double,
                    servicesRunning: Int, servicesTotal: Int, failing: [String]) {
            self.name = name; self.online = online; self.anchor = anchor; self.cpuPct = cpuPct
            self.memFraction = memFraction; self.servicesRunning = servicesRunning; self.servicesTotal = servicesTotal
            self.failing = failing
        }
    }
    public var updatedMs: Int64
    public var nodes: [Node]
    public var pendingApprovals: Int
    public var armedTasks: Int

    public init(updatedMs: Int64, nodes: [Node], pendingApprovals: Int, armedTasks: Int) {
        self.updatedMs = updatedMs; self.nodes = nodes; self.pendingApprovals = pendingApprovals
        self.armedTasks = armedTasks
    }

    public static let placeholder = WidgetSnapshot(
        updatedMs: Clock.nowMs,
        nodes: [
            .init(name: "luma", online: true, anchor: false, cpuPct: 23, memFraction: 0.61, servicesRunning: 2,
                  servicesTotal: 2, failing: []),
            .init(name: "vps", online: true, anchor: true, cpuPct: 12, memFraction: 0.44, servicesRunning: 3,
                  servicesTotal: 5, failing: ["restic-backup"]),
        ],
        pendingApprovals: 1, armedTasks: 2)

    public static func load() -> WidgetSnapshot? {
        guard let data = try? Data(contentsOf: AppGroup.snapshotURL) else { return nil }
        return try? JSONDecoder().decode(WidgetSnapshot.self, from: data)
    }

    public func save() throws {
        try FileManager.default.createDirectory(at: AppGroup.containerURL, withIntermediateDirectories: true)
        try JSONEncoder().encode(self).write(to: AppGroup.snapshotURL, options: .atomic)
    }
}
