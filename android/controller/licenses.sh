#!/usr/bin/env bash
# Prints the licenses of everything linked into the worker, to ship with the APK.
set -euo pipefail
cd "$(dirname "$0")/../.."
cat THIRD_PARTY_NOTICES.md
echo "The Rust standard library is used under the MIT license: https://github.com/rust-lang/rust"
# openssl-src only runs at build time, but its OpenSSL is linked in.
{
    cargo tree --locked --prefix none --edges normal,no-proc-macro --target aarch64-linux-android --format '{p}|{l}'
    cargo tree --locked --prefix none --invert openssl-src --edges all --target aarch64-linux-android --depth 0 --format '{p}|{l}'
} | grep -v '^android-collector ' | sed 's/ (\*)$//' | sort -u | while IFS='|' read -r package license; do
    name=${package%% *}
    version=${package#* v}
    source=$(echo "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/"$name-${version%% *}")
    [[ -d $source ]] || { echo "No source for $package" >&2; exit 1; }
    printf '\n======== %s (%s)\n' "$name ${version%% *}" "$license"
    files=$(find "$source" -maxdepth 3 -type f -regextype posix-extended \
        -iregex '.*/(licen[sc]e|copying|notice|copyright)[^/]*' | sort)
    [[ -n $files ]] || grep -Fq "\`$name\`" THIRD_PARTY_NOTICES.md ||
        { echo "No license text for $package" >&2; exit 1; }
    while read -r file; do
        [[ -n $file ]] || continue
        printf '\n---- %s\n' "${file#"$source"/}"
        cat "$file"
    done <<<"$files"
done
