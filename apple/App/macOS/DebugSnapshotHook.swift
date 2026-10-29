import AppKit
import OrbitKit
import OrbitUI

/// `ORBIT_SNAPSHOT=/tmp/x.png [ORBIT_SNAPSHOT_SCREEN=assistant] [ORBIT_SNAPSHOT_SELECT=vps] [ORBIT_SNAPSHOT_ASK=…]`:
/// renders the main window to a PNG after a few seconds (debug aid; needs no Screen Recording permission).
///
/// `ORBIT_SNAPSHOT_SCREEN=ambient` snapshots ambient mode instead, rendered offscreen at the main
/// screen's size (or `ORBIT_AMBIENT_SIZE=1512x982`) with `ORBIT_AMBIENT_LAYOUT=editorial|instrument`,
/// `ORBIT_AMBIENT_IMAGE=carina|aurora`, `ORBIT_AMBIENT_TIME=22:31`, `ORBIT_AMBIENT_ITEM=0`,
/// `ORBIT_AMBIENT_NIGHT=1`. The live ambient window is shown too; `ORBIT_SNAPSHOT_QUIT=1` quits after.
@MainActor
enum DebugSnapshotHook {
    static func schedule() {
        let env = ProcessInfo.processInfo.environment
        guard let path = env["ORBIT_SNAPSHOT"] else { return }
        Task { @MainActor in
            try? await Task.sleep(nanoseconds: 2_000_000_000)
            let model = AppState.model
            if env["ORBIT_SNAPSHOT_SCREEN"] == "ambient" {
                await snapshotAmbient(model, env: env, path: path)
                if env["ORBIT_SNAPSHOT_QUIT"] == "1" { NSApp.terminate(nil) }
                return
            }
            if let s = env["ORBIT_SNAPSHOT_SCREEN"], let screen = Screen(rawValue: s) { model.screen = screen }
            if let n = env["ORBIT_SNAPSHOT_SELECT"] { model.selection = model.node(n) != nil ? .node(n) : .service(n) }
            if let q = env["ORBIT_SNAPSHOT_ASK"] { model.ask(q) }
            try? await Task.sleep(nanoseconds: 6_000_000_000)
            if let w = NSApplication.shared.windows.first(where: { $0.isVisible && $0.contentView != nil && $0.frame.width > 400 }) {
                _ = DebugSnapshot.capture(w, to: URL(fileURLWithPath: path))
            }
            if env["ORBIT_SNAPSHOT_QUIT"] == "1" { NSApp.terminate(nil) }
        }
    }

    private static func snapshotAmbient(_ model: AppModel, env: [String: String], path: String) async {
        await AmbientSnapshot.prepare(model, env: env)
        if env["ORBIT_AMBIENT_WINDOW"] != "0" { model.enterAmbient() }
        try? await Task.sleep(nanoseconds: 2_500_000_000)
        var size = NSScreen.main?.frame.size ?? CGSize(width: 1512, height: 982)
        if let s = env["ORBIT_AMBIENT_SIZE"] {
            let p = s.split(separator: "x").compactMap { Double($0) }
            if p.count == 2 { size = CGSize(width: p[0], height: p[1]) }
        }
        if let img = AmbientSnapshot.render(model, size: size, scale: 2) {
            AmbientSnapshot.write(img, to: URL(fileURLWithPath: path))
        }
        // Also capture the live fullscreen window (`<path>-window.png`) to check the real presentation.
        if let w = NSApplication.shared.windows.first(where: { $0.title == "Orbit Ambient" && $0.isVisible }) {
            let url = URL(fileURLWithPath: path).deletingPathExtension()
            _ = DebugSnapshot.capture(w, to: url.appendingPathExtension("window").appendingPathExtension("png"))
        }
    }
}
