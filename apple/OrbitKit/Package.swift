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
// Linking the Rust core (phase 2)
// -------------------------------
// When `apple/OrbitCore.xcframework` (built from `crates/orbit-ffi`) and the UniFFI
// generated `orbit_ffi.swift` exist, enable the two targets below and add
// `"OrbitCoreFFI"` to OrbitKit's dependencies. `CoreBackend` is compiled automatically
// once `OrbitCoreFFI` can be imported (`#if canImport(OrbitCoreFFI)`).
//
//   .binaryTarget(name: "orbit_ffiFFI", path: "../OrbitCore.xcframework"),
//   .target(name: "OrbitCoreFFI", dependencies: ["orbit_ffiFFI"],
//           path: "../Generated/OrbitCoreFFI"),   // contains orbit_ffi.swift
//
import PackageDescription

let package = Package(
    name: "OrbitKit",
    platforms: [.macOS(.v15), .iOS(.v18)],
    products: [
        .library(name: "OrbitKit", targets: ["OrbitKit"]),
        .library(name: "OrbitUI", targets: ["OrbitUI"]),
    ],
    targets: [
        .target(
            name: "OrbitKit",
            dependencies: [],
            path: "Sources/OrbitKit"
        ),
        .target(
            name: "OrbitUI",
            dependencies: ["OrbitKit"],
            path: "Sources/OrbitUI",
            resources: [.copy("Topology/Shaders/Topology.metal")]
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
