#!/bin/sh
# Capture the Rust app's UI shots into <repo>/.scratch/ui/rust/, each cropped
# to a rustfall-owned window (never the desktop), named like the Swift app's
# shots in .scratch/ui/swift/ for side-by-side comparison.
#
#   scripts/ui-shots.sh            (build first: cargo build -p rustfall-app)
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
  sleep 2.5
  if [ "$1" = overlay ]; then
    screencapture -x -R "$(cat "$FRAME")" "$OUT/overlay-waiting-$2.png"
  else
    screencapture -x -o -l "$(cat "$FRAME")" "$OUT/$1-$2.png"
  fi
  wait "$pid" 2>/dev/null || true
  echo "$OUT/$1-$2.png"
}
for theme in light dark; do
  for w in popover onboarding onboarding-model onboarding-share onboarding-try onboarding-sayhi disclosure settings history overlay; do
    shot "$w" "$theme"
  done
done
rm -f "$FRAME"
