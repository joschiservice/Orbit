#if os(macOS)
import AppKit
import ImageIO
import UniformTypeIdentifiers

/// Debug aid: renders a window (including the Metal topology and its labels) to a PNG
/// without needing Screen Recording permission. Used via `ORBIT_SNAPSHOT=/path.png`.
@MainActor
public enum DebugSnapshot {
    public static func capture(_ window: NSWindow, to url: URL) -> Bool {
        guard let content = window.contentView else { return false }
        let bounds = content.bounds
        guard let rep = content.bitmapImageRepForCachingDisplay(in: bounds) else { return false }
        // Labels are composited below from the live layout; keep them out of the cached
        // chrome so they don't appear twice.
        let topo = allSubviews(content).compactMap { $0 as? TopologyMTKView }
        topo.forEach { $0.coordinator?.labelHost.isHidden = true }
        content.cacheDisplay(in: bounds, to: rep)
        topo.forEach { $0.coordinator?.labelHost.isHidden = false }
        guard let base = rep.cgImage else { return false }
        let scale = CGFloat(base.width) / bounds.width
        let w = base.width, h = base.height
        guard let ctx = CGContext(data: nil, width: w, height: h, bitsPerComponent: 8, bytesPerRow: 0,
                                  space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)
        else { return false }
        ctx.setFillColor(CGColor(red: 0.047, green: 0.051, blue: 0.067, alpha: 1))
        ctx.fill(CGRect(x: 0, y: 0, width: w, height: h))
        for v in allSubviews(content).compactMap({ $0 as? TopologyMTKView }) {
            guard let c = v.coordinator, let r = c.renderer else { continue }
            let frame = v.convert(v.bounds, to: content)
            // AppKit content view is not flipped: y from bottom.
            let rect = CGRect(x: frame.minX * scale, y: (bounds.height - frame.maxY) * scale,
                              width: frame.width * scale, height: frame.height * scale)
            if let img = r.snapshot(size: SIMD2(Float(frame.width), Float(frame.height)), scale: Int(scale.rounded()),
                                    warmupSeconds: 2.5) {
                ctx.saveGState()
                ctx.clip(to: rect)
                ctx.draw(img, in: rect)
                ctx.restoreGState()
            }
            c.layoutLabels(r)
            ctx.saveGState()
            ctx.translateBy(x: rect.minX, y: rect.maxY)
            ctx.scaleBy(x: scale, y: -scale)
            c.labelHost.render(in: ctx)
            ctx.restoreGState()
        }
        // SwiftUI chrome on top; `lighten` lets the (black) Metal placeholder show the render.
        ctx.setBlendMode(.lighten)
        ctx.draw(base, in: CGRect(x: 0, y: 0, width: w, height: h))
        guard let out = ctx.makeImage(),
              let dest = CGImageDestinationCreateWithURL(url as CFURL, UTType.png.identifier as CFString, 1, nil) else { return false }
        CGImageDestinationAddImage(dest, out, nil)
        return CGImageDestinationFinalize(dest)
    }

    private static func allSubviews(_ v: NSView) -> [NSView] { [v] + v.subviews.flatMap(allSubviews) }
}
#endif
