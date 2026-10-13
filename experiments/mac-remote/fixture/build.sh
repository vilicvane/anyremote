#!/bin/bash
set -euo pipefail

if [[ $# -ne 1 ]]; then
    echo "Usage: $0 OUTPUT_DIRECTORY" >&2
    exit 2
fi

fixture_source_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
mkdir -p -- "$1"
fixture_output_dir="$(cd -- "$1" && pwd)"
fixture_bundle="$fixture_output_dir/MacFixture.app"
mkdir -p -- "$fixture_bundle/Contents/MacOS"

cat > "$fixture_bundle/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key><string>dev.anyremote.research.MacFixture</string>
    <key>CFBundleName</key><string>MacFixture</string>
    <key>CFBundleDisplayName</key><string>AnyRemote Research Fixture</string>
    <key>CFBundleExecutable</key><string>MacFixture</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>0.1</string>
    <key>CFBundleVersion</key><string>1</string>
    <key>LSMinimumSystemVersion</key><string>14.0</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSPrincipalClass</key><string>NSApplication</string>
</dict>
</plist>
PLIST

xcrun swiftc -target arm64-apple-macos14.0 \
    -swift-version 5 -O -framework AppKit -framework CoreGraphics \
    "$fixture_source_dir/main.swift" \
    -o "$fixture_bundle/Contents/MacOS/MacFixture"

codesign --force --sign - "$fixture_bundle"
codesign --verify --strict "$fixture_bundle"
printf '%s\n' "$fixture_bundle"
