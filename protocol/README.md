# rustfall protocol

`rustfall-protocol.v1.json` is the client-brain wire contract as JSON Schema
(draft 2020-12). One WebSocket per session at `ws://127.0.0.1:8765/v1/session`.
Each text frame is one JSON envelope `{type, id, session, ts, data}` and
validates against the schema; binary frames carry media with a 13-byte header
(`x-media`).

## Connecting

The handshake authenticates both ends with a token that never goes on the
wire. The client sends a fresh nonce (`x-rustfall-nonce`, 16+ random bytes in
lowercase hex) and `Authorization: Rustfall-Proof <hex>`, the HMAC-SHA256 of
`rustfall-client-v1:<nonce>` keyed with the token. A missing or wrong proof,
or a nonce the brain has already seen, gets 401 (a request with an `Origin`
header gets 403 first). The brain answers with `x-rustfall-server-proof`, the
HMAC-SHA256 of `rustfall-server-v1:<nonce>`; the client sends nothing until
that checks out. The token is 32 random bytes in hex, new for every brain launch:

- rustfall.app makes one when it starts the brain and hands it to the brain
  and its own client (`RUSTFALL_BRAIN_TOKEN` in the brain's environment).
- A brain started without `RUSTFALL_BRAIN_TOKEN` makes its own.
- Either way the brain writes it owner-only (0600) to
  `~/.rustfall/brain-<port>.token` and removes it on exit, so a client of a
  brain already running on this machine reads it from there.

The brain never prints the token. `--remote-brain` changes only the listen
address; the proofs are still required, and the remote client gets the token
out of band.

## What the file holds

- `$defs/Envelope`: the envelope, the list of event types, and which `data`
  schema each type uses. Brain frames always carry `id`, `session` and `ts`.
- One `$defs` entry per payload, with `x-events` (the event names that use it),
  `x-direction` (`client-to-brain` or `brain-to-client`) and `examples`.
- `x-media`, `x-modes` (`dry-run` is the default), `x-capabilities`,
  `x-client-errors` and `x-observed-via`: the enumerations clients share.

Unknown fields are rejected (`additionalProperties: false`), so a field added
on one side and not here fails the tests.

## Who checks it

| Side | Test |
|---|---|
| Brain | `brain/tests/server_session.rs` and `brain/tests/server_support/schema.rs`: every frame of fake sessions validates against the schema, the media header and modes match |
| Clients | `clients/core/tests/spec.rs`: events, media header, modes, client payload keys, brain examples parse; `clients/macos/tests/brain_e2e.rs` validates every frame the macOS client sends |

`cargo test --workspace --locked` runs them all.

## Changing the protocol

1. Edit the schema first, with an example for any new payload.
2. Update the brain and `clients/core/src/protocol.rs`.
3. `cargo test --workspace --locked`. A new optional field keeps v1; removing or renaming a
   field, or changing what a field means, needs v2 at a new path.

## Rules every client keeps

- Dry-run is the default mode: plan every event, post nothing.
- Full-screen capture is the default; Private mode binds to one app instance
  (pid plus start time) and fails closed (no window, no frame; a foreign frame
  or a reused pid stops capture for good).
- Accessibility reads only the bound target. Secure text fields and everything
  under them are never read or listed. Another app's name never goes to the
  brain (`client.state.frontmost_app` is the target's name or null).
- Exception, whole-screen mode: a client that advertises `ax.elements.frontmost`
  sends element tables (`ax.elements` with `app`) for the frontmost app, so the
  safety gate knows the field or button under a click. Secure fields are listed
  without a value (subrole `AXSecureTextField`), nothing below them. The brain
  uses these tables only for safety checks, never shows them to the model, and
  ignores one whose `app` is not the frontmost app or that is older than the frame.
- Esc twice stops everything (`computer.input.nack` with scope `escape`).
- A client without UI denies every `confirm.request`.
- The brain listens on loopback only unless the user opts into a remote brain,
  and both ends of every connection prove they hold the brain token.
