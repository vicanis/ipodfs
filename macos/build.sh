#!/bin/sh
set -eu
cd "$(dirname "$0")/.."

export MACOSX_DEPLOYMENT_TARGET=12.0
cargo build --release --offline
build_dir=${CARGO_TARGET_DIR:-target}
app="$build_dir/iPodFS.app"
mkdir -p "$app/Contents/MacOS"
cp macos/Info.plist "$app/Contents/Info.plist"
xcrun clang -std=c11 -fobjc-arc -Wall -Wextra -Werror -O2 macos/main.m \
    "$build_dir/release/libipodfs.a" \
    -framework Cocoa -framework AudioToolbox \
    -framework DiskArbitration -framework IOKit -framework Security \
    -o "$app/Contents/MacOS/iPodFS"
codesign --force --sign - "$app"
printf '%s\n' "$app"
