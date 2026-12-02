#!/usr/bin/env bash
# Sign the unsigned release AAB once with the Play UPLOAD key (ADR-0115 "Build once").
# Inputs come only from the environment of a protected job; nothing is echoed:
#   UPLOAD_KEYSTORE_B64   base64 PKCS12 keystore      UPLOAD_KEYSTORE_PASSWORD   store (= key) password
#   UPLOAD_KEY_ALIAS      key alias                   UPLOAD_CERT_SHA256         expected cert SHA-256 (AA:BB:..)
# Usage: sign-aab.sh <unsigned.aab> <signed.aab>
set -euo pipefail
set +x
in="$1" out="$2"
: "${UPLOAD_KEYSTORE_B64:?}" "${UPLOAD_KEYSTORE_PASSWORD:?}" "${UPLOAD_KEY_ALIAS:?}" "${UPLOAD_CERT_SHA256:?}"
work="$(mktemp -d "${RUNNER_TEMP:-/dev/shm}/sign.XXXXXX")"
chmod 700 "$work"
trap 'rm -rf "$work"' EXIT
umask 077
printf '%s' "$UPLOAD_KEYSTORE_B64" | base64 -d > "$work/upload.p12"
# The password reaches keytool/jarsigner through the environment, never argv.
export KS_PASS="$UPLOAD_KEYSTORE_PASSWORD"
actual="$(keytool -list -v -keystore "$work/upload.p12" -storetype PKCS12 -storepass:env KS_PASS -alias "$UPLOAD_KEY_ALIAS" \
  | sed -n 's/^[[:space:]]*SHA256: //p' | head -1)"
if [ "$actual" != "$UPLOAD_CERT_SHA256" ]; then
  echo "upload certificate mismatch: keystore has $actual, expected $UPLOAD_CERT_SHA256" >&2
  exit 1
fi
cp "$in" "$work/app.aab"
jarsigner -keystore "$work/upload.p12" -storetype PKCS12 -storepass:env KS_PASS -keypass:env KS_PASS \
  -digestalg SHA-256 -sigalg SHA256withRSA "$work/app.aab" "$UPLOAD_KEY_ALIAS" > /dev/null
# Not -strict: an upload certificate is self-signed by design, which -strict reports as an error.
jarsigner -verify "$work/app.aab" | grep -q '^jar verified' || { echo "signature does not verify" >&2; exit 1; }
signer="$(keytool -printcert -jarfile "$work/app.aab" | sed -n 's/^[[:space:]]*SHA256: //p' | head -1)"
[ "$signer" = "$UPLOAD_CERT_SHA256" ] || { echo "signed bundle signer $signer != $UPLOAD_CERT_SHA256" >&2; exit 1; }
mv "$work/app.aab" "$out"
unset KS_PASS
