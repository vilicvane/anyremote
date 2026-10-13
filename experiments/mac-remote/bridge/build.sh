#!/bin/bash
set -euo pipefail
bridge_source_dir=$(cd -- "$(dirname -- "$0")" && pwd)
bridge_output_dir=${1:?usage: build.sh OUTPUT_DIRECTORY [bridge|video]}
bridge_variant=${2:-bridge}
case "$bridge_variant" in
  bridge) bridge_name='AnyRemote Mac Bridge'; bridge_identifier='dev.anyremote.research.MacBridge' ;;
  video) bridge_name='AnyRemote Mac Video Lab'; bridge_identifier='dev.anyremote.research.MacVideoLab' ;;
  *) printf '%s\n' 'Variant must be bridge or video' >&2; exit 64 ;;
esac
mkdir -p "$bridge_output_dir"
bridge_output_dir=$(cd -- "$bridge_output_dir" && pwd)
bridge_bundle="$bridge_output_dir/$bridge_name.app"
if [[ -e "$bridge_bundle" ]]; then
  printf '%s\n' "Refusing to overwrite existing bundle: $bridge_bundle" >&2
  exit 73
fi
mkdir -p "$bridge_bundle/Contents/MacOS"
cat > "$bridge_bundle/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>$bridge_identifier</string>
<key>CFBundleExecutable</key><string>MacBridge</string>
<key>CFBundleName</key><string>$bridge_name</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
<key>LSMinimumSystemVersion</key><string>14.0</string>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
xcrun swiftc -target arm64-apple-macos14.0 -swift-version 5 -O \
  -framework AppKit -framework ApplicationServices -framework ScreenCaptureKit -framework CoreImage -framework VideoToolbox \
  "$bridge_source_dir"/*.swift -o "$bridge_bundle/Contents/MacOS/MacBridge"
codesign --force --sign - --identifier "$bridge_identifier" "$bridge_bundle"
codesign --verify --strict "$bridge_bundle"
printf '%s\n' "$bridge_bundle"
