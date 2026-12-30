#!/usr/bin/env bash
# Builds the Signal unseal helper: a DEX jar that app_process64 runs on the phone.
# Not an APK, so no manifest, signing or alignment is needed.
set -euo pipefail
cd "$(dirname "$0")"
SDK=${ANDROID_HOME:-$HOME/Android/Sdk}
BT=$SDK/build-tools/34.0.0
JAR=$SDK/platforms/android-34/android.jar
umask 077
mkdir -p build/classes build/dex
javac --release 11 -classpath "$JAR" -d build/classes SignalUnseal.java
"$BT/d8" --min-api 29 --lib "$JAR" --output build/dex/signal-unseal.jar \
    build/classes/dev/savid/signalunseal/*.class
# Left alone when unchanged, or cargo would build again what embeds it.
cmp -s build/dex/signal-unseal.jar build/signal-unseal.jar || cp build/dex/signal-unseal.jar build/signal-unseal.jar
