#!/bin/sh
# Capture the Rust app's UI shots into <repo>/.scratch/ui/rust/, each cropped
# to a rustfall-owned window (never the desktop), named like the Swift app's
# shots in .scratch/ui/swift/ for side-by-side comparison.
#
#   scripts/ui-shots.sh            (build first: cargo build -p rustfall-app)
#   scripts/ui-shots.sh composer composer-draft   only these
set -eu
cd "$(dirname "$0")/../../.."
OUT=".scratch/ui/rust"
mkdir -p "$OUT"
APP="${CARGO_TARGET_DIR:-target}/debug/rustfall-app"
FRAME="$(mktemp -t ffframe)"
shot() {  # name theme
  : > "$FRAME"
  "$APP" --shot "$1" --theme "$2" --frame-file "$FRAME" >/dev/null 2>&1 &
  pid=$!
  sleep 3
  if [ "$1" = overlay ]; then
    screencapture -x -R "$(cat "$FRAME")" "$OUT/overlay-waiting-$2.png"
  elif [ "${1#overlay-}" != "$1" ]; then
    screencapture -x -R "$(cat "$FRAME")" "$OUT/$1-$2.png"
  elif [ "${1#composer}" != "$1" ]; then
    screencapture -x -R "$(cat "$FRAME")" "$OUT/$1-$2.png"
  else
    screencapture -x -o -l "$(cat "$FRAME")" "$OUT/$1-$2.png"
  fi
  wait "$pid" 2>/dev/null || true
  echo "$OUT/$1-$2.png"
}
ALL="composer composer-draft composer-working composer-listening onboarding onboarding-model onboarding-share onboarding-try onboarding-sayhi disclosure settings settings-models history overlay overlay-thinking"
for theme in light dark; do
  for w in ${*:-$ALL}; do
    shot "$w" "$theme"
  done
done
rm -f "$FRAME"
