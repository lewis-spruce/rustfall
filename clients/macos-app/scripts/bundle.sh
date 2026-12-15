#!/bin/sh
# Build rustfall.app, FixtureApp.app, the brain (rustfall) and the headless
# client (rustfall-macos) from the Rust crates into clients/macos-app/build/.
# The app starts the brain next to it when brain.json names none.
#
#   scripts/bundle.sh                     release build, ad-hoc signature
#   RUSTFALL_CONFIG=debug scripts/bundle.sh
#   RUSTFALL_SIGN_ID="Developer ID Application: Name (TEAMID)" scripts/bundle.sh
#                                         Developer ID, hardened runtime, timestamp
#
# The bundle id is io.github.lewis-spruce.rustfall: quit any other
# rustfall.app before launching this one. Notarizing is a separate,
# manual step (xcrun notarytool); this script never uploads anything.
set -eu
cd "$(dirname "$0")/.."
CRATE="$(pwd)"
ROOT="$(cd ../.. && pwd)"
CONFIG="${RUSTFALL_CONFIG:-release}"
SIGN_ID="${RUSTFALL_SIGN_ID:-}"
OUT="$CRATE/build"
TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"

FLAG=""
[ "$CONFIG" = release ] && FLAG="--release"
echo "==> cargo build $CONFIG (rustfall-app, fixture-app, rustfall-macos, rustfall)"
(cd "$ROOT" && cargo build --locked $FLAG -p rustfall-app -p rustfall-macos -p rustfall-brain)
BIN="$TARGET/$CONFIG"

sign() {  # path [entitlements]
  if [ -n "$SIGN_ID" ]; then
    codesign --force --options runtime --timestamp ${2:+--entitlements "$2"} --sign "$SIGN_ID" "$1"
  else
    codesign --force --options runtime ${2:+--entitlements "$2"} --sign - "$1"
  fi
}

make_app() {  # name exe plist entitlements [icon]
  app="$OUT/$1.app"
  rm -rf "$app"
  mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
  cp "$BIN/$2" "$app/Contents/MacOS/$1"
  cp "$3" "$app/Contents/Info.plist"
  [ -n "${5:-}" ] && cp "$5" "$app/Contents/Resources/"
  printf 'APPL????' > "$app/Contents/PkgInfo"
  sign "$app" "$4"
  codesign --verify --strict "$app"
  echo "    built $app"
}

mkdir -p "$OUT"
make_app rustfall rustfall-app resources/rustfall-Info.plist resources/rustfall.entitlements resources/AppIcon.icns
make_app FixtureApp fixture-app resources/FixtureApp-Info.plist resources/FixtureApp.entitlements
# The brain and the headless client next to the apps, same signature.
for exe in rustfall rustfall-macos; do
  cp "$BIN/$exe" "$OUT/$exe"
  sign "$OUT/$exe"
done
plutil -lint "$OUT/rustfall.app/Contents/Info.plist" "$OUT/FixtureApp.app/Contents/Info.plist" >/dev/null
echo "==> done: $OUT/rustfall.app $OUT/FixtureApp.app $OUT/rustfall $OUT/rustfall-macos"
