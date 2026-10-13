#!/bin/bash
set -euo pipefail

source_dir=$(cd -- "$(dirname -- "$0")" && pwd)
output_dir=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$output_dir"
output_dir=$(cd -- "$output_dir" && pwd)
bundle="$output_dir/AnyRemote Mac Session Observer.app"
mkdir -p "$bundle/Contents/MacOS"

cat > "$bundle/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>dev.anyremote.research.MacSessionObserver</string>
<key>CFBundleExecutable</key><string>MacSessionObserver</string>
<key>CFBundleName</key><string>AnyRemote Mac Session Observer</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleVersion</key><string>1</string>
<key>LSMinimumSystemVersion</key><string>14.0</string>
<key>LSUIElement</key><true/>
</dict></plist>
PLIST

xcrun clang -fobjc-arc -fblocks -O2 -Wall -Wextra -target arm64-apple-macos14.0 \
  "$source_dir/main.m" -o "$bundle/Contents/MacOS/MacSessionObserver" \
  -framework AppKit -framework ApplicationServices -framework Security -framework IOKit
codesign --force --sign - --identifier dev.anyremote.research.MacSessionObserver "$bundle"
codesign --verify --strict "$bundle"
printf '%s\n' "$bundle"
