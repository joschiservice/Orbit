import CoreGraphics
import CoreText
import Foundation
import Metal
import OrbitKit
#if os(macOS)
import AppKit
#else
import UIKit
#endif

/// Typography of the glass clock: heavy SF Pro Rounded with tabular digits, measured with
/// CoreText so the SwiftUI frame and the rendered mask agree to the pixel.
struct GlassClockMetrics: Hashable {
    let text: String
    let fontSize: CGFloat
    /// Text box: advance width × cap height (stable across minutes thanks to tabular digits).
    let textSize: CGSize
    /// Room around the text for the bevel blur and the contact shadow.
    let pad: CGFloat
    var size: CGSize { CGSize(width: textSize.width + pad * 2, height: textSize.height + pad * 2) }

    static func tracking(_ fontSize: CGFloat) -> CGFloat { -0.018 * fontSize }

    init(text: String, fontSize: CGFloat) {
        self.text = text
        self.fontSize = fontSize
        let font = Self.font(fontSize)
        let line = CTLineCreateWithAttributedString(Self.attributed(text, font: font))
        let width = CTLineGetTypographicBounds(line, nil, nil, nil)
        // The trailing tracking after the last glyph isn't part of the visible box.
        textSize = CGSize(width: ceil(width + Self.tracking(fontSize)), height: ceil(CTFontGetCapHeight(font)))
        pad = ceil(fontSize * 0.2)
    }

    static func font(_ size: CGFloat) -> CTFont {
        #if os(macOS)
        let base = NSFont.systemFont(ofSize: size, weight: .heavy)
        let desc = base.fontDescriptor.withDesign(.rounded) ?? base.fontDescriptor
        let font: CTFont = NSFont(descriptor: desc, size: size) ?? base
        #else
        let base = UIFont.systemFont(ofSize: size, weight: .heavy)
        let desc = base.fontDescriptor.withDesign(.rounded) ?? base.fontDescriptor
        let font: CTFont = UIFont(descriptor: desc, size: size)
        #endif
        let mono = CTFontDescriptorCreateCopyWithFeature(CTFontCopyFontDescriptor(font),
                                                         kNumberSpacingType as CFNumber, kMonospacedNumbersSelector as CFNumber)
        return CTFontCreateWithFontDescriptor(mono, size, nil)
    }

    static func attributed(_ text: String, font: CTFont) -> CFAttributedString {
        let attrs: [CFString: Any] = [
            kCTFontAttributeName: font,
            kCTKernAttributeName: tracking(CTFontGetSize(font)) as CFNumber,
            kCTForegroundColorAttributeName: CGColor(gray: 1, alpha: 1),
        ]
        return CFAttributedStringCreate(nil, text as CFString, attrs as CFDictionary)
    }

    /// Anti-aliased coverage of the text, `scale` pixels per point, origin top-left.
    func coverage(scale: CGFloat) -> (width: Int, height: Int, bytes: [UInt8])? {
        let w = Int((size.width * scale).rounded(.up)), h = Int((size.height * scale).rounded(.up))
        guard w > 0, h > 0 else { return nil }
        var bytes = [UInt8](repeating: 0, count: w * h)
        let font = Self.font(fontSize * scale)
        let line = CTLineCreateWithAttributedString(Self.attributed(text, font: font))
        let ok: Bool = bytes.withUnsafeMutableBytes { buf in
            guard let ctx = CGContext(data: buf.baseAddress, width: w, height: h, bitsPerComponent: 8, bytesPerRow: w,
                                      space: CGColorSpaceCreateDeviceGray(), bitmapInfo: CGImageAlphaInfo.none.rawValue) else { return false }
            ctx.setAllowsFontSmoothing(false)
            ctx.setShouldAntialias(true)
            // CG is y-up: baseline sits `pad` above the bottom of the box.
            ctx.textPosition = CGPoint(x: pad * scale, y: pad * scale)
            CTLineDraw(line, ctx)
            return true
        }
        return ok ? (w, h, bytes) : nil
    }
}

/// What the glass sits on, in the ambient view's coordinate space (points).
struct GlassBackdrop {
    var image: CGImage
    /// Where the whole image is drawn (aspect-filled, drifted); may extend past the screen.
    var rect: CGRect
}

/// Look of the glass for the current photo.
struct GlassStyle: Hashable {
    /// Inner tint (adaptive: darker on bright photos, a faint frost on dark ones).
    var tint: RGB
    var tintAmount: Double
    /// Contact shadow colour (the photo's deep colour) and opacity.
    var shadow: RGB
    var shadowOpacity: Double
    /// Fresnel rim / caustic colour.
    var rim: RGB
    var exposure: Double
    /// Fresnel rim and flat-face sheen strength (raised on very dark photos for legibility).
    var rimStrength: Double = 0.9
    var sheen: Double = 0.018

    /// Picks tint and exposure from the luminance of the photo behind the clock.
    static func adaptive(palette: AmbientPalette, backdropLuminance lum: Double) -> GlassStyle {
        let t = min(1, max(0, (lum - 0.06) / 0.42))           // 0 = dark backdrop, 1 = bright
        let t2 = t * t * (3 - 2 * t)
        let frost = RGB(0.96, 0.96, 0.98)
        // Mid-dark photos: clear glass with a multiplicative lift (frost reads as plastic). Near-black
        // photos: a faint accent-tinted frost, a stronger rim and sheen so the digits stay legible.
        let dark = 1 - min(1, max(0, lum / 0.06))
        let darkFrost = RGB(1, 1, 1).mix(palette.accent, 0.3)
        let tint = dark > 0 ? darkFrost : frost.mix(palette.deep, t2)
        return GlassStyle(tint: tint, tintAmount: 0.3 * t2 * t2 + 0.11 * dark,
                          shadow: palette.deep.scaled(0.7), shadowOpacity: 0.6 + 0.25 * t2,
                          rim: RGB(1, 1, 1).mix(palette.accent, 0.2),
                          exposure: 1.12 - 0.2 * t2,
                          rimStrength: 0.9 + 0.6 * dark, sheen: 0.018 + 0.05 * dark)
    }
}

/// Renders glass glyphs offscreen with Metal and returns a premultiplied CGImage, so the result
/// composes like any SwiftUI image (and shows up in `ImageRenderer` snapshots). Redrawn only when
/// the minute, the size or the backdrop position changes.
@MainActor
final class GlassRenderer {
    static let shared: GlassRenderer? = {
        guard ProcessInfo.processInfo.environment["ORBIT_NO_METAL_GLASS"] != "1" else { return nil }
        return try? GlassRenderer()
    }()

    private let device: MTLDevice
    private let queue: MTLCommandQueue
    private let pipeline: MTLRenderPipelineState
    private let blur: MTLComputePipelineState

    private var backdropKey: ObjectIdentifier?
    private var backdropImage: CGImage?
    private var backdropTexture: MTLTexture?

    private struct MaskKey: Hashable { var metrics: GlassClockMetrics; var scale: CGFloat }
    private var maskKey: MaskKey?
    private var maskTextures: (coverage: MTLTexture, small: MTLTexture, large: MTLTexture)?
    private var output: MTLTexture?

    struct Uniforms {
        var size: SIMD4<Float>
        var backdropMap: SIMD4<Float>
        var tint: SIMD4<Float>
        var deep: SIMD4<Float>
        var rimColor: SIMD4<Float>
        var params: SIMD4<Float>
        var params2: SIMD4<Float>
        var center: SIMD4<Float>
        var scrimMap: SIMD4<Float>
        var scrimA: SIMD4<Float>
        var scrimB: SIMD4<Float>
        var scrimColor: SIMD4<Float>
    }

    struct BlurParams {
        var direction: SIMD2<Float>
        var sigma: Float
        var radius: Int32
    }

    init() throws {
        guard let device = MTLCreateSystemDefaultDevice(), let queue = device.makeCommandQueue() else {
            throw OrbitError(.unavailable, "Metal is not available")
        }
        self.device = device
        self.queue = queue
        let url = Bundle.module.url(forResource: "Glass", withExtension: "metal")
            ?? Bundle.module.url(forResource: "Glass", withExtension: "metal", subdirectory: "Shaders")
        guard let url, let source = try? String(contentsOf: url, encoding: .utf8) else {
            throw OrbitError(.internal, "Glass.metal missing from bundle")
        }
        let opts = MTLCompileOptions()
        opts.mathMode = .fast
        let lib = try device.makeLibrary(source: source, options: opts)
        let desc = MTLRenderPipelineDescriptor()
        desc.vertexFunction = lib.makeFunction(name: "glass_vertex")
        desc.fragmentFunction = lib.makeFunction(name: "glass_fragment")
        desc.colorAttachments[0].pixelFormat = .bgra8Unorm
        pipeline = try device.makeRenderPipelineState(descriptor: desc)
        guard let fn = lib.makeFunction(name: "glass_blur") else { throw OrbitError(.internal, "glass_blur missing") }
        blur = try device.makeComputePipelineState(function: fn)
    }

    /// - Parameters:
    ///   - origin: top-left of the glass image in the backdrop's coordinate space (points).
    func render(metrics: GlassClockMetrics, scale: CGFloat, origin: CGPoint, backdrop: GlassBackdrop, style: GlassStyle,
                scrim: ScrimSpec? = nil, screen: CGSize = .zero) -> CGImage? {
        guard let bd = backdropTexture(for: backdrop.image), let mask = masks(metrics, scale) else { return nil }
        let w = mask.coverage.width, h = mask.coverage.height
        if output == nil || output!.width != w || output!.height != h {
            let d = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .bgra8Unorm, width: w, height: h, mipmapped: false)
            d.usage = [.renderTarget, .shaderRead]
            d.storageMode = .shared
            output = device.makeTexture(descriptor: d)
        }
        guard let out = output, let cmd = queue.makeCommandBuffer() else { return nil }

        let s = Float(scale)
        let r = backdrop.rect
        let map = SIMD4<Float>(Float(1 / (scale * r.width)), Float(1 / (scale * r.height)),
                               Float((origin.x - r.minX) / r.width), Float((origin.y - r.minY) / r.height))
        let fs = Float(metrics.fontSize) * s
        var u = Uniforms(
            size: SIMD4(Float(w), Float(h), 1 / Float(w), 1 / Float(h)),
            backdropMap: map,
            tint: SIMD4(Float(style.tint.r), Float(style.tint.g), Float(style.tint.b), Float(style.tintAmount)),
            deep: SIMD4(Float(style.shadow.r), Float(style.shadow.g), Float(style.shadow.b), Float(style.shadowOpacity)),
            rimColor: SIMD4(Float(style.rim.r), Float(style.rim.g), Float(style.rim.b), Float(style.exposure)),
            // refraction px, normal scale px, specular, rim
            params: SIMD4(fs * 0.15, fs * 0.05, 1.0, Float(style.rimStrength)),
            // dispersion, shadow offset (px), magnify
            params2: SIMD4(0.16, fs * 0.018, fs * 0.035, 0.07),
            center: SIMD4(Float(w) / 2, Float(h) / 2, Float(style.sheen), 0),
            scrimMap: .zero, scrimA: .zero, scrimB: .zero, scrimColor: .zero)
        if let sc = scrim, screen.width > 0, screen.height > 0 {
            u.scrimMap = SIMD4(Float(1 / (scale * screen.width)), Float(1 / (scale * screen.height)),
                               Float(origin.x / screen.width), Float(origin.y / screen.height))
            u.scrimA = SIMD4(Float(sc.left0), Float(sc.leftMid), Float(sc.leftMidX), Float(sc.leftEndX))
            u.scrimB = SIMD4(Float(sc.bottom0), Float(sc.bottomEnd), 1, 0)
            u.scrimColor = SIMD4(Float(sc.color.r), Float(sc.color.g), Float(sc.color.b), 1)
        }

        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = out
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        pass.colorAttachments[0].clearColor = MTLClearColor(red: 0, green: 0, blue: 0, alpha: 0)
        guard let enc = cmd.makeRenderCommandEncoder(descriptor: pass) else { return nil }
        enc.setRenderPipelineState(pipeline)
        enc.setFragmentTexture(mask.coverage, index: 0)
        enc.setFragmentTexture(mask.small, index: 1)
        enc.setFragmentTexture(mask.large, index: 2)
        enc.setFragmentTexture(bd, index: 3)
        enc.setFragmentBytes(&u, length: MemoryLayout<Uniforms>.stride, index: 0)
        enc.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3)
        enc.endEncoding()
        cmd.commit()
        cmd.waitUntilCompleted()

        var bytes = [UInt8](repeating: 0, count: w * h * 4)
        out.getBytes(&bytes, bytesPerRow: w * 4, from: MTLRegionMake2D(0, 0, w, h), mipmapLevel: 0)
        guard let provider = CGDataProvider(data: Data(bytes) as CFData) else { return nil }
        return CGImage(width: w, height: h, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: w * 4,
                       space: CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB(),
                       bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue),
                       provider: provider, decode: nil, shouldInterpolate: true, intent: .defaultIntent)
    }

    private func backdropTexture(for image: CGImage) -> MTLTexture? {
        let key = ObjectIdentifier(image)
        if key == backdropKey, let t = backdropTexture { return t }
        // Draw into a known RGBA8 sRGB layout (MTKTextureLoader mis-maps channels of RGBX JPEG thumbnails).
        let w = image.width, h = image.height
        var bytes = [UInt8](repeating: 0, count: w * h * 4)
        let ok: Bool = bytes.withUnsafeMutableBytes { buf in
            guard let ctx = CGContext(data: buf.baseAddress, width: w, height: h, bitsPerComponent: 8, bytesPerRow: w * 4,
                                      space: CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB(),
                                      bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else { return false }
            ctx.draw(image, in: CGRect(x: 0, y: 0, width: w, height: h))
            return true
        }
        let d = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: .rgba8Unorm, width: w, height: h, mipmapped: false)
        d.usage = [.shaderRead]
        d.storageMode = .shared
        guard ok, let t = device.makeTexture(descriptor: d) else { return nil }
        bytes.withUnsafeBytes { t.replace(region: MTLRegionMake2D(0, 0, w, h), mipmapLevel: 0, withBytes: $0.baseAddress!, bytesPerRow: w * 4) }
        backdropKey = key
        backdropImage = image   // keep alive so the identifier stays unique
        backdropTexture = t
        return t
    }

    private func masks(_ metrics: GlassClockMetrics, _ scale: CGFloat) -> (coverage: MTLTexture, small: MTLTexture, large: MTLTexture)? {
        let key = MaskKey(metrics: metrics, scale: scale)
        if key == maskKey, let m = maskTextures { return m }
        guard let cov = metrics.coverage(scale: scale) else { return nil }
        let w = cov.width, h = cov.height
        func tex(_ format: MTLPixelFormat) -> MTLTexture? {
            let d = MTLTextureDescriptor.texture2DDescriptor(pixelFormat: format, width: w, height: h, mipmapped: false)
            d.usage = [.shaderRead, .shaderWrite]
            d.storageMode = format == .r8Unorm ? .shared : .private
            return device.makeTexture(descriptor: d)
        }
        guard let coverage = tex(.r8Unorm), let tmp = tex(.r16Float), let small = tex(.r16Float), let large = tex(.r16Float),
              let cmd = queue.makeCommandBuffer() else { return nil }
        cov.bytes.withUnsafeBytes { coverage.replace(region: MTLRegionMake2D(0, 0, w, h), mipmapLevel: 0, withBytes: $0.baseAddress!, bytesPerRow: w) }

        let fontPx = Float(metrics.fontSize * scale)
        func gaussian(_ src: MTLTexture, _ dst: MTLTexture, sigma: Float) {
            for (from, to, dir) in [(src, tmp, SIMD2<Float>(1, 0)), (tmp, dst, SIMD2<Float>(0, 1))] {
                guard let enc = cmd.makeComputeCommandEncoder() else { return }
                var p = BlurParams(direction: dir, sigma: sigma, radius: Int32(min(160, (sigma * 3).rounded(.up))))
                enc.setComputePipelineState(blur)
                enc.setTexture(from, index: 0)
                enc.setTexture(to, index: 1)
                enc.setBytes(&p, length: MemoryLayout<BlurParams>.stride, index: 0)
                let tg = MTLSize(width: 16, height: 16, depth: 1)
                enc.dispatchThreadgroups(MTLSize(width: (w + 15) / 16, height: (h + 15) / 16, depth: 1), threadsPerThreadgroup: tg)
                enc.endEncoding()
            }
        }
        gaussian(coverage, small, sigma: max(1.5, fontPx * 0.028))
        gaussian(coverage, large, sigma: max(3, fontPx * 0.075))
        cmd.commit()
        cmd.waitUntilCompleted()
        maskKey = key
        maskTextures = (coverage, small, large)
        return maskTextures
    }
}
