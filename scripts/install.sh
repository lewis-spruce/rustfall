#!/bin/sh
# From a fresh clone to a working Freefall app in one command.
#
#   scripts/install.sh            native brain + Freefall menu-bar app (release build)
#   scripts/install.sh --brain    only the brain (no app bundle)
#   scripts/install.sh --open     open the app when done (needs the bundle script)
#
# Needs macOS 14+ and a Rust toolchain (rustup). Builds with the pinned
# Cargo.lock, inside this folder. Writes one small file that tells the app
# where its brain lives: ~/Library/Application Support/Freefall/brain.json.
# Nothing is installed system-wide and no key is asked for here.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

APP_BUILD=1
OPEN=0
for arg in "$@"; do
  case "$arg" in
    --brain) APP_BUILD=0 ;;
    --open) OPEN=1 ;;
    -h|--help) sed -n '2,11p' "$0"; exit 0 ;;
    *) echo "unknown option: $arg (see --help)"; exit 2 ;;
  esac
done

step() { printf '\n==> %s\n' "$1"; }
fail() { printf '\nerror: %s\n' "$1" >&2; exit 1; }
START=$(date +%s)

[ "$(uname -s)" = Darwin ] || fail "Freefall runs on macOS only."
MACOS_MAJOR=$(sw_vers -productVersion | cut -d. -f1)
[ "$MACOS_MAJOR" -ge 14 ] || fail "Freefall needs macOS 14 or newer (this Mac has $(sw_vers -productVersion))."

# ---------------------------------------------------------------- toolchain
step "Rust toolchain"
if ! command -v cargo >/dev/null 2>&1; then
  for d in "$HOME/.cargo/bin" /opt/homebrew/opt/rustup/bin /usr/local/opt/rustup/bin; do
    if [ -x "$d/cargo" ]; then PATH="$d:$PATH"; export PATH; break; fi
  done
fi
command -v cargo >/dev/null 2>&1 || fail "Rust is missing. Install it with rustup (https://rustup.rs), or: brew install rustup && rustup-init -y
Then open a new terminal and run this script again."
echo "    $(cargo --version)"
xcode-select -p >/dev/null 2>&1 || fail "The Command Line Tools are missing (the linker). Install them: xcode-select --install"

# ---------------------------------------------------------------- build
step "Build (release, locked)"
if [ "$APP_BUILD" = 1 ]; then
  cargo build --release --locked -p freefall-brain -p freefall-app
else
  cargo build --release --locked -p freefall-brain
fi
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
case "$TARGET_DIR" in /*) ;; *) TARGET_DIR="$ROOT/$TARGET_DIR" ;; esac
BRAIN="$TARGET_DIR/release/freefall"
[ -x "$BRAIN" ] || fail "the build finished but $BRAIN is missing"
"$BRAIN" --version >/dev/null 2>&1 || fail "the brain at $BRAIN does not run; see the build output above"
echo "    brain at $BRAIN"

# Tell the app where its brain is. A path only, never keys.
SUPPORT="$HOME/Library/Application Support/Freefall"
mkdir -p "$SUPPORT"
ESCAPED=$(printf '%s' "$BRAIN" | sed 's/\\/\\\\/g; s/"/\\"/g')
printf '{\n  "brain": "%s"\n}\n' "$ESCAPED" > "$SUPPORT/brain.json"
echo "    recorded in $SUPPORT/brain.json"

# ---------------------------------------------------------------- app bundle
BUNDLE="$ROOT/clients/macos-app/scripts/bundle.sh"
BUNDLED=0
if [ "$APP_BUILD" = 1 ]; then
  step "Freefall app bundle"
  if [ -x "$BUNDLE" ]; then
    "$BUNDLE"
    BUNDLED=1
  else
    echo "    $BUNDLE not found: the app binary is built but not bundled"
  fi
fi

# ---------------------------------------------------------------- done
END=$(date +%s)
step "Ready in $((END - START)) s"
echo "    make doctor    check permissions and keys, with fixes in plain words"
echo "    make brain     run the brain by hand (for the CLI or another client)"
if [ "$OPEN" = 1 ] && [ "$BUNDLED" = 1 ]; then
  APP="$(find "$ROOT/clients/macos-app" "$TARGET_DIR" -maxdepth 3 -name 'Freefall.app' -type d 2>/dev/null | head -1)"
  if [ -n "$APP" ]; then open "$APP"; else echo "    could not find Freefall.app to open"; fi
fi
