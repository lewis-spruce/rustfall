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
  # The app writes the rect once its window is up; give it time, then let
  # the page settle (the shot exits itself after 4 s).
  n=0
  while [ ! -s "$FRAME" ] && [ "$n" -lt 100 ]; do sleep 0.1; n=$((n + 1)); done
  sleep 1.5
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
ALL="composer composer-draft composer-thinking composer-pop-15 composer-pop-50 composer-pop-85 composer-working composer-return-30 composer-return-80 composer-adding composer-queued composer-stuck composer-timeout composer-declined composer-error composer-listening settings-memory onboarding onboarding-model onboarding-share onboarding-try onboarding-sayhi disclosure settings settings-models history overlay overlay-thinking overlay-return-70 overlay-return-100 overlay-return-115"
for theme in light dark; do
  for w in ${*:-$ALL}; do
    shot "$w" "$theme"
  done
done
rm -f "$FRAME"
