#!/bin/bash
# Assemble Coalesce.app from a built binary, sign it, and zip it.
#
#   scripts/package-mac.sh <binary> <version> <out-dir>
#
# Signing matters more than usual here. macOS ties the Accessibility
# permission to the app's signing identity, so that identity has to be the
# same from one version to the next or every update would silently lose the
# permission. If a signing certificate is supplied (MACOS_CERT_P12, base64,
# with MACOS_CERT_PASSWORD) it is used. Otherwise the app is signed ad hoc
# with a fixed designated requirement, which gives it a stable identity too.
set -euo pipefail

BIN="$1"
VERSION="$2"
OUT="$3"
ID="com.thelukeler.coalesce"
APP="$OUT/Coalesce.app"

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/Coalesce"
chmod 755 "$APP/Contents/MacOS/Coalesce"
sed "s/__VERSION__/$VERSION/g" assets/Info.plist > "$APP/Contents/Info.plist"

# The icon, in the sizes macOS asks for.
SET="$OUT/Coalesce.iconset"
rm -rf "$SET"
mkdir -p "$SET"
cp assets/icon/icon-16.png   "$SET/icon_16x16.png"
cp assets/icon/icon-32.png   "$SET/icon_16x16@2x.png"
cp assets/icon/icon-32.png   "$SET/icon_32x32.png"
cp assets/icon/icon-64.png   "$SET/icon_32x32@2x.png"
cp assets/icon/icon-128.png  "$SET/icon_128x128.png"
cp assets/icon/icon-256.png  "$SET/icon_128x128@2x.png"
cp assets/icon/icon-256.png  "$SET/icon_256x256.png"
cp assets/icon/icon-512.png  "$SET/icon_256x256@2x.png"
cp assets/icon/icon-512.png  "$SET/icon_512x512.png"
cp assets/icon/icon-1024.png "$SET/icon_512x512@2x.png"
iconutil -c icns "$SET" -o "$APP/Contents/Resources/Coalesce.icns"
rm -rf "$SET"

SIGNED=""
if [ -n "${MACOS_CERT_P12:-}" ]; then
    KEYCHAIN="${RUNNER_TEMP:-/tmp}/coalesce-signing.keychain-db"
    KEYCHAIN_PASSWORD="$(uuidgen)"
    P12="${RUNNER_TEMP:-/tmp}/coalesce-cert.p12"
    echo "$MACOS_CERT_P12" | base64 --decode > "$P12"
    security delete-keychain "$KEYCHAIN" 2>/dev/null || true
    security create-keychain -p "$KEYCHAIN_PASSWORD" "$KEYCHAIN"
    security set-keychain-settings -lut 21600 "$KEYCHAIN"
    security unlock-keychain -p "$KEYCHAIN_PASSWORD" "$KEYCHAIN"
    security import "$P12" -k "$KEYCHAIN" -P "${MACOS_CERT_PASSWORD:-}" -T /usr/bin/codesign
    security set-key-partition-list -S apple-tool:,apple: -s -k "$KEYCHAIN_PASSWORD" "$KEYCHAIN" >/dev/null
    security list-keychains -d user -s "$KEYCHAIN" $(security list-keychains -d user | tr -d '"')
    rm -f "$P12"
    # Use the certificate's fingerprint, which works whether or not this
    # machine has been told to trust a self-signed certificate.
    HASH="$(security find-certificate -a -Z "$KEYCHAIN" | awk '/SHA-1 hash:/ {print $3; exit}')"
    echo "Signing with certificate $HASH"
    if codesign --force --sign "$HASH" --keychain "$KEYCHAIN" --identifier "$ID" --timestamp=none "$APP"; then
        SIGNED="certificate"
    else
        echo "::warning::Signing with the certificate failed; falling back to an ad hoc signature"
    fi
fi
if [ -z "$SIGNED" ]; then
    codesign --force --sign - --identifier "$ID" \
        -r="designated => identifier \"$ID\"" "$APP"
    SIGNED="ad hoc"
fi

codesign --verify --deep --strict --verbose=2 "$APP"
echo "Signed ($SIGNED). Identity macOS will remember:"
codesign -d -r- "$APP" 2>&1 | grep "designated" || true

# ditto keeps the signature and extended attributes intact inside the zip.
rm -f "$OUT/Coalesce-mac.zip"
ditto -c -k --sequesterRsrc --keepParent "$APP" "$OUT/Coalesce-mac.zip"
echo "Packaged $OUT/Coalesce-mac.zip"
