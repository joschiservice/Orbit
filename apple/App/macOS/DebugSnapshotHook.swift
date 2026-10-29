import AppKit
import OrbitKit
import OrbitUI

/// `ORBIT_SNAPSHOT=/tmp/x.png [ORBIT_SNAPSHOT_SCREEN=assistant] [ORBIT_SNAPSHOT_SELECT=vps] [ORBIT_SNAPSHOT_ASK=…]`:
/// renders the main window to a PNG after a few seconds (debug aid; needs no Screen Recording permission).
@MainActor
enum DebugSnapshotHook {
    static func schedule() {
        let env = ProcessInfo.processInfo.environment
        guard let path = env["ORBIT_SNAPSHOT"] else { return }
        Task { @MainActor in
            try? await Task.sleep(nanoseconds: 2_000_000_000)
            let model = AppState.model
            if let s = env["ORBIT_SNAPSHOT_SCREEN"], let screen = Screen(rawValue: s) { model.screen = screen }
            if let n = env["ORBIT_SNAPSHOT_SELECT"] { model.selection = model.node(n) != nil ? .node(n) : .service(n) }
            if let q = env["ORBIT_SNAPSHOT_ASK"] { model.ask(q) }
            try? await Task.sleep(nanoseconds: 6_000_000_000)
            if let w = NSApplication.shared.windows.first(where: { $0.isVisible && $0.contentView != nil && $0.frame.width > 400 }) {
                _ = DebugSnapshot.capture(w, to: URL(fileURLWithPath: path))
            }
        }
    }
}
