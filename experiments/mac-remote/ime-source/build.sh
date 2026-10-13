#!/bin/bash
set -euo pipefail

if [[ $# -ne 1 ]]; then
    echo "Usage: $0 OUTPUT_DIRECTORY" >&2
    exit 2
fi

ime_source_dir=$(cd -- "$(dirname -- "$0")" && pwd)
mkdir -p -- "$1"
ime_output_dir=$(cd -- "$1" && pwd)

xcrun clang -target arm64-apple-macos14.0 -fobjc-arc -Wall -Wextra -O2 \
    -framework Foundation -framework Carbon \
    "$ime_source_dir/main.m" -o "$ime_output_dir/ime-source"
printf '%s\n' "$ime_output_dir/ime-source"
