import CoreGraphics
import CoreImage
import CryptoKit
import Foundation
import ImageIO
import OrbitKit

/// A photo ready for ambient mode: decoded, analysed, with its blurred colour field.
public struct AmbientPhoto: Identifiable, @unchecked Sendable {
    public let meta: NasaImage
    public let image: CGImage
    /// Blurred, saturated, darkened version for the instrument layout (small; it's a blur).
    public let field: CGImage
    public let sample: ImageSample
    /// Downsample of `field` (contrast checks in the instrument layout).
    public let fieldSample: ImageSample
    public let palette: AmbientPalette
    public let bundled: Bool
    public var id: String { meta.id }
    public var aspect: CGFloat { CGFloat(image.width) / CGFloat(max(1, image.height)) }

    /// Builds everything off the main thread.
    public static func make(meta: NasaImage, image: CGImage, bundled: Bool) -> AmbientPhoto {
        let sample = ImageSample(image) ?? .empty
        let palette = AmbientPalette.extract(from: sample) ?? .fallback
        let blurred = field(image) ?? image
        return AmbientPhoto(meta: meta, image: image, field: blurred, sample: sample, fieldSample: ImageSample(blurred) ?? .empty,
                            palette: palette, bundled: bundled)
    }

    /// The mockup's `filter: blur(34px) saturate(1.35) brightness(.62)` on a 1280-px-wide photo.
    static func field(_ image: CGImage) -> CGImage? {
        let targetWidth = 640.0
        let k = min(1, targetWidth / Double(image.width))
        var ci = CIImage(cgImage: image).transformed(by: CGAffineTransform(scaleX: k, y: k))
        let extent = ci.extent
        let radius = 34.0 * Double(extent.width) / 1280.0 * 1.6
        ci = ci.clampedToExtent()
            .applyingFilter("CIGaussianBlur", parameters: [kCIInputRadiusKey: radius])
            .applyingFilter("CIColorControls", parameters: [kCIInputSaturationKey: 1.35])
            .applyingFilter("CIColorMatrix", parameters: [
                "inputRVector": CIVector(x: 0.62, y: 0, z: 0, w: 0),
                "inputGVector": CIVector(x: 0, y: 0.62, z: 0, w: 0),
                "inputBVector": CIVector(x: 0, y: 0, z: 0.62, w: 0),
            ])
            .cropped(to: extent)
        let ctx = CIContext(options: [.cacheIntermediates: false])
        return ctx.createCGImage(ci, from: extent, format: .RGBA8, colorSpace: CGColorSpace(name: CGColorSpace.sRGB))
    }
}

/// Loads NASA images: on-disk cache by sha256 (Caches/dev.orbit.ambient), `nasa.image` from the
/// anchor, and the two bundled sample photos as the offline fallback.
public enum AmbientImageStore {
    /// The bundled photos, in rotation order.
    public static var bundled: [NasaImage] { MockNasaAssets.images }

    public static func bundledURL(_ id: String) -> URL? {
        Bundle.module.url(forResource: id, withExtension: "jpg", subdirectory: "Images")
            ?? Bundle.module.url(forResource: id, withExtension: "jpg")
    }

    /// Lets the mock `nasa` adapter serve the bundled JPEGs.
    public static func registerMockProvider() {
        MockNasaAssets.register { id in bundledURL(id).flatMap { try? Data(contentsOf: $0) } }
    }

    static var cacheDirectory: URL {
        let base = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSTemporaryDirectory())
        let dir = base.appendingPathComponent("dev.orbit.ambient", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    static func cacheURL(sha256: String, maxDim: Int) -> URL {
        cacheDirectory.appendingPathComponent("\(sha256)-\(maxDim).jpg")
    }

    static func sha256Hex(_ data: Data) -> String {
        SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
    }

    /// Decodes (and downsamples to `maxDim`) a JPEG.
    public static func decode(_ data: Data, maxDim: Int) -> CGImage? {
        guard let src = CGImageSourceCreateWithData(data as CFData, nil) else { return nil }
        let opts: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceThumbnailMaxPixelSize: max(256, maxDim),
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceShouldCacheImmediately: true,
        ]
        return CGImageSourceCreateThumbnailAtIndex(src, 0, opts as CFDictionary)
    }

    public static func loadBundled(_ meta: NasaImage, maxDim: Int) -> AmbientPhoto? {
        guard let url = bundledURL(meta.id), let data = try? Data(contentsOf: url), let img = decode(data, maxDim: maxDim) else { return nil }
        return AmbientPhoto.make(meta: meta, image: img, bundled: true)
    }

    /// Cache hit by sha256, else `nasa.image {id, max_dim}` → cache → decode.
    public static func load(_ meta: NasaImage, api: OrbitAPI, maxDim: Int) async throws -> AmbientPhoto {
        if !meta.sha256.isEmpty {
            let url = cacheURL(sha256: meta.sha256, maxDim: maxDim)
            if let data = try? Data(contentsOf: url) {
                let photo: AmbientPhoto? = await Task.detached(priority: .utility) {
                    decode(data, maxDim: maxDim).map { AmbientPhoto.make(meta: meta, image: $0, bundled: false) }
                }.value
                if let photo { return photo }
            }
        }
        let payload = try await api.nasaImage(id: meta.id, maxDim: maxDim)
        guard let data = payload.data, !data.isEmpty else { throw OrbitError(.internal, "nasa.image returned no bytes") }
        let sha = meta.sha256.isEmpty ? sha256Hex(data) : meta.sha256
        try? data.write(to: cacheURL(sha256: sha, maxDim: maxDim), options: .atomic)
        let photo: AmbientPhoto? = await Task.detached(priority: .utility) {
            decode(data, maxDim: maxDim).map { AmbientPhoto.make(meta: meta, image: $0, bundled: false) }
        }.value
        guard let photo else { throw OrbitError(.internal, "could not decode image \(meta.id)") }
        return photo
    }

    /// Keeps the cache to the newest `keep` files.
    static func prune(keep: Int = 24) {
        let fm = FileManager.default
        guard let files = try? fm.contentsOfDirectory(at: cacheDirectory, includingPropertiesForKeys: [.contentModificationDateKey]) else { return }
        let sorted = files.sorted {
            let a = (try? $0.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate) ?? .distantPast
            let b = (try? $1.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate) ?? .distantPast
            return a > b
        }
        for f in sorted.dropFirst(keep) { try? fm.removeItem(at: f) }
    }
}
