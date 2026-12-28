#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail
cd "$(dirname "$0")/../.."
: "${ANDROID_HOME:?Set ANDROID_HOME to the Android SDK}"
: "${ANDROID_NDK_HOME:?Set ANDROID_NDK_HOME to the Android NDK}"
case "$(uname)" in
    Darwin) host=darwin-x86_64 ;;
    Linux) host=linux-x86_64 ;;
    *) exit 2 ;;
esac
bin="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/$host/bin"
export PATH="$ANDROID_HOME/build-tools/36.0.0:$bin:$PATH"
export CC_aarch64_linux_android="$bin/aarch64-linux-android30-clang"
export CXX_aarch64_linux_android="$bin/aarch64-linux-android30-clang++"
export AR_aarch64_linux_android="$bin/llvm-ar"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$CC_aarch64_linux_android"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
export CARGO_PROFILE_RELEASE_DEBUG=0
python3 scripts/build-guest-cli.py
cargo build --locked --release --target aarch64-linux-android -p trames-session --example android-jit "$@"
src="$PWD/tests/android-jit"
out="$CARGO_TARGET_DIR/jitlab"
mkdir -p "$out"
cd "$out"
work=$(mktemp -d "$PWD/build.XXXXXXXX")
cd "$work"
mkdir -p classes lib/arm64-v8a
jar="$ANDROID_HOME/platforms/android-36/android.jar"
javac --release 8 -classpath "$jar" -d classes "$src/Main.java"
d8 --lib "$jar" --min-api 30 --output . classes/org/trames/jitlab/*.class
aapt package -f -M "$src/AndroidManifest.xml" -I "$jar" -F base.apk
cp "$CARGO_TARGET_DIR/aarch64-linux-android/release/examples/libandroid_jit.so" lib/arm64-v8a/
zip -q base.apk classes.dex lib/arm64-v8a/libandroid_jit.so
zipalign -f 4 base.apk aligned.apk
if [[ ! -f ../test.jks ]]; then
    keytool -genkeypair -keystore ../test.jks -storepass android -keypass android \
        -alias test -keyalg RSA -validity 365 -dname CN=JitLab
fi
apksigner sign --ks ../test.jks --ks-pass pass:android --out ../lab.apk aligned.apk
apksigner verify ../lab.apk
echo "$out/lab.apk"
