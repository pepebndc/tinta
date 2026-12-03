#!/bin/bash
# Makes the disk image for a release from the built and signed app bundle.
# The image contains Tinta.app and a link to the Applications folder.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
app="$root/target/release/bundle/macos/Tinta.app"
version="$(/usr/libexec/PlistBuddy -c "Print CFBundleShortVersionString" "$app/Contents/Info.plist")"
out="$root/target/release/bundle/dmg/Tinta_${version}_aarch64.dmg"

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
ditto "$app" "$stage/Tinta.app"
ln -s /Applications "$stage/Applications"
mkdir -p "$(dirname "$out")"
rm -f "$out"
hdiutil create -quiet -volname "Tinta $version" -srcfolder "$stage" -fs HFS+ -format UDZO -imagekey zlib-level=9 "$out"
hdiutil verify -quiet "$out"
echo "Built: $out"
