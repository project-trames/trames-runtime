#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail
cd "$(dirname "$0")/.."
src=crates/trames-audio/guest
out="${1:?guest asset root}/aarch64/android"
mkdir -p "$out"
tmp=$(mktemp -d)
trap 'rm -f "$tmp"/{android,calls}.o; rmdir "$tmp"' EXIT
for file in android.c calls.S; do
  clang -target aarch64-linux-android33 -O2 -ffreestanding -fPIC -fvisibility=hidden \
    -Wall -Werror -c "$src/$file" -o "$tmp/${file%.*}.o"
done
host=$(rustc -vV | awk '/^host:/ {print $2}')
"$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld" -flavor gnu -shared \
  -soname audio.primary.trames.so -z now -z relro -z noexecstack \
  "$tmp/android.o" "$tmp/calls.o" -o "$out/audio.primary.trames.so"
