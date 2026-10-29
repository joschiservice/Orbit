import CoreGraphics
import Foundation
import ImageIO
import Testing
@testable import OrbitUI

func fixtureImage(_ name: String) throws -> CGImage {
    let url = try #require(Bundle.module.url(forResource: name, withExtension: "jpg", subdirectory: "Fixtures"))
    let src = try #require(CGImageSourceCreateWithURL(url as CFURL, nil))
    return try #require(CGImageSourceCreateImageAtIndex(src, 0, nil))
}

@Suite("Ambient palette (port of the mockup's palette())")
struct AmbientPaletteTests {
    private func hueDegrees(_ c: RGB) -> Double { c.hsl.h * 360 }

    @Test func carinaPicksAmber() throws {
        let p = try #require(AmbientPalette.extract(from: try fixtureImage("carina")))
        let h = hueDegrees(p.accent)
        // The warm 0–30° bin wins clearly over the blue sky (hue ≈ 17°, #e0977b).
        #expect((10...40).contains(h), "accent \(p.accent.hex) hue \(h)° should be warm amber")
        #expect(abs(p.accent.hsl.l - 0.68) < 0.01)
        #expect(p.accent.hsl.s >= 0.615)
        // Deep is a very dark, warm-ish colour (scaled by 0.8 from pixels with L < .14).
        #expect(p.deep.hsl.l < 0.12)
        #expect(p.mid.hsl.l <= 0.4501)
    }

    @Test func auroraPicksGreen() throws {
        let p = try #require(AmbientPalette.extract(from: try fixtureImage("earth")))
        let h = hueDegrees(p.accent)
        #expect((90...160).contains(h), "accent \(p.accent.hex) hue \(h)° should be green")
        #expect(abs(p.accent.hsl.l - 0.68) < 0.01)
        #expect(p.deep.hsl.l < 0.12)
    }

    @Test func greyImageHasNoAccent() throws {
        let px = [RGB](repeating: RGB(0.5, 0.5, 0.5), count: 64 * 40)
        #expect(AmbientPalette.extract(from: ImageSample(width: 64, height: 40, pixels: px)) == nil)
    }

    @Test func hslRoundTrip() {
        for c in [RGB(0.9, 0.6, 0.3), RGB(0.2, 0.8, 0.4), RGB(0.1, 0.2, 0.9)] {
            let (h, s, l) = c.hsl
            let back = RGB(h: h, s: s, l: l)
            #expect(abs(back.r - c.r) < 1e-9 && abs(back.g - c.g) < 1e-9 && abs(back.b - c.b) < 1e-9)
        }
    }

    @Test func scrimMeetsContrastTarget() {
        let deep = RGB(hex: 0x1b1009)
        // Dark background: no scrim needed.
        #expect(AmbientContrast.requiredScrim(deep: deep, bgLuminance: 0.05) == 0)
        // Bright background: the scrim brings contrast to ≥ 4.5:1.
        let bg = 0.6
        let a = AmbientContrast.requiredScrim(deep: deep, bgLuminance: bg)
        #expect(a > 0 && a < 1)
        let mixed = bg * (1 - a) + deep.luminance * a
        let ratio = (RGB.paper.luminance + 0.05) / (mixed + 0.05)
        #expect(ratio >= 4.49)
    }
}
