#!/bin/sh
# Runs the Gradle wrapper and prints a short report instead of the whole log.
# Usage, from the repository root: sh android/scripts/coder-gradle.sh <gradle arguments>
#
# Uses the JDK and Android SDK of the image (deploy/coder/Dockerfile). A
# workspace built before they were added keeps them in ~/android-toolchain.
set -u
fallback="$HOME/android-toolchain"
[ -n "${JAVA_HOME:-}" ] || export JAVA_HOME="$fallback/jdk"
[ -n "${ANDROID_HOME:-}" ] || export ANDROID_HOME="$fallback/sdk"

cd "$(dirname "$0")/.." || exit 2
log="${TMPDIR:-/tmp}/livechat-android-gradle.log"
sh ./gradlew --console=plain "$@" > "$log" 2>&1
code=$?
grep -E '^e: |^w: |error:|FAILED|What went wrong|^> |BUILD |tests completed|\.kts?:[0-9]+' "$log" | head -120
echo "gradle exit=$code, full log: $log"
exit $code
