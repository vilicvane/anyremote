#!/bin/bash
set -euo pipefail

if [[ $# -ne 1 ]]; then
    echo 'Usage: SIGN_IDENTITY="Apple Development: …" bash build.sh OUTPUT_DIRECTORY' >&2
    exit 64
fi
if [[ $(uname -s) != Darwin ]]; then
    echo 'Build this GUI host on macOS with Xcode Command Line Tools.' >&2
    exit 64
fi
if [[ ${SIGN_IDENTITY:-} != "Apple Development: "* ]]; then
    echo 'SIGN_IDENTITY must explicitly name an Apple Development signing identity.' >&2
    exit 64
fi

source_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
shopt -s nullglob
sources=("$source_dir"/*.swift)
if [[ ${#sources[@]} -eq 0 ]]; then
    echo 'No Swift sources found beside build.sh; add the GUI main.swift and probe modules.' >&2
    exit 66
fi

mkdir -p -- "$1"
output_dir=$(cd -- "$1" && pwd)
app="$output_dir/AnyRemote Test Lab.app"
contents="$app/Contents"
executable="$contents/MacOS/TestLab"
mkdir -p -- "$contents/MacOS"

# Debug GUI host. All probe modes share this executable and signing identity.
# Stop an existing instance before rebuilding its bundle.
xcrun --sdk macosx swiftc -g -Onone \
    -sdk "$(xcrun --sdk macosx --show-sdk-path)" \
    -framework AppKit -framework ApplicationServices \
    "${sources[@]}" -o "$executable"
cp -- "$source_dir/Info.plist" "$contents/Info.plist"
chmod 755 "$executable"
/usr/bin/plutil -lint "$contents/Info.plist"

# Never choose an identity automatically or fall back to an ad-hoc signature.
/usr/bin/codesign --force --sign "$SIGN_IDENTITY" --timestamp=none "$app"
/usr/bin/codesign --verify --strict "$app"
printf '%s\n' "$app"
