# Rustfall – open-source AI desktop agent for macOS

Rustfall is a computer-use agent written in Rust. Type a task, and Rustfall uses a screenshot and macOS Accessibility data to plan clicks and keystrokes. Preview the steps in the menu bar, run a task from the terminal, or connect another AI assistant through the Model Context Protocol (MCP).

<p>
  <a href="https://github.com/lewis-spruce/rustfall/actions/workflows/ci.yml"><img src="https://github.com/lewis-spruce/rustfall/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="License: MIT"></a>
  <img src="https://img.shields.io/badge/macOS-14%2B-black?logo=apple" alt="macOS 14 or later">
</p>

[Install](#install) · [Choose a model](#choose-a-model) · [Command line](#command-line) · [MCP server](#mcp-server) · [Screen privacy](#what-leaves-your-computer) · [Testing status](#status)

## What can Rustfall do?

- **Show you where to click.** Ask “Where can I change the text size?” in Guide mode. Rustfall can point and draw on screen while you control the app.
- **Preview desktop automation.** Try “Search this page for the word invoice” in Dry-run mode. Inspect the proposed input before letting the agent use your keyboard or mouse.
- **Work in another window.** Background mode can press a button or insert text in a target app while you keep another app in front.

Rustfall is an early open-source alternative to OpenAI Skydive and a Rust rewrite of [Freefall](https://github.com/walidboulanouar/freefall) by Walid Boulanouar. **Requests are typed.** Microphone input is still in development. Live desktop control awaits end-to-end testing on a real Mac. The Windows and Linux clients are experimental.

## Install

You'll need macOS 14 or later, the Command Line Tools (`xcode-select --install`) and Rust via rustup. With Homebrew, run `brew install rustup && rustup-init -y`, then open a new terminal.

### Try a dry run without an API key

```bash
git clone https://github.com/lewis-spruce/rustfall.git
cd rustfall
make demo
```

The demo builds the CLI and uses a scripted model. It shows the input Rustfall would generate without sending clicks or keystrokes.

### Open the macOS menu-bar app

From the repository root, build the app and check permissions and model availability.

```bash
scripts/install.sh --open
make doctor
```

The installer builds with `--locked`, bundles `clients/macos-app/build/rustfall.app` and records the path to the local model server (the “brain”) in `~/Library/Application Support/rustfall/brain.json`. It installs nothing system-wide. Use `make app` to build without recording that path.

## Choose a model

The planner decides what to do next. A separate decision model handles short checks such as whether a task is complete. See [the configuration examples](.env.example) for environment variables.

| To use | Set up |
|---|---|
| A local vision model | Run Ollama with a model that accepts images. Use `ollama:<model>` for planning and `local` for decisions. |
| OpenAI, Anthropic Claude, Google Gemini or OpenRouter | Set the corresponding provider API key in your shell or enter it in the app. |
| A ChatGPT plan | Sign in through the Codex CLI and use the `chatgpt:` provider. |

**Dry-run controls input, not screen sharing.** A cloud model can still receive screenshots. Review [what leaves your computer](#what-leaves-your-computer) before working with sensitive windows.

## Command line

After building, add the binary to your current shell's path. Grant your terminal Screen Recording, Accessibility and Input Monitoring permissions as prompted.

```bash
export PATH="$PWD/target/release:$PATH"
rustfall doctor
```

### Preview a task with Ollama

With Ollama running locally and `qwen2.5vl` installed, open a page and try the following command. Substitute your own vision model if needed.

```bash
rustfall run --dry-run --text "Search this page for invoice" \
  --provider ollama:qwen2.5vl --decider local
```

Inspect the proposed commands and OS events. For live input, replace `--dry-run` with `--live` and confirm when prompted. The model will plan again. **Press Esc twice within one second to stop.**

### Start a session or review a run

```bash
rustfall serve --provider ollama:qwen2.5vl --decider local
```

The session server listens on `ws://127.0.0.1:8765/v1/session` by default. Use `rustfall replay runs/` to inspect a recorded run and its timings.

Settings come from `~/.config/rustfall/config.toml`, `./rustfall.toml` (which may not change keys, endpoints, binaries, confirmations, capture exclusions or where logs and data are stored), `RUSTFALL_*` environment variables (any config field, for example `RUSTFALL_PROVIDER`) and flags. Keys are read from the environment; see `.env.example`.

## The macOS app

`rustfall.app` is a menu-bar app. It captures the screen, streams it to the brain, and runs the brain's commands. When nothing answers at the brain URL (`ws://127.0.0.1:8765/v1/session` by default), it starts the brain `brain.json` names, or the one next to the app bundle, with the model you picked, and stops it when you quit. The key you paste in onboarding or Settings is stored in your login Keychain and handed only to that brain process, as its environment. The brain's log is `~/Library/Logs/rustfall/brain.log`.

To run the brain yourself, start `rustfall serve` first and the app uses it as is. Keys saved in the app are not sent to a brain you started; export them before `rustfall serve`.

**Ask** by clicking the menu-bar icon: a small box opens at the top of the screen. Type and press Return (Shift-Return for a new line); Escape hides it and keeps your draft. While a task runs, a short line under the box says what it is doing, with a Stop button beside the box. Right-click (or Control-click) the icon for History, Settings, Stop and Quit. The box's mic button and the talk shortcut (hold ⌃Space) are in the UI, but live microphone input is not wired up yet. Before you have a model key, try an instant command such as "scroll down" from the onboarding dry run.

**Four modes**, picked in Settings > General:

| Mode | What it does | Your pointer |
|---|---|---|
| Dry-run | Plans the input and shows the pointer at the target. Posts nothing. | untouched |
| Background | Acts in the target app through Accessibility (press, focus, insert text), else sends input to that app only. Another app can stay in front. | never moves |
| Drive | Uses the real mouse and keyboard. Needs "Allow Drive mode" in Settings. Move the mouse to take over. | moves |
| Guide | Explains, points and draws. Never clicks or types: every acting command is refused. | never moves |

In every mode, **Esc twice** within one second stops everything. Actions that need your confirmation show a countdown with Cancel and Now.

**Permissions.** Onboarding opens the right System Settings page for each: Screen Recording (frames for the model), Accessibility (pressing, focusing and inserting text; noticing when you take over), Microphone (push to talk, once voice is wired up), Input Monitoring (only if macOS refuses the listen-only input tap without it).

For scripts there is a headless client with the same stack and no UI: `clients/macos-app/build/rustfall-macos doctor`, or `rustfall-macos connect --fake` for fake backends.

## MCP server

Connect Claude Code or another MCP client to Rustfall for screen observation and desktop automation. For Claude Code, register the built executable from the repository root.

```bash
claude mcp add rustfall -- "$PWD/target/release/rustfall" mcp
```

`rustfall mcp` uses stdio by default. Supply provider keys in the server environment. Without an app connection, the server captures the screen itself and runs in dry-run mode only.

| Purpose | MCP tools |
|---|---|
| Inspect the screen and point | `rustfall_observe`, `rustfall_point` |
| Start and monitor tasks | `rustfall_run_task`, `rustfall_task_status`, `rustfall_tasks` |
| Control execution | `rustfall_act`, `rustfall_decide`, `rustfall_set_mode`, `rustfall_stop` |

For local HTTP, set `RUSTFALL_MCP_TOKEN` to a random secret generated with `openssl rand -hex 32`. Start `rustfall mcp --http 127.0.0.1:8766` and send `Authorization: Bearer <token>` with every request to `http://127.0.0.1:8766/mcp`.

## What leaves your computer

By default, the planner can receive the latest screenshot of the entire active display, the task and Accessibility text from the target app on each planning turn. The menu bar shows the destination. Secure fields are excluded from Accessibility text, but visible information can still appear in screenshots.

- **To share one app**, choose Private mode in Settings → Privacy. Rustfall blacks out other windows and limits Accessibility text to the selected app.
- **To keep processing local**, check both the planner and the decision model. A cloud safety check can send an action and screen frame to OpenAI even with a local planner.
- **For voice features**, the planned integrations use OpenAI for push-to-talk audio and Google or OpenAI for live audio and screen streaming. Live microphone capture is still pending.

Rustfall has no telemetry. Local run logs can contain sensitive text.

## Safety

- **Dry-run by default.** The command line posts nothing unless you pass `--live` and confirm. In the app, Drive mode needs its own opt-in in Settings.
- **Asks before what you cannot undo.** Sending a message or email, deleting, purchases and payments, and entering credentials ask first. Settings > Safety can turn confirmations off; deny rules still hold.
- **Deny rules are best effort.** Typed shell text such as `sudo` or `rm -rf` is refused by pattern matching, which an obfuscated command can get past. It is a seatbelt, not a security boundary: confirmations, dry-run and the kill switch are what keep you in control.
- **Esc twice stops everything.** Held keys are released. `--live` refuses to start if it cannot listen for this.
- **Your input wins.** In the CLI and in Drive and Dry-run, moving the mouse or typing stops the agent. For assistive pointers, Settings > Safety > Pointer tolerance > Assistive ignores drift but still honours a deliberate move, click or key.
- **Passwords stay out.** Password and secure field values are never read or sent.
- **Keys stay off disk.** The app keeps keys in the Keychain and passes only the ones the brain needs to the brain it starts. The CLI reads the environment. Keys never go to files or logs, and provider errors that echo a key are scrubbed.
- **Local logs only.** Timing logs stay under `runs/` and hold prompts, typed text and model output: keep them private.
- **MCP stays local.** HTTP binds to `127.0.0.1` and needs a bearer token. Anyone with the token can use the brain and see screen images.

Report vulnerabilities privately; see [SECURITY.md](SECURITY.md).

## Status

This is a young rewrite. What has and has not been checked:

| Verified | How |
|---|---|
| Dry-run parity with upstream Freefall | Compared on the scripted fake models |
| Session server frames | Compared with upstream's server; frames validate against the protocol schema in `cargo test` |
| `chatgpt:` provider | A dry run |
| Client end to end | macOS and core clients against the real brain (`serve --test-brain`) with fake OS backends, in `cargo test` |

| Not verified yet | Notes |
|---|---|
| Live input injection end to end | `--live`, Background and Drive have not been run end to end on a real desktop |
| Microphone and live voice | Not wired up yet |
| Providers other than `chatgpt:` | Unit-tested against mocks, never run against the real APIs |
| Realtime and Live providers | Gemini Live and OpenAI Realtime are untested against the real services |
| Windows and Linux clients | Build and unit tests only; no runtime testing |
| App UI | Not checked for visual parity with the upstream app |

## Architecture

```
brain/               rustfall-brain: the `rustfall` binary (run, serve, mcp, doctor, replay, bench),
                     providers, deciders, safety gate, session and MCP servers
clients/core/        rustfall-client-core: protocol, session, safety, privacy, fake backends (any OS)
clients/macos/       rustfall-macos: macOS capture, accessibility, input, Keychain; the headless client
clients/macos-app/   rustfall-app: the menu-bar app, FixtureApp (test target), bundle script
clients/windows/     rustfall-windows: early Windows client
clients/linux/       rustfall-linux: early Linux client
clients/browser/     rustfall-browser: headless Chromium backends and the end-to-end eval harness (mock sites, task suites)
protocol/            rustfall-protocol.v1.json, the client-brain wire contract (JSON Schema)
assets/cursors/      the Ember pointer
```

The brain and every client speak one protocol, written down in `protocol/` and checked by tests on both sides. See [clients/README.md](clients/README.md) and [protocol/README.md](protocol/README.md).

## Development

```bash
make test        # cargo test --workspace --locked (offline: fake models, fake OS backends)
make lint        # clippy with warnings as errors, and rustfmt --check
make fmt         # format the workspace
make app         # release build and bundle into clients/macos-app/build/
```

Read [CONTRIBUTING.md](CONTRIBUTING.md) before opening an issue.

The [Ember cursor guide](assets/cursors/README.md) covers the pointer assets, display scales and click hotspot.

## License

MIT. See [LICENSE](LICENSE).

The optional pointer lane talks to [Dexter-1 0.8B](https://huggingface.co/SteelmanLabs/Dexter-1-0.8B) by Steelman Labs, whose model and [server code](https://github.com/Steelman-Labs/dexter) are licensed under Apache 2.0. Neither is bundled; you run the server yourself.
