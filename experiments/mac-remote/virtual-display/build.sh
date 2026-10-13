#!/bin/bash
set -euo pipefail

if [[ $# -ne 1 ]]; then
    echo "Usage: $0 OUTPUT_DIRECTORY" >&2
    exit 2
fi

display_source_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
mkdir -p -- "$1"
display_output_dir="$(cd -- "$1" && pwd)"
display_bundle="$display_output_dir/VirtualDisplayProbe.app"
mkdir -p -- "$display_bundle/Contents/MacOS" "$display_bundle/Contents/Resources"

cat > "$display_bundle/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.anyremote.research.VirtualDisplayProbe</string>
<key>CFBundleName</key><string>VirtualDisplayProbe</string>
<key>CFBundleDisplayName</key><string>AnyRemote Virtual Display Research</string>
<key>CFBundleExecutable</key><string>VirtualDisplayProbe</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
<key>LSMinimumSystemVersion</key><string>14.0</string>
<key>NSPrincipalClass</key><string>NSApplication</string>
</dict></plist>
PLIST

xcrun clang -fobjc-arc -fblocks -O2 -Wall -Wextra \
    -target arm64-apple-macos14.0 \
    -framework AppKit -framework Foundation -framework CoreGraphics \
    "$display_source_dir/main.m" \
    -o "$display_bundle/Contents/MacOS/VirtualDisplayProbe"
cp -- "$display_source_dir/DeskPad-LICENSE.txt" "$display_bundle/Contents/Resources/DeskPad-LICENSE.txt"
codesign --force --sign - --identifier dev.anyremote.research.VirtualDisplayProbe "$display_bundle"
codesign --verify --strict "$display_bundle"
xcrun vtool -show-build "$display_bundle/Contents/MacOS/VirtualDisplayProbe" > "$display_output_dir/virtual-display-build.txt"
printf '%s\n' "$display_bundle"
