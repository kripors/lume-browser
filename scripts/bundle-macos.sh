#!/bin/bash
# Builds target/release/Lume.app for this Mac.
# shortcut: ad-hoc signature, use Developer ID and notarization to distribute.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo build --release --bins

app=target/release/Lume.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
# lume finds the other two beside itself.
cp target/release/lume target/release/lume-mcp target/release/lume-agent "$app/Contents/MacOS/"

iconset=$(mktemp -d)/Lume.iconset
mkdir "$iconset"
for size in 16 32 128 256 512; do
  sips -z $size $size assets/icon.png --out "$iconset/icon_${size}x${size}.png" >/dev/null
  double=$((size * 2))
  sips -z $double $double assets/icon.png --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/Lume.icns"
rm -rf "$(dirname "$iconset")"

plist="$app/Contents/Info.plist"
cp assets/Info.plist "$plist"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
add() { /usr/libexec/PlistBuddy -c "Add :$1 $2 $3" "$plist"; }
# WebKit stores logins and site data under this name: changing it signs the user out.
add CFBundleIdentifier string lume
add CFBundleName string Lume
add CFBundleDisplayName string Lume
add CFBundleExecutable string lume
add CFBundleIconFile string Lume
add CFBundlePackageType string APPL
add CFBundleShortVersionString string "$version"
add CFBundleVersion string "$version"
add NSHighResolutionCapable bool true
# A browser must also open plain http pages.
add NSAppTransportSecurity dict ""
add NSAppTransportSecurity:NSAllowsArbitraryLoads bool true
# macOS ends an app that asks for these without a reason text.
add NSCameraUsageDescription string "'A website wants to use the camera.'"
add NSMicrophoneUsageDescription string "'A website wants to use the microphone.'"
plutil -lint "$plist" >/dev/null

for bin in lume-mcp lume-agent; do
  codesign --force --sign - "$app/Contents/MacOS/$bin"
done
codesign --force --sign - "$app"
codesign --verify --deep --strict "$app"
echo "$app"
