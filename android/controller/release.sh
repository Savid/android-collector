#!/usr/bin/env bash
# Build from a clean source commit. Keep the signing key outside the checkout.
set -euo pipefail
cd "$(dirname "$0")/../.."
[[ -z $(git status --porcelain) ]] || { echo "Commit source changes first." >&2; exit 1; }
version=$(awk -F'"' '/^version =/ {print $2; exit}' Cargo.toml)
grep -Fq "android:versionName=\"$version\"" android/controller/AndroidManifest.xml
commit=$(git rev-parse HEAD)
out=${1:-"$PWD/target/releases/android-collector-v$version"}
[[ ! -e "$out" ]] || { echo "Release directory already exists." >&2; exit 1; }
unset SKIP_WORKER_BUILD
android/controller/build.sh
apk=android/controller/build/android-collector.apk
arm=target/aarch64-linux-android/release/android-collector
unzip -p "$apk" lib/arm64-v8a/libcollector.so | cmp - "$arm"
[[ -z $(git status --porcelain) && $(git rev-parse HEAD) == "$commit" ]]
umask 077
mkdir -p "$(dirname "$out")"
mkdir "$out"
cp "$apk" "$out/android-collector-v$version.apk"
cp "$arm" "$out/android-collector-v$version-arm64"
cd "$out"
printf 'version=%s\ncommit=%s\n' "$version" "$commit" >SOURCE
sha256sum "android-collector-v$version.apk" "android-collector-v$version-arm64" >SHA256SUMS
sha256sum -c SHA256SUMS
