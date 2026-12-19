#!/usr/bin/env bash
# Build build/CAOSIroh.xcframework: the iroh C FFI for the CAOS iOS app.
#
# Three slices, two library variants:
#   ios-arm64                      aarch64-apple-ios        (device)
#   ios-arm64_x86_64-simulator     aarch64-apple-ios-sim +  (simulator, lipo'd)
#                                  x86_64-apple-ios
# -- which is the "3 slices" of the two xcframework library entries: device
# arm64, simulator arm64, simulator x86_64.
#
# Needs macOS with Xcode and rustup. Run from anywhere:
#   ios/caos-iroh-ffi/build-xcframework.sh [--test] [--debug]
#     --test   run `cargo test` on the host first
#     --debug  build the dev profile instead of release (faster, big)
#
# Environment:
#   IPHONEOS_DEPLOYMENT_TARGET  minimum iOS (default 16.0)
#   CARGO_TARGET_DIR            where cargo builds (default ./target)
#   OUT_DIR                     where the xcframework goes (default ./build)
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$here"

profile=release
profile_dir=release
run_tests=0
for arg in "$@"; do
  case "$arg" in
    --test) run_tests=1 ;;
    --debug) profile=dev; profile_dir=debug ;;
    -h|--help) sed -n '2,/^set -e/p' "$0" | sed '$d'; exit 0 ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done

if [ "$(uname -s)" != Darwin ]; then
  echo "build-xcframework.sh needs macOS (xcodebuild, lipo, the iOS SDKs)" >&2
  exit 1
fi
for tool in cargo rustup xcrun xcodebuild lipo; do
  command -v "$tool" >/dev/null || { echo "missing required tool: $tool" >&2; exit 1; }
done

export IPHONEOS_DEPLOYMENT_TARGET="${IPHONEOS_DEPLOYMENT_TARGET:-16.0}"
target_dir="${CARGO_TARGET_DIR:-$here/target}"
out_dir="${OUT_DIR:-$here/build}"
lib=libcaos_iroh_ffi.a

# The header and the Rust source must agree: every exported C symbol is declared.
for symbol in $(grep -A1 '#\[no_mangle\]' src/lib.rs | grep -o 'fn caos_iroh_[a-z_]*' | cut -d' ' -f2); do
  grep -q "\b$symbol\b" include/caos_iroh.h \
    || { echo "include/caos_iroh.h does not declare $symbol" >&2; exit 1; }
done

if [ "$run_tests" = 1 ]; then
  cargo test --locked --release
fi

targets=(aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios)
rustup target add "${targets[@]}" >/dev/null

for target in "${targets[@]}"; do
  echo "== building $target ($profile, iOS >= $IPHONEOS_DEPLOYMENT_TARGET)"
  # Cargo's `cc`/linker for an iOS target finds the right SDK through xcrun;
  # naming the SDK explicitly keeps a stray SDKROOT from selecting macOS.
  case "$target" in
    aarch64-apple-ios) sdk=iphoneos ;;
    *) sdk=iphonesimulator ;;
  esac
  SDKROOT="$(xcrun --sdk "$sdk" --show-sdk-path)" \
    cargo build --locked --profile "$profile" --target "$target"
  [ -f "$target_dir/$target/$profile_dir/$lib" ] \
    || { echo "expected $target_dir/$target/$profile_dir/$lib" >&2; exit 1; }
done

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/device" "$stage/simulator"
cp "$target_dir/aarch64-apple-ios/$profile_dir/$lib" "$stage/device/$lib"
lipo -create \
  "$target_dir/aarch64-apple-ios-sim/$profile_dir/$lib" \
  "$target_dir/x86_64-apple-ios/$profile_dir/$lib" \
  -output "$stage/simulator/$lib"

rm -rf "$out_dir/CAOSIroh.xcframework"
mkdir -p "$out_dir"
xcodebuild -create-xcframework \
  -library "$stage/device/$lib" -headers include \
  -library "$stage/simulator/$lib" -headers include \
  -output "$out_dir/CAOSIroh.xcframework"

# Verify what we are about to hand over.
for slice in "$out_dir"/CAOSIroh.xcframework/*/; do
  [ -d "$slice" ] || continue
  [ -f "$slice/$lib" ] || continue
  echo "== $(basename "$slice"): $(lipo -archs "$slice/$lib")"
done
plutil -p "$out_dir/CAOSIroh.xcframework/Info.plist" | grep -E 'LibraryIdentifier|SupportedArchitectures|SupportedPlatform' || true
# Capture, don't pipe into `grep -q`: under pipefail a early-exiting grep makes
# the producer's SIGPIPE the pipeline's status.
for slice_lib in "$stage/device/$lib" "$stage/simulator/$lib"; do
  exported="$(nm -g "$slice_lib" 2>/dev/null || true)"
  for symbol in $(grep -A1 '#\[no_mangle\]' src/lib.rs | grep -o 'fn caos_iroh_[a-z_]*' | cut -d' ' -f2); do
    case "$exported" in
      *" T _$symbol"*) ;;
      *) echo "$slice_lib does not export $symbol" >&2; exit 1 ;;
    esac
  done
done
# The vendored cpufeatures must be the one linked: its patched helper is what
# keeps a missing hw.optional.* sysctl from aborting the app.
cargo tree --locked --target aarch64-apple-ios -i cpufeatures 2>/dev/null | grep -q 'vendor/cpufeatures' \
  || { echo "the vendored cpufeatures is not in the dependency graph" >&2; exit 1; }
echo "built $out_dir/CAOSIroh.xcframework"
