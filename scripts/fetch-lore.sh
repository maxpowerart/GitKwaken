#!/usr/bin/env bash
# Downloads the Lore command line tool and server (Epic Games, MIT licence)
# that the Lore tests run against, and checks their SHA-256.
#   scripts/fetch-lore.sh [target folder]      default: target/lore-bin
# The tests look there by default; GITKWAKEN_LORE and GITKWAKEN_LORESERVER
# name other binaries. Without them the Lore tests are skipped.
set -euo pipefail
VERSION=0.16.0
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEST="${1:-$ROOT/target/lore-bin}"
case "$(uname -s)-$(uname -m)" in
  MINGW*-x86_64 | MSYS*-x86_64 | CYGWIN*-x86_64)
    target=x86_64-pc-windows-msvc ext=zip
    cli=ec89e5a9112924f9c0c0add8b68f7121b6d093e6fbe30d778b8ab145b7664324
    server=6ab4957f13da874688d4355e9e54c1fb56a4ee67798a4accd55d115a9006720e ;;
  Linux-x86_64)
    target=x86_64-unknown-linux-gnu ext=tar.gz
    cli=f07340b06324b583e130280a0da0f7e3c3d78ed1b48c944ab10d28b52274eb04
    server=326f2044480736b72ad3381e6fce20c806684c6726aeb94635e5565edda1a0a4 ;;
  Darwin-arm64)
    target=aarch64-apple-darwin ext=tar.gz
    cli=16cca3833f52fc224d62751e8170676dada90ecc0d04ade1a6e7037a7b49fe50
    server=d1b34e49ed2e888c38aae05e5e8bb8139525ecf2682195aed9a57041a66bf0ce ;;
  *)
    echo "no Lore $VERSION binaries for $(uname -s) $(uname -m): the Lore tests will be skipped"
    exit 0 ;;
esac
exe=; [ "$ext" = zip ] && exe=.exe
if [ "$(cat "$DEST/version" 2>/dev/null)" = "$VERSION" ]; then
  echo "Lore $VERSION is already in $DEST"
  exit 0
fi
sha() { if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }
rm -rf "$DEST"
mkdir -p "$DEST"
fetch() { # product sha256
  local file="$1-v$VERSION-$target.$ext"
  curl -fsSL --retry 3 -o "$DEST/$file" \
    "https://github.com/EpicGames/lore/releases/download/v$VERSION/$file"
  if [ "$(sha "$DEST/$file")" != "$2" ]; then
    echo "wrong SHA-256 of $file"
    rm -rf "$DEST"
    exit 1
  fi
  local dir="$DEST/$1.unpacked"
  mkdir "$dir"
  if [ "$ext" = zip ]; then
    # Git for Windows has no unzip; the tar of Windows itself reads zip archives.
    "$(cygpath -S)/tar.exe" -xf "$(cygpath -w "$DEST/$file")" -C "$(cygpath -w "$dir")"
  else
    tar -C "$dir" -xzf "$DEST/$file"
  fi
  # The archive of the command line tool stays: the UI tests install it.
  if [ "$1" = lore ]; then
    mkdir -p "$DEST/archive" && mv "$DEST/$file" "$DEST/archive/"
  else
    rm "$DEST/$file"
  fi
  # Some archives hold a top folder, some do not.
  local found
  found="$(find "$dir" -type f -name "$1$exe" | head -n 1)"
  [ -n "$found" ] || { echo "$file does not contain $1$exe"; exit 1; }
  mv "$found" "$DEST/$1$exe"
  chmod +x "$DEST/$1$exe"
  rm -rf "$dir"
}
fetch lore "$cli"
fetch loreserver "$server"
echo "$VERSION" > "$DEST/version"
"$DEST/lore$exe" --version
