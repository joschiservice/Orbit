import CoreGraphics
import Foundation
import ImageIO
import OrbitKit
import SwiftUI
import UniformTypeIdentifiers

/// Debug aid: renders ambient mode offscreen (`ImageRenderer`), including the Metal glass,
/// which is composed as an image. Driven by env vars from the app's snapshot hook:
/// `ORBIT_AMBIENT_LAYOUT=editorial|instrument`, `ORBIT_AMBIENT_IMAGE=carina|aurora`,
/// `ORBIT_AMBIENT_TIME=22:31`, `ORBIT_AMBIENT_ITEM=0`, `ORBIT_AMBIENT_NIGHT=1`, `ORBIT_AMBIENT_CONTROLS=1`.
@MainActor
public enum AmbientSnapshot {
    public static func prepare(_ app: AppModel, env: [String: String] = ProcessInfo.processInfo.environment) async {
        let ambient = app.ambient!
        if let l = env["ORBIT_AMBIENT_LAYOUT"].flatMap(AmbientLayout.init(rawValue:)) { ambient.settings.layout = l }
        ambient.start(maxDim: 3024)
        await ambient.refreshFeed()
        try? await Task.sleep(for: .seconds(1.5))   // let the rotation load settle first
        let image = env["ORBIT_AMBIENT_IMAGE"] ?? "carina"
        ambient.useBundled(id: image == "aurora" || image == "earth" ? "aurora" : image)
        ambient.frozen = true
        ambient.forcedNight = env["ORBIT_AMBIENT_NIGHT"] == "1"
        ambient.show(index: Int(env["ORBIT_AMBIENT_ITEM"] ?? "") ?? 0, progress: 0.45)
        if env["ORBIT_AMBIENT_CONTROLS"] == "1" { ambient.controlsVisible = true }
    }

    public static func fixedDate(_ env: [String: String] = ProcessInfo.processInfo.environment) -> Date? {
        guard let t = env["ORBIT_AMBIENT_TIME"] else { return nil }
        let parts = t.split(separator: ":").compactMap { Int($0) }
        guard parts.count == 2 else { return nil }
        return Calendar.current.date(bySettingHour: parts[0], minute: parts[1], second: 0, of: Date())
    }

    public static func render(_ app: AppModel, size: CGSize, scale: CGFloat = 2, date: Date? = nil) -> CGImage? {
        let view = AmbientView(fixedDate: date ?? fixedDate() ?? Date(), reduceMotion: true)
            .environment(app)
            .frame(width: size.width, height: size.height)
            .environment(\.displayScale, scale)
        let r = ImageRenderer(content: view)
        r.scale = scale
        r.proposedSize = ProposedViewSize(size)
        return r.cgImage
    }

    @discardableResult
    public static func write(_ image: CGImage, to url: URL) -> Bool {
        guard let dest = CGImageDestinationCreateWithURL(url as CFURL, UTType.png.identifier as CFString, 1, nil) else { return false }
        CGImageDestinationAddImage(dest, image, nil)
        return CGImageDestinationFinalize(dest)
    }
}
