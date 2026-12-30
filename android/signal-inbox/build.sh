#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
SDK=${ANDROID_HOME:-$HOME/Android/Sdk}
BT=$SDK/build-tools/34.0.0
JAR=$SDK/platforms/android-34/android.jar
KEYSTORE=${KEYSTORE:-$HOME/.android/signal-inbox.jks}
umask 077
mkdir -p build/dex build/classes
"$BT/aapt2" link -o build/base.apk -I "$JAR" --manifest AndroidManifest.xml
javac --release 11 -classpath "$JAR" -d build/classes Inbox.java
"$BT/d8" --min-api 29 --lib "$JAR" --output build/dex build/classes/dev/savid/signalinbox/*.class
jar uf build/base.apk -C build/dex classes.dex
"$BT/zipalign" -f 4 build/base.apk build/aligned.apk
if [ ! -f "$KEYSTORE" ]; then
  mkdir -p "$(dirname "$KEYSTORE")"
  keytool -genkeypair -keystore "$KEYSTORE" -storepass android -keypass android -alias inbox \
    -keyalg RSA -keysize 3072 -validity 10000 -dname "CN=Signal Inbox" >/dev/null
fi
"$BT/apksigner" sign --ks "$KEYSTORE" --ks-pass pass:android --out build/inbox.apk build/aligned.apk
"$BT/apksigner" verify build/inbox.apk
