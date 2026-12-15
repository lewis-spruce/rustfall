#!/bin/sh
# Build Freefall.app and FixtureApp.app from the Rust crates into
# clients/macos-app/build/.
#
#   scripts/bundle.sh                     release build, ad-hoc signature
#   FREEFALL_CONFIG=debug scripts/bundle.sh
#   FREEFALL_SIGN_ID="Developer ID Application: Name (TEAMID)" scripts/bundle.sh
#                                         Developer ID, hardened runtime, timestamp
#
# The bundle id is ai.freefall.app (the same as the Swift app): quit any
# other Freefall.app before launching this one. Notarizing is a separate,
# manual step (xcrun notarytool); this script never uploads anything.
set -eu
cd "$(dirname "$0")/.."
CRATE="$(pwd)"
ROOT="$(cd ../.. && pwd)"
CONFIG="${FREEFALL_CONFIG:-release}"
SIGN_ID="${FREEFALL_SIGN_ID:-}"
OUT="$CRATE/build"
TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"

FLAG=""
[ "$CONFIG" = release ] && FLAG="--release"
echo "==> cargo build $CONFIG (freefall-app, fixture-app, freefall-macos)"
(cd "$ROOT" && cargo build --locked $FLAG -p freefall-app -p freefall-macos)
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
make_app Freefall freefall-app resources/Freefall-Info.plist resources/Freefall.entitlements resources/AppIcon.icns
make_app FixtureApp fixture-app resources/FixtureApp-Info.plist resources/FixtureApp.entitlements
# The headless client next to the apps, same signature.
cp "$BIN/freefall-macos" "$OUT/freefall-macos"
sign "$OUT/freefall-macos"
plutil -lint "$OUT/Freefall.app/Contents/Info.plist" "$OUT/FixtureApp.app/Contents/Info.plist" >/dev/null
echo "==> done: $OUT/Freefall.app $OUT/FixtureApp.app $OUT/freefall-macos"
