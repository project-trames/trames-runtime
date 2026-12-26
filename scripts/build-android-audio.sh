#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail
cd "$(dirname "$0")/.."
src=crates/trames-audio/guest
out="${1:?guest asset root}/aarch64/android"
mkdir -p "$out"
tmp=$(mktemp -d)
trap 'rm -f "$tmp"/{android,calls}.o "$tmp"/lib{c,dl}.so; rmdir "$tmp"' EXIT
for file in android.c calls.S; do
  clang -target aarch64-linux-android33 -O2 -ffreestanding -fPIC -fvisibility=hidden \
    -Wall -Werror -c "$src/$file" -o "$tmp/${file%.*}.o"
done
host=$(rustc -vV | awk '/^host:/ {print $2}')
ld="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
# Record explicit DT_NEEDED entries for the platform libraries. Bionic
# resolves these by SONAME in the vendor namespace. No SDK stubs ship.
for lib in libc.so libdl.so; do
  "$ld" -flavor gnu -m aarch64elf -shared -soname "$lib" -o "$tmp/$lib" "$tmp/calls.o"
done
"$ld" -flavor gnu -shared --no-as-needed "$tmp/libc.so" "$tmp/libdl.so" \
  -soname audio.primary.trames.so -z now -z relro -z noexecstack \
  "$tmp/android.o" "$tmp/calls.o" -o "$out/audio.primary.trames.so"
