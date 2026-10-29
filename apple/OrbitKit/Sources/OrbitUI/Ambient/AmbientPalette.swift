import CoreGraphics
import Foundation
import SwiftUI

/// An sRGB colour with 0…1 components (plain value type: testable, Sendable, animatable via `Color`).
public struct RGB: Hashable, Sendable {
    public var r: Double, g: Double, b: Double
    public init(_ r: Double, _ g: Double, _ b: Double) { self.r = r; self.g = g; self.b = b }
    public init(hex: UInt32) {
        self.init(Double((hex >> 16) & 0xff) / 255, Double((hex >> 8) & 0xff) / 255, Double(hex & 0xff) / 255)
    }

    public var color: Color { Color(.sRGB, red: r, green: g, blue: b, opacity: 1) }
    public var hex: String { String(format: "#%02x%02x%02x", Int((r * 255).rounded()), Int((g * 255).rounded()), Int((b * 255).rounded())) }

    /// `(h, s, l)` in 0…1 (same formula as the mockup's JS).
    public var hsl: (h: Double, s: Double, l: Double) {
        let mx = max(r, g, b), mn = min(r, g, b), l = (mx + mn) / 2
        if mx == mn { return (0, 0, l) }
        let d = mx - mn
        let s = l > 0.5 ? d / (2 - mx - mn) : d / (mx + mn)
        var h: Double
        if mx == r { h = (g - b) / d + (g < b ? 6 : 0) } else if mx == g { h = (b - r) / d + 2 } else { h = (r - g) / d + 4 }
        h /= 6
        return (h, s, l)
    }

    public init(h: Double, s: Double, l: Double) {
        func f(_ n: Double) -> Double {
            let k = (n + h * 12).truncatingRemainder(dividingBy: 12)
            let a = s * min(l, 1 - l)
            return l - a * max(-1, min(k - 3, 9 - k, 1))
        }
        self.init(f(0), f(8), f(4))
    }

    /// WCAG relative luminance.
    public var luminance: Double {
        func lin(_ c: Double) -> Double { c <= 0.04045 ? c / 12.92 : pow((c + 0.055) / 1.055, 2.4) }
        return 0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
    }

    public func mix(_ o: RGB, _ t: Double) -> RGB { RGB(r + (o.r - r) * t, g + (o.g - g) * t, b + (o.b - b) * t) }
    public func scaled(_ k: Double) -> RGB { RGB(r * k, g * k, b * k) }

    /// WCAG contrast ratio between two colours.
    public static func contrast(_ a: RGB, _ b: RGB) -> Double {
        let la = a.luminance, lb = b.luminance
        return (max(la, lb) + 0.05) / (min(la, lb) + 0.05)
    }

    public static let paper = RGB(hex: 0xf4f1ea)
}

/// Colours taken from the current photo: `accent` (dominant vivid hue, normalised to a readable
/// tone), `deep` (the darkest pixels, for scrims and shadows) and `mid` (the dominant hue at its
/// natural lightness).
public struct AmbientPalette: Hashable, Sendable {
    public var accent: RGB
    public var deep: RGB
    public var mid: RGB

    public init(accent: RGB, deep: RGB, mid: RGB) { self.accent = accent; self.deep = deep; self.mid = mid }

    public static let fallback = AmbientPalette(accent: RGB(hex: 0xe8a462), deep: RGB(hex: 0x1b1009), mid: RGB(hex: 0xb8743a))

    /// Port of the mockup's `palette()`: a saturation-weighted hue histogram (12 bins) over a
    /// 64×40 downsample, counting pixels with S > .35 and .25 < L < .85 (weight = S).
    /// accent = dominant hue at S ≥ .62, L = .68; deep = mean of pixels with L < .14, × 0.8.
    public static func extract(from sample: ImageSample) -> AmbientPalette? {
        struct Bin { var w = 0.0, h = 0.0, s = 0.0, l = 0.0 }
        var bins = [Bin](repeating: Bin(), count: 12)
        var dark = (r: 0.0, g: 0.0, b: 0.0, n: 0)
        for p in sample.pixels {
            let (h, s, l) = p.hsl
            if l < 0.14 { dark.r += p.r; dark.g += p.g; dark.b += p.b; dark.n += 1 }
            if s > 0.35 && l > 0.25 && l < 0.85 {
                let i = Int(floor(h * 12)) % 12
                bins[i].w += s; bins[i].h += h * s; bins[i].s += s * s; bins[i].l += l * s
            }
        }
        guard let top = bins.max(by: { $0.w < $1.w }), top.w > 0, dark.n > 0 else { return nil }
        let h = top.h / top.w, s = top.s / top.w, l = top.l / top.w
        let n = Double(dark.n)
        // The JS rounds each channel to 8 bits; keep that so tests and the mockup agree.
        func q(_ v: Double) -> Double { (v * 255).rounded() / 255 }
        let deep = RGB(q(dark.r / n * 0.8), q(dark.g / n * 0.8), q(dark.b / n * 0.8))
        return AmbientPalette(accent: RGB(h: h, s: max(s, 0.62), l: 0.68), deep: deep, mid: RGB(h: h, s: s, l: min(l, 0.45)))
    }

    public static func extract(from image: CGImage) -> AmbientPalette? {
        ImageSample(image).flatMap(extract(from:))
    }
}

/// A small sRGB downsample of an image (default 64×40, like the mockup's canvas), also used
/// for luminance checks behind text.
public struct ImageSample: Sendable {
    public let width: Int
    public let height: Int
    public let pixels: [RGB]

    public init(width: Int, height: Int, pixels: [RGB]) { self.width = width; self.height = height; self.pixels = pixels }
    public static let empty = ImageSample(width: 1, height: 1, pixels: [RGB(0.05, 0.05, 0.06)])

    public init?(_ image: CGImage, width: Int = 64, height: Int = 40) {
        var bytes = [UInt8](repeating: 0, count: width * height * 4)
        let ok: Bool = bytes.withUnsafeMutableBytes { buf in
            guard let ctx = CGContext(data: buf.baseAddress, width: width, height: height, bitsPerComponent: 8, bytesPerRow: width * 4,
                                      space: CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB(),
                                      bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue) else { return false }
            ctx.interpolationQuality = .high
            ctx.draw(image, in: CGRect(x: 0, y: 0, width: width, height: height))
            return true
        }
        guard ok else { return nil }
        self.width = width
        self.height = height
        var px: [RGB] = []
        px.reserveCapacity(width * height)
        for i in stride(from: 0, to: bytes.count, by: 4) {
            px.append(RGB(Double(bytes[i]) / 255, Double(bytes[i + 1]) / 255, Double(bytes[i + 2]) / 255))
        }
        pixels = px
    }

    /// Mean colour inside a unit rect (origin top-left, like the image).
    public func mean(in unit: CGRect) -> RGB {
        let x0 = max(0, min(width - 1, Int(unit.minX * Double(width))))
        let x1 = max(x0 + 1, min(width, Int((unit.maxX * Double(width)).rounded(.up))))
        let y0 = max(0, min(height - 1, Int(unit.minY * Double(height))))
        let y1 = max(y0 + 1, min(height, Int((unit.maxY * Double(height)).rounded(.up))))
        var acc = RGB(0, 0, 0), n = 0.0
        for y in y0..<y1 { for x in x0..<x1 {
            let p = pixels[y * width + x]
            acc.r += p.r; acc.g += p.g; acc.b += p.b; n += 1
        } }
        return n > 0 ? acc.scaled(1 / n) : acc
    }

    /// Luminance at the 75th percentile inside a rect: text must stay legible on the brighter
    /// parts too, without letting point highlights (stars) dominate.
    public func brightLuminance(in unit: CGRect, percentile: Double = 0.75) -> Double {
        let x0 = max(0, min(width - 1, Int(unit.minX * Double(width))))
        let x1 = max(x0 + 1, min(width, Int((unit.maxX * Double(width)).rounded(.up))))
        let y0 = max(0, min(height - 1, Int(unit.minY * Double(height))))
        let y1 = max(y0 + 1, min(height, Int((unit.maxY * Double(height)).rounded(.up))))
        var lums: [Double] = []
        for y in y0..<y1 { for x in x0..<x1 { lums.append(pixels[y * width + x].luminance) } }
        lums.sort()
        guard !lums.isEmpty else { return 0 }
        return lums[min(lums.count - 1, Int(Double(lums.count) * percentile))]
    }
}

/// Contrast checks for text drawn on the photo through a scrim of the palette's deep colour.
public enum AmbientContrast {
    /// WCAG AA for body text.
    public static let target = 4.5

    /// The smallest scrim opacity (0…1) of `deep` over a background with relative luminance
    /// `bgLuminance` that gives `text` at least `target` contrast. Works in linear light.
    public static func requiredScrim(text: RGB = .paper, deep: RGB, bgLuminance: Double, target: Double = target) -> Double {
        let maxBg = (text.luminance + 0.05) / target - 0.05
        if bgLuminance <= maxBg { return 0 }
        let ld = deep.luminance
        guard bgLuminance > ld else { return 1 }
        // Linear blend approximation: L = bg·(1-a) + deep·a.
        return min(1, max(0, (bgLuminance - maxBg) / (bgLuminance - ld)))
    }
}
