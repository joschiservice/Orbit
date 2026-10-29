// swift-tools-version: 6.0
//
// OrbitKit: everything the Orbit Apple apps share.
//
// * `OrbitKit`  – Codable models mirroring `orbit-core` serde JSON, the `OrbitBackend`
//                 abstraction, `MockBackend`, `CoreBackend` (UniFFI adapter), the typed
//                 `OrbitAPI`, app-group helpers and the widget snapshot. No UI; linked by
//                 the share and widget extensions too.
// * `OrbitUI`   – `AppModel` state, the Metal topology renderer, and all SwiftUI screens.
//
// Rust core
// ---------
// `scripts/build-xcframework.sh` produces (gitignored):
//   apple/OrbitCore.xcframework            static liborbit_ffi.a + `orbit_ffiFFI` C module
//   apple/Generated/OrbitCoreFFI/OrbitCoreFFI.swift   UniFFI Swift bindings
// When both exist, the `orbit_ffiFFI` binary target and the `OrbitCoreFFI` Swift target
// are added and OrbitKit links them: `CoreBackend` compiles (`#if canImport(OrbitCoreFFI)`)
// and becomes the default backend. Without them everything builds against the mock.
// (SwiftPM only allows paths inside the package, so `Core/` holds symlinks to both.)
import Foundation
import PackageDescription

let packageDir = Context.packageDirectory
let coreXCFramework = packageDir + "/Core/OrbitCore.xcframework"
let coreSwift = packageDir + "/Core/OrbitCoreFFI/OrbitCoreFFI.swift"
let hasCore = FileManager.default.fileExists(atPath: coreXCFramework + "/Info.plist")
    && FileManager.default.fileExists(atPath: coreSwift)

var orbitKitDeps: [Target.Dependency] = []
var coreTargets: [Target] = []
if hasCore {
    orbitKitDeps.append("OrbitCoreFFI")
    coreTargets = [
        .binaryTarget(name: "orbit_ffiFFI", path: "Core/OrbitCore.xcframework"),
        .target(
            name: "OrbitCoreFFI",
            dependencies: ["orbit_ffiFFI"],
            path: "Core/OrbitCoreFFI",
            // Generated code; not Swift 6 strict-concurrency clean.
            swiftSettings: [.swiftLanguageMode(.v5)],
            linkerSettings: [.linkedLibrary("resolv"), .linkedFramework("Security"), .linkedFramework("SystemConfiguration")]
        ),
    ]
}

let package = Package(
    name: "OrbitKit",
    platforms: [.macOS(.v15), .iOS(.v18)],
    products: [
        .library(name: "OrbitKit", targets: ["OrbitKit"]),
        .library(name: "OrbitUI", targets: ["OrbitUI"]),
    ],
    targets: coreTargets + [
        .target(
            name: "OrbitKit",
            dependencies: orbitKitDeps,
            path: "Sources/OrbitKit"
        ),
        .target(
            name: "OrbitUI",
            dependencies: ["OrbitKit"],
            path: "Sources/OrbitUI",
            resources: [
                .copy("Topology/Shaders/Topology.metal"),
                .copy("Ambient/Shaders/Glass.metal"),
                .copy("Ambient/Images"),
            ]
        ),
        .testTarget(
            name: "OrbitKitTests",
            dependencies: ["OrbitKit", "OrbitUI"],
            path: "Tests/OrbitKitTests",
            resources: [.copy("Fixtures")]
        ),
    ],
    swiftLanguageModes: [.v6]
)
