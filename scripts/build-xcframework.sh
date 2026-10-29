#!/usr/bin/env bash
# Builds the Rust core for the Apple app:
#   apple/OrbitCore.xcframework        static liborbit_ffi.a (macOS arm64, iOS arm64, iOS simulator arm64)
#                                      + orbit_ffiFFI.h + module.modulemap
#   apple/Generated/OrbitCoreFFI/      UniFFI Swift bindings (OrbitCoreFFI.swift)
# Both are gitignored build outputs. apple/OrbitKit/Package.swift links them when
# present (otherwise the app falls back to the mock backend).
#
# Usage: scripts/build-xcframework.sh [--debug]   build + link the core
#        scripts/build-xcframework.sh --clean     remove outputs (app uses the mock)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

OUT="$ROOT/apple/OrbitCore.xcframework"
GEN="$ROOT/apple/Generated/OrbitCoreFFI"
WORK="$ROOT/target/xcframework"

# OrbitKit/Package.swift decides at manifest-evaluation time whether the core exists.
# SwiftPM caches evaluated manifests by content, so drop the caches after toggling.
reset_swiftpm() {
  (cd "$ROOT/apple/OrbitKit" && swift package purge-cache >/dev/null 2>&1 || true
   rm -f .build/manifest.pif .build/workspace-state.json)
  touch "$ROOT/apple/OrbitKit/Package.swift"
}

if [[ "${1:-}" == "--clean" ]]; then
  rm -rf "$OUT" "$GEN"
  reset_swiftpm
  echo "removed OrbitCore.xcframework and generated bindings (Xcode: File > Packages > Reset Package Caches)"
  exit 0
fi

PROFILE=release
CARGO_FLAGS=(--release)
if [[ "${1:-}" == "--debug" ]]; then
  PROFILE=debug
  CARGO_FLAGS=()
fi

TARGETS=(aarch64-apple-darwin aarch64-apple-ios aarch64-apple-ios-sim)
export MACOSX_DEPLOYMENT_TARGET=15.0
export IPHONEOS_DEPLOYMENT_TARGET=18.0
# The workspace release profile has `strip = true`; with an explicit `--target` that
# also strips host proc-macro dylibs ("can't find crate for `tokio_macros`").
export CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_STRIP=false

for t in "${TARGETS[@]}"; do
  echo "==> cargo build orbit-ffi ($t, $PROFILE)"
  cargo build -p orbit-ffi --lib "${CARGO_FLAGS[@]}" --target "$t"
done

echo "==> uniffi-bindgen (swift)"
rm -rf "$WORK" && mkdir -p "$WORK/bindings" "$WORK/headers"
cargo run -q -p orbit-ffi --features bindgen --bin uniffi-bindgen -- generate \
  --library "target/aarch64-apple-darwin/$PROFILE/liborbit_ffi.dylib" \
  --language swift \
  --config crates/orbit-ffi/uniffi.toml \
  --out-dir "$WORK/bindings"

cp "$WORK/bindings/orbit_ffiFFI.h" "$WORK/headers/"
cp "$WORK/bindings/orbit_ffiFFI.modulemap" "$WORK/headers/module.modulemap"

mkdir -p "$GEN"
rm -f "$GEN"/*.swift
cp "$WORK/bindings/"*.swift "$GEN/"

echo "==> xcodebuild -create-xcframework"
rm -rf "$OUT"
ARGS=()
for t in "${TARGETS[@]}"; do
  ARGS+=(-library "target/$t/$PROFILE/liborbit_ffi.a" -headers "$WORK/headers")
done
xcodebuild -create-xcframework "${ARGS[@]}" -output "$OUT" >/dev/null

reset_swiftpm

echo "==> done"
echo "    $OUT"
echo "    $GEN/$(ls "$GEN")"
