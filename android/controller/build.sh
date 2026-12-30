#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
if [[ -z ${JAVA_HOME:-} && -d /usr/lib/jvm/java-17-openjdk ]]; then JAVA_HOME=/usr/lib/jvm/java-17-openjdk; fi
if [[ -n ${JAVA_HOME:-} ]]; then export JAVA_HOME PATH="$JAVA_HOME/bin:$PATH"; fi
SDK=${ANDROID_HOME:-$HOME/Android/Sdk}
BT="$SDK/build-tools/34.0.0"
JAR="$SDK/platforms/android-34/android.jar"
KEYSTORE=${KEYSTORE:-$HOME/.android/collector.jks}
umask 077
mkdir -p build
tmp=$(mktemp -d "$PWD/build/apk.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp"/{classes,dex,assets}
# The Signal unseal helper is embedded into the worker binary, so build it before
# the Rust compile can include its bytes.
../signal-unseal/build.sh
for pair in aarch64-linux-android:arm64-v8a x86_64-linux-android:x86_64; do
    target=${pair%:*}
    abi=${pair#*:}
    if [[ ${SKIP_WORKER_BUILD:-0} != 1 ]]; then ./worker.sh "$target"; fi
    mkdir -p "$tmp/lib/$abi"
    cp "../../target/$target/release/android-collector" "$tmp/lib/$abi/libcollector.so"
done
cp ../../deploy/collector.toml control.sh boot.sh "$tmp/assets/"
./licenses.sh >"$tmp/assets/LICENSES.txt"
"$BT/aapt2" compile --dir res -o "$tmp/res.zip"
"$BT/aapt2" link -o "$tmp/base.apk" -I "$JAR" --manifest AndroidManifest.xml -A "$tmp/assets" "$tmp/res.zip"
javac -g:source,lines -source 11 -target 11 -Xlint:-options -classpath "$JAR" -d "$tmp/classes" ./*.java
"$BT/d8" --min-api 29 --lib "$JAR" --output "$tmp/dex" "$tmp"/classes/dev/savid/androidcollector/*.class
jar uf "$tmp/base.apk" -C "$tmp/dex" classes.dex -C "$tmp" lib
"$BT/zipalign" -f 4 "$tmp/base.apk" "$tmp/aligned.apk"
if [[ ! -f $KEYSTORE ]]; then
    mkdir -p "$(dirname "$KEYSTORE")"
    keytool -genkeypair -keystore "$KEYSTORE" -storepass android -keypass android -alias collector \
        -keyalg RSA -keysize 3072 -validity 10000 -dname "CN=Local Collector" >/dev/null
fi
"$BT/apksigner" sign --ks "$KEYSTORE" --ks-pass pass:android --out build/android-collector.apk "$tmp/aligned.apk"
"$BT/apksigner" verify build/android-collector.apk
