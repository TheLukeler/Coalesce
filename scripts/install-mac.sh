#!/bin/bash
# Install or reinstall Coalesce on a Mac:
#
#   curl -fsSL https://raw.githubusercontent.com/TheLukeler/Coalesce/main/scripts/install-mac.sh | bash
#
# Downloading this way skips the "Apple could not verify" warning that a
# browser download triggers, because Coalesce is not notarized by Apple.
set -euo pipefail

URL="https://github.com/TheLukeler/Coalesce/releases/latest/download/Coalesce-mac.zip"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "Downloading Coalesce…"
curl -fsSL "$URL" -o "$TMP/Coalesce-mac.zip"
ditto -x -k "$TMP/Coalesce-mac.zip" "$TMP"
if [ ! -x "$TMP/Coalesce.app/Contents/MacOS/Coalesce" ]; then
    echo "The download did not contain Coalesce.app." >&2
    exit 1
fi
codesign --verify --deep --strict "$TMP/Coalesce.app"

DEST="/Applications"
if [ ! -w "$DEST" ]; then
    DEST="$HOME/Applications"
    mkdir -p "$DEST"
fi

# Stop a running copy, then swap the app in.
pkill -x Coalesce 2>/dev/null || true
sleep 1
rm -rf "$DEST/Coalesce.app"
ditto "$TMP/Coalesce.app" "$DEST/Coalesce.app"
xattr -dr com.apple.quarantine "$DEST/Coalesce.app" 2>/dev/null || true

open "$DEST/Coalesce.app"
echo "Coalesce is installed in $DEST and running. Look for its icon in the menu bar."
echo "The first time, macOS asks you to allow it under Accessibility. After that"
echo "there is nothing to do: it opens when you log in and keeps itself up to date."
