#!/bin/bash
set -euo pipefail
ime_source_dir=$(cd -- "$(dirname -- "$0")" && pwd)
ime_output_dir=${1:?usage: build.sh OUTPUT_DIRECTORY}
mkdir -p "$ime_output_dir"
ime_bundle="$ime_output_dir/AnyRemote Input Lab.app"
mkdir -p "$ime_bundle/Contents/MacOS"
cp "$ime_source_dir/Info.plist" "$ime_bundle/Contents/Info.plist"
xcrun clang -fobjc-arc -fblocks -Wall -Wextra -Wno-unused-parameter \
  -mmacosx-version-min=14.0 -framework Cocoa -framework Carbon -framework InputMethodKit \
  "$ime_source_dir/main.m" -o "$ime_bundle/Contents/MacOS/AnyRemoteInputLab"
codesign --force --sign - --identifier dev.anyremote.inputmethod.lab "$ime_bundle"
codesign --verify --strict "$ime_bundle"
printf '%s\n' "$ime_bundle"
