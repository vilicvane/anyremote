#!/bin/bash
set -euo pipefail

source_dir=$(cd -- "$(dirname -- "$0")" && pwd)
output_dir=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$output_dir"
output_dir=$(cd -- "$output_dir" && pwd)
bundle="$output_dir/AnyRemote Mac Probe.app"
mkdir -p "$bundle/Contents/MacOS"

cat > "$bundle/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.anyremote.research.MacProbe</string>
<key>CFBundleExecutable</key><string>MacProbe</string>
<key>CFBundleName</key><string>AnyRemote Mac Probe</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
<key>LSMinimumSystemVersion</key><string>14.0</string>
<key>NSHighResolutionCapable</key><true/>
<key>NSScreenCaptureUsageDescription</key><string>Measure capture of the dedicated AnyRemote test windows.</string>
</dict></plist>
PLIST

xcrun swiftc -swift-version 5 -O -target arm64-apple-macos14.0 \
  "$source_dir/main.swift" -o "$bundle/Contents/MacOS/MacProbe" \
  -framework AppKit -framework ApplicationServices -framework ScreenCaptureKit -framework CoreImage
codesign --force --sign - --identifier dev.anyremote.research.MacProbe "$bundle"
codesign --verify --strict "$bundle"
printf '%s\n' "$bundle"
