#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/../.."
SDK=${ANDROID_HOME:-$HOME/Android/Sdk}
NDK=${ANDROID_NDK_HOME:-$SDK/ndk/27.2.12479018}
tools="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"
target=${1:-aarch64-linux-android}
case "$target" in
    aarch64-linux-android|x86_64-linux-android) ;;
    *) echo "Unsupported Android target: $target" >&2; exit 2 ;;
esac
key=${target//-/_}
cc="$tools/${target}29-clang"
export "CARGO_TARGET_${key^^}_LINKER=$cc" "CC_$key=$cc" "AR_$key=$tools/llvm-ar" \
    "RANLIB_$key=$tools/llvm-ranlib"
cargo build --release --locked --target "$target"
