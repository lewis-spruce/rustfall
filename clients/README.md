# rustfall clients

One brain plans; each client captures the screen, reads accessibility and acts. They speak one protocol (`../protocol/`), checked by tests on both sides. Everything is one Cargo workspace at the repo root.

```
core/        rustfall-client-core: protocol, session, safety, privacy, fake backends (OS-neutral)
macos/       rustfall-macos: capture (ScreenCaptureKit), accessibility, input, Keychain,
             brain launch; the headless rustfall-macos client
macos-app/   rustfall-app: the menu-bar app, FixtureApp (a test target app), scripts/bundle.sh
windows/     rustfall-windows: early Windows client (UI Automation, SendInput)
linux/       rustfall-linux: early Linux client (AT-SPI, X11)
```

## Build and test

```bash
cargo test --workspace --locked                                  # everything, from the repo root
cargo test -p rustfall-client-core -p rustfall-linux --locked    # what the Linux CI job runs
clients/macos-app/scripts/bundle.sh                              # rustfall.app, FixtureApp.app, rustfall, rustfall-macos
```

Every client test runs offline. The OS seams (`core/src/backend.rs`: capture, accessibility, input, process identity) have fakes (`core/src/fakes.rs`) that never capture the real screen or touch the real pointer or keyboard. The end-to-end tests (`core/tests/brain_e2e.rs`, `macos/tests/brain_e2e.rs`) start the real brain with the scripted fake model (`rustfall serve --test-brain`, loopback only, no key), built by cargo or taken from `RUSTFALL_BRAIN_BIN`. Off macOS they run only when `RUSTFALL_BRAIN_BIN` is set.

Try a client against a local brain with the fakes:

```bash
cargo run --locked -p rustfall-brain -- serve --provider fake:demo   # terminal 1: ws://127.0.0.1:8765/v1/session
cargo run --locked -p rustfall-linux -- --fake --text "show me a dry run"
```

## Rules every client keeps

- Dry-run is the default mode: plan every event, post nothing.
- Full-screen capture is the default. Private mode binds the session to one app instance (pid plus process start time) and fails closed: no window means no frame, and a frame from anything else, or after the process exits or its pid is reused, stops capture for good.
- Accessibility reads only the bound target. Secure text fields and everything under them are never read or listed. Another app's name never goes to the brain.
- Esc twice stops everything. A client without UI denies every confirmation.
- The brain listens on loopback only.

## Windows and Linux: what is left

Both build and pass their unit tests; neither has been run against a real desktop. Windows needs Windows.Graphics.Capture capture, UI Automation reads on the target only, pointer-free actions (Invoke, Value, SetFocus), SendInput for Drive mode, and hooks for Esc twice. Linux needs X11 window listing and capture, AT-SPI reads for the target pid, pointer-free actions, the Wayland ScreenCast and RemoteDesktop portals, and Esc twice via XInput2 or the GlobalShortcuts portal.

Dependencies are pinned exactly in the root `Cargo.toml` and fixed with checksums in `Cargo.lock`; build with `--locked`.

## Credit

The Windows key and pointer mapping (`windows/src/keys.rs`) is ported from the Windows port in the aievolutionpl/Voice-control-agent fork of Freefall (`src/freefall/act/windows.py`, MIT, https://github.com/aievolutionpl/Voice-control-agent/blob/main/LICENSE).
