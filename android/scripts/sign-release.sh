#!/bin/sh
# Signs a release APK and proves it carries the expected certificate.
# Usage, from the repository root: sh android/scripts/sign-release.sh <unsigned.apk> <signed.apk>
#
# Environment:
#   ANDROID_KEYSTORE_BASE64    the PKCS12 keystore, base64 encoded (key alias: livechat)
#   ANDROID_KEYSTORE_PASSWORD  its password
#   ANDROID_HOME               the Android SDK
#
# The certificate fingerprint is compared with android/release-certificate.sha256,
# written by android/scripts/new-signing-key.ps1: an APK signed with another key
# could not update the installed apps, so it must never be published.
set -eu

unsigned="$1"
signed="$2"
root="$(cd "$(dirname "$0")/.." && pwd)"
expected_file="$root/release-certificate.sha256"

fail() {
    echo "::error::$1" >&2
    exit 1
}

[ -n "${ANDROID_KEYSTORE_BASE64:-}" ] || fail "missing repository secret ANDROID_KEYSTORE_BASE64 (see docs/android-share.md)"
[ -n "${ANDROID_KEYSTORE_PASSWORD:-}" ] || fail "missing repository secret ANDROID_KEYSTORE_PASSWORD (see docs/android-share.md)"
[ -f "$expected_file" ] || fail "android/release-certificate.sha256 is missing: create the signing key with android/scripts/new-signing-key.ps1"
[ -f "$unsigned" ] || fail "no APK to sign at $unsigned"

# apksigner is a Java program started by a script that looks for `java` in PATH.
[ -z "${JAVA_HOME:-}" ] || PATH="$JAVA_HOME/bin:$PATH"

build_tools="$(sed -n 's/^buildTools *= *"\(.*\)"/\1/p' "$root/gradle/libs.versions.toml")"
tools="$ANDROID_HOME/build-tools/$build_tools"
[ -x "$tools/apksigner" ] || fail "apksigner not found in $tools"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
(umask 077 && printf '%s' "$ANDROID_KEYSTORE_BASE64" | base64 -d > "$work/release.p12")

"$tools/zipalign" -c 4 "$unsigned" || fail "the unsigned APK is not aligned"
# Signed in the work folder: the APK only reaches its destination once its
# certificate is the expected one.
"$tools/apksigner" sign \
    --ks "$work/release.p12" --ks-type PKCS12 --ks-key-alias livechat \
    --ks-pass env:ANDROID_KEYSTORE_PASSWORD --key-pass env:ANDROID_KEYSTORE_PASSWORD \
    --out "$work/signed.apk" "$unsigned"

actual="$("$tools/apksigner" verify --print-certs "$work/signed.apk" | sed -n 's/^Signer #1 certificate SHA-256 digest: //p')"
expected="$(tr -d ' \r\n:' < "$expected_file" | tr 'A-F' 'a-f')"
[ -n "$actual" ] || fail "the signed APK does not verify"
[ "$actual" = "$expected" ] || fail "signed with certificate $actual, expected $expected"
mkdir -p "$(dirname "$signed")"
mv "$work/signed.apk" "$signed"
echo "Signed $signed with certificate $actual"
