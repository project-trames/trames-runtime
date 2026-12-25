#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Stage verified ARM64 Session templates and the native foreground monitor.
set -euo pipefail
: "${1:?directory containing session-CPU-MiB.ram files}"
: "${2:?output kernel directory}"
root="$(cd "$(dirname "$0")/.." && pwd)"
source_dir="$(cd "$1" && pwd)"
mkdir -p "$2"
out="$(cd "$2" && pwd)"
mkdir -p "${3:-$out}"
resources="$(cd "${3:-$out}" && pwd)"
cd "$root"
shopt -s nullglob
images=("$source_dir"/session-*-*.ram)
((${#images[@]})) || { echo 'No Session images found' >&2; exit 2; }
for image in "${images[@]}"; do
    [[ $(basename "$image") =~ ^session-[1-9][0-9]*-[1-9][0-9]*\.ram$ ]] || exit 2
done
cargo build --release --locked --target-dir target -p trames-session --example session_devices
cc -O2 -pthread -DSESSION_GPU -DSESSION_BOOT -DSESSION_DISK -DSESSION_STREAM -DSESSION_CONSOLE -Wl,-dead_strip \
    -framework Hypervisor -framework Foundation -framework CoreFoundation -framework CoreVideo \
    -framework AVFoundation -framework AudioToolbox -framework AudioUnit -framework CoreAudio -framework VideoToolbox -framework CoreMedia -framework IOSurface -framework Metal -framework IOKit -framework AppKit \
    -framework QuartzCore -framework MetalPerformanceShaders -framework CoreGraphics -lc++ \
    tests/abi/guest/arm.c target/release/examples/libsession_devices.a -lresolv -o "$out/trames-monitor"
identity="${TRAMES_SIGN_IDENTITY:--}"
sign=(--force --sign "$identity" --entitlements tests/abi/guest/hvf.plist)
if [[ "$identity" != "-" ]]; then sign+=(--options runtime --timestamp); fi
codesign "${sign[@]}" "$out/trames-monitor"
cp "${images[@]}" "$resources/"
