#!/usr/bin/env bash
# rules/mac-app: build one macOS app bundle from a directory of Swift sources.
# Runs on images/swift (its /worker runs this). Arguments, under /cas/args:
#
#   src          a tree of .swift files (searched recursively); the app's entry
#                point is an `@main` type (the sources are parsed as a library)
#   name         the app's name: the module, the executable and <name>.app
#   sdk          bound by .caos-expr: a tree holding sdk.tar.xz (sdks/*)
#   bundle-id    optional, default dev.caos.<name>
#   min-macos    optional, default 15.0
#   version      optional, CFBundleShortVersionString, default 1.0
#   info-plist   optional, a whole Info.plist to use instead of the generated
#                one (it must name the executable <name>)
#   resources    optional, a tree copied into Contents/Resources
#
# The result is a tree holding <name>.app. A compile or link error fails the
# run, with the compiler's errors as the failure, so it is never cached.
set -euo pipefail
fail() { echo "mac-app: $*" >&2; exit 1; }

arg() { # name default
  if [ -e "/cas/args/$1" ]; then caos get "/cas/args/$1"; tr -d '\n' < "/cas/args/$1"; else printf '%s' "$2"; fi
}
name=$(arg name "")
[[ $name =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || fail "name must be a Swift identifier (it is the module name), got '$name'"
bundle_id=$(arg bundle-id "dev.caos.$name")
[[ $bundle_id =~ ^[A-Za-z0-9.-]+$ ]] || fail "bundle-id must be letters, digits, '.' and '-', got '$bundle_id'"
min_os=$(arg min-macos 15.0)
[[ $min_os =~ ^[0-9]+(\.[0-9]+){0,2}$ ]] || fail "min-macos must be a version such as 15.0, got '$min_os'"
version=$(arg version 1.0)
[[ $version =~ ^[0-9]+(\.[0-9]+){0,2}$ ]] || fail "version must be a version such as 1.0, got '$version'"

[ -e /cas/args/src ] || fail "src is required: a tree of .swift files"
caos get -r /cas/args/src || fail "fetching src failed"
mapfile -t sources < <(find -L /cas/args/src -type f -name '*.swift' | sort)
[ "${#sources[@]}" -gt 0 ] || fail "src holds no .swift files"

# The SDK is ONE blob, unpacked here: fetching tens of thousands of files from
# caos one by one exhausts the worker's ports.
caos get /cas/args/sdk && caos get /cas/args/sdk/sdk.tar.xz || fail "fetching the SDK failed"
mkdir -p /tmp/sdk
# (macOS tar records file flags as SCHILY.fflags; GNU tar warns per file.)
tar --warning=no-unknown-keyword -C /tmp/sdk -xf /cas/args/sdk/sdk.tar.xz || fail "unpacking the SDK failed"
SDK=$(ls -d /tmp/sdk/MacOSX*.sdk | head -1)
[ -n "$SDK" ] || fail "the SDK tarball holds no MacOSX*.sdk"

# A resource dir for Darwin. The swift.org LINUX toolchain's lib/swift carries
# Linux builds of system modules (dispatch, os, Block, CoreFoundation, ...)
# whose module maps clash with the SDK's own ("redefinition of module
# 'Dispatch'"). Mirror lib/swift as symlinks, minus those.
TC=$(dirname "$(dirname "$(readlink -f /bin/swiftc)")")
RES=/tmp/resource-darwin
mkdir -p "$RES"
for e in "$TC"/lib/swift/*; do
  case $(basename "$e") in
    dispatch|os|Block|CoreFoundation|_foundation_unicode|_FoundationCShims|linux) ;;
    *) ln -s "$e" "$RES/" ;;
  esac
done

echo "mac-app: $name ($bundle_id), ${#sources[@]} source file(s), macOS $min_os, $(basename "$SDK")" >&2
work=/tmp/build
mkdir -p "$work"
# -use-ld=lld: clang finds images/swift's ld64.lld, which is upstream lld.
# -I shims: Swift 6.3.2 does not find the SwiftShims module by itself when it compiles
# the SDK's Swift.swiftinterface.
# -isysroot for the link: without it the app records the deployment target as its SDK
# version, and macOS picks some behavior by that number.
if ! swiftc \
    -target "arm64-apple-macosx$min_os" \
    -sdk "$SDK" \
    -resource-dir "$RES" \
    -I "$RES/shims" \
    -O -parse-as-library \
    -module-name "$name" \
    -use-ld=lld \
    -Xclang-linker -isysroot -Xclang-linker "$SDK" \
    -Xlinker -dead_strip \
    "${sources[@]}" \
    -o "$work/$name" > "$work/swiftc.log" 2>&1; then
  # The first errors are the cause; the rest repeat them per module.
  grep -v 'SCHILY' "$work/swiftc.log" | head -150 >&2
  fail "swiftc failed ($(wc -l < "$work/swiftc.log") lines of output)"
fi
# Warnings, for the run's log; a missing -L for the Linux-only `macosx`
# runtime directory is expected and harmless.
grep -v -e SCHILY -e 'directory not found for option -L' "$work/swiftc.log" | head -50 >&2 || true

out=/tmp/out
app="$out/$name.app/Contents"
mkdir -p "$app/MacOS" "$app/Resources"
cp "$work/$name" "$app/MacOS/$name"
chmod 755 "$app/MacOS/$name"
printf 'APPL????' > "$app/PkgInfo"
if [ -e /cas/args/info-plist ]; then
  caos get /cas/args/info-plist
  cp /cas/args/info-plist "$app/Info.plist"
else
  cat > "$app/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>$name</string>
  <key>CFBundleIdentifier</key><string>$bundle_id</string>
  <key>CFBundleName</key><string>$name</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>$min_os</string>
  <key>NSPrincipalClass</key><string>NSApplication</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
fi
if [ -e /cas/args/resources ]; then
  caos get -r /cas/args/resources || fail "fetching resources failed"
  cp -rL /cas/args/resources/. "$app/Resources/"
fi
chmod -R u+w "$out"
file "$app/MacOS/$name" >&2
caos put "$out" /cas/out
