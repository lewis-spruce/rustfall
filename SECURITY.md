# Security

rustfall can see your screen and, in `--live` mode or the app's Background and Drive modes, control apps, your mouse and your keyboard. Treat it like any tool with those powers.

## Reporting a vulnerability

Report privately through GitHub's private vulnerability reporting: the **Security** tab of [lewis-spruce/rustfall](https://github.com/lewis-spruce/rustfall/security), then **Report a vulnerability**. Do not open a public issue for vulnerabilities. We aim to reply within 7 days.

## What the project guarantees

- **Disclosure first.** The app says on one screen, accepted once, what it sends and to whom before any frame is sent; the menu bar shows it while it runs. Private mode sends one app only. The command line injects nothing unless you pass `--live` and confirm at the prompt.
- **Kill switch.** Esc twice within 1 s stops the run and releases held keys. Real mouse or keyboard input pauses the agent. `--live` refuses to start if the listen-only input tap cannot be installed.
- **Confirmation for irreversible actions.** Sending a message or email, deleting, purchases and payments, and entering credentials ask first (the user can turn confirmations off). See the Safety section of the README.
- **Passwords stay out.** Password and secure text field values are never read or sent.
- **No remote telemetry.** Timing logs are local JSONL files under `runs/`. Nothing is sent anywhere except the model and decision providers you configure.
- **No keys on disk.** Keys are read from environment variables at call time, or from the login Keychain by the app. Config files only name the variable. Logs record variable names, never values. Provider errors are scrubbed of keys.
- **Pinned dependencies.** Every direct dependency is pinned to an exact version (`=x.y.z`) in `Cargo.toml`, every transitive one is fixed with its checksum in `Cargo.lock`, and builds and CI use `--locked`. CI actions are pinned by commit.

## What you should know

- The deny rules (dangerous shell text such as `sudo`, `rm -rf` or `curl | sh`) are best-effort pattern matching, not a security boundary. An obfuscated command can get past them; a bypass of the deny regex alone is not treated as a vulnerability. Confirmations and dry-run are the controls to rely on.
- Screenshots of your screen are sent to the model provider you choose, and to the decision provider for risk and verification checks. Use a local model (`ollama:`) if that is not acceptable.
- `runs/*.jsonl` contains the prompts, typed text and model output. Keep it private.
- `rustfall run` captures the whole display minus its own windows. `--exclude-app` is refused rather than ignored. To keep an app out of capture (for example a password manager), use the app's Private mode, which sends one app only.
- Grant Screen Recording, Accessibility and Input Monitoring only to the terminal or app you run it from.
