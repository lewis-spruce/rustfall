# rustfall

The #1 open-source alternative to OpenAI Skydive, rewritten in Rust. Talk, it clicks. Voice + screen agent for macOS that works with any model.

<p>
  <a href="https://github.com/lewis-spruce/rustfall/actions/workflows/ci.yml"><img src="https://github.com/lewis-spruce/rustfall/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="License: MIT"></a>
  <img src="https://img.shields.io/badge/macOS-14%2B-black?logo=apple" alt="macOS 14 or later">
</p>

## What it is

rustfall watches your screen, takes a request (typed today; live microphone input is not wired up yet, see Status), plans with the model you pick (OpenAI, Anthropic, Google Gemini, OpenRouter, the ChatGPT plan through your Codex CLI, or a local model through Ollama) and carries it out with clicks and keystrokes. A separate decision model answers quick yes/no checks (risk, is it done) so the main model only plans. Dry-run is the default everywhere: it shows what it would do and posts nothing until you say so.

It is one Rust workspace: the brain (planner, providers, safety gate, session server, MCP server), a macOS menu-bar app, a headless macOS client, and early Windows and Linux clients.

A Rust rewrite of [Freefall](https://github.com/walidboulanouar/freefall) by Walid Boulanouar, MIT.

## Install

You need macOS 14 or later, the Command Line Tools (`xcode-select --install`) and Rust (`brew install rustup && rustup-init -y`). Xcode is not needed.

```bash
git clone https://github.com/lewis-spruce/rustfall && cd rustfall
scripts/install.sh            # release build of the brain and the app, records where the brain lives
make doctor                   # what is missing, and how to fix it, in plain words
```

`scripts/install.sh` builds with `--locked`, writes the brain's path (never keys) to `~/Library/Application Support/rustfall/brain.json`, and bundles `clients/macos-app/build/rustfall.app`. `make app` does the build and bundle without recording the path; the app then uses the brain next to the bundle.

Try it without a key: `make demo` runs a dry run in the terminal with the scripted demo model.

## Command line

The binary is `rustfall` (`target/release/rustfall` after a build). Grant Screen Recording, Accessibility and Input Monitoring to the terminal you run it from, then check your setup. `doctor` shows permissions, which API keys it can see (names only, never values), the selected model and whether its key is available, and which models answer, with fixes in plain words:

```bash
rustfall doctor
```

Dry run on your real screen. It prints the commands and the OS events they would cause, and injects nothing:

```bash
export OPENROUTER_API_KEY=...       # and OPENAI_API_KEY for the decision model
rustfall run --dry-run --text "search for Jev in the browser" \
  --provider openrouter:anthropic/claude-haiku-5.5 --decider openai:gpt-6-luna
```

When the dry run looks right, `--live` injects real input. It asks you to confirm first. Press **Esc twice** within one second to stop everything; touching the mouse or keyboard pauses the agent.

```bash
rustfall run --live --text "search for Jev in the browser" \
  --provider openrouter:anthropic/claude-haiku-5.5 --decider openai:gpt-6-luna
```

Other commands:

```bash
rustfall serve --provider openrouter:anthropic/claude-haiku-5.5   # session server for the app and other clients, ws://127.0.0.1:8765/v1/session
rustfall mcp                                                     # MCP over stdio (see below)
rustfall replay runs/                                            # a recorded run with its timing table
```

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

## Use it from other agents (MCP)

`rustfall mcp` serves MCP over stdio. For HTTP, set `RUSTFALL_MCP_TOKEN` to a random secret (`openssl rand -hex 32`), start `rustfall mcp --http 127.0.0.1:8766`, and send `Authorization: Bearer <token>` on every request to `http://127.0.0.1:8766/mcp`. Put your provider keys in the environment the server starts in.

```bash
claude mcp add rustfall -- rustfall mcp
```

Tools: `rustfall_observe`, `rustfall_run_task`, `rustfall_task_status`, `rustfall_tasks`, `rustfall_act`, `rustfall_decide`, `rustfall_point`, `rustfall_stop`, `rustfall_set_mode`. With the app connected to `rustfall serve`, the MCP server drives the app through the same brain. With no app connected, it captures the screen itself and runs in dry-run only.

## What leaves your computer

While rustfall runs, it streams your screen to the model you pick. The first time, one screen says so before any frame is sent, and you accept it once. While it is connected, the menu bar shows what goes where.

| What | Whole screen (default) | Private mode (one app) |
|---|---|---|
| Screen frames | Every window on the display you use | That app's windows only, the rest black |
| Voice | While you hold ⌃Space, or while Live is on | Same |
| Accessibility text | The app being acted on; never password fields | That app only; never password fields |

| Who gets it | What | How often |
|---|---|---|
| Your model (OpenRouter, OpenAI, Anthropic, Google, ChatGPT plan) | Newest frame, task, accessibility text | Once per planning turn |
| Live model (Google by default, or OpenAI) | Voice and screen | While Live is on |
| OpenAI, if its key is saved | Push-to-talk audio; the action and frame for the safety check | Per push to talk; per click or typed text |

A local model keeps it all on your Mac. Settings > Privacy switches between the whole screen and Private mode. There is no telemetry.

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
