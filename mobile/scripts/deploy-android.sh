#!/usr/bin/env bash
# Builds the release APK (arm64) and installs it on the Android phone plugged
# in. With several devices, pick one with ANDROID_SERIAL.
#
# The JS bundle is always rebuilt: Gradle does not see the changes of the
# Gleam output under build/. Play Protect may ask on the phone whether to send
# the app to Google; the install waits for the answer.
set -euo pipefail
cd "$(dirname "$0")/.."
export ANDROID_HOME="${ANDROID_HOME:-$HOME/Android/Sdk}"

npm run build
[ -d android ] || npx expo prebuild --platform android --no-install
(cd android && ./gradlew :app:createBundleReleaseJsAndAssets --rerun assembleRelease \
  -PreactNativeArchitectures=arm64-v8a)
adb install -r android/app/build/outputs/apk/release/app-release.apk
adb shell am start -n fr.robine.wake/.MainActivity
