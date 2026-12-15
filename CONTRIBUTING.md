# Contributing

Thanks for helping. A few rules keep this project safe to run on people's machines.

## Issues first

Pull requests are limited to collaborators. Open an issue first to report a bug or propose a change; if it fits, a collaborator picks it up or invites you.

## Setup

You need Rust (`rustup`) and, on macOS, the Command Line Tools. From the repo root:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

`make lint` and `make test` run the same. The client end-to-end tests build and start the brain (`rustfall serve --test-brain`) by themselves; set `RUSTFALL_BRAIN_BIN` to use a binary you built.

## Rules

1. **Tests stay offline.** No network, no real screen capture or input. Use the fake providers and deciders (`brain/src/providers/fake.rs`, `brain/src/decide/fake.rs`), the fake OS backends (`clients/core/src/fakes.rs`), local loopback stubs and synthetic frames.
2. **Dry-run stays the default.** Anything that injects input goes through the executor, the safety gate and the kill switch (Esc twice).
3. **No vendor SDKs.** Provider adapters speak HTTP or WebSocket directly, implement the `Provider` trait in `brain/src/providers/base.rs`, record timing, and never put keys in errors.
4. **No remote telemetry or analytics,** ever. Local JSONL only.
5. **Pin exact versions** (`=x.y.z`) for any new dependency, commit the `Cargo.lock` change, and explain why it is needed.
6. **No secrets in code, tests, fixtures or git history.**

## Adding a provider

1. Add `brain/src/providers/<vendor>.rs` implementing `Provider`.
2. Register the vendor in `get_provider` in `brain/src/providers/mod.rs`.
3. Add its key variable to `DEFAULT_KEY_ENVS` in `brain/src/config.rs`, and a base URL if needed.
4. Add a mocked streaming test under `brain/tests/`.

## Adding a decider

Implement the `Decider` trait from `brain/src/decide/base.rs` in `brain/src/decide/<name>.rs`, register it in `brain/src/decide/mod.rs`, and test it against a local stub.

## Protocol and clients

The wire contract is `protocol/rustfall-protocol.v1.json`. Change it first, then the brain and `clients/core/src/protocol.rs`; see `protocol/README.md`. Client layout and rules: `clients/README.md`. Keep OS calls behind `cfg(target_os = ...)` so the shared crates build and test everywhere.

## Style

`cargo fmt` with the root `rustfmt.toml`, clippy clean, small modules, comments that say why.
