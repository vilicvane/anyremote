#!/bin/bash
set -euo pipefail

if [[ $# -ne 1 ]]; then
    echo "Usage: $0 OUTPUT_DIRECTORY" >&2
    exit 2
fi

sender_source_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
mkdir -p -- "$1"
sender_output_dir="$(cd -- "$1" && pwd)"
sender_bundle="$sender_output_dir/AnyRemote Fixture Move Command.app"
mkdir -p -- "$sender_bundle/Contents/MacOS"

cat > "$sender_bundle/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.anyremote.research.FixtureMoveCommand</string>
<key>CFBundleExecutable</key><string>FixtureMoveCommand</string>
<key>CFBundleName</key><string>AnyRemote Fixture Move Command</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
<key>LSMinimumSystemVersion</key><string>14.0</string>
<key>LSUIElement</key><true/>
</dict></plist>
PLIST

xcrun swiftc -target arm64-apple-macos14.0 -swift-version 5 -O -framework AppKit \
    "$sender_source_dir/main.swift" -o "$sender_bundle/Contents/MacOS/FixtureMoveCommand"
codesign --force --sign - --identifier dev.anyremote.research.FixtureMoveCommand "$sender_bundle"
codesign --verify --strict "$sender_bundle"
printf '%s\n' "$sender_bundle"
