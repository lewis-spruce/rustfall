# rustfall-browser

The rustfall client on a headless Chromium, and an end-to-end eval harness.

It answers one question: does the real brain complete real tasks? It runs the
unchanged client session from `rustfall-client-core` against a headless
browser, so nothing touches your desktop, mouse, keyboard, keychain or
logged-in accounts. Every task gets a fresh browser with an empty profile.

## How it works

- **Backends** (`src/backends.rs`): the client's OS seams on one page, over the
  Chrome DevTools Protocol.
  - Capture: `Page.captureScreenshot` as one 1280x800 display at scale 1.
    Chromium writes JPEGs with one scan per colour component. The ChatGPT-plan
    model reads y about twice too large on those, so each frame is re-encoded
    as one interleaved scan, the way the Mac client and the brain write JPEGs.
  - Accessibility: visible controls, headings and images read by injected JS
    (`src/ax.js`), with macOS roles (`AXButton`, `AXTextField`, ...).
    `press`, `focus` and `type #N` reach the element that was listed.
  - Input: every planned event becomes `Input.dispatchMouseEvent`,
    `Input.dispatchKeyEvent` or `Input.insertText` (`src/input.rs`).
    `cmd` means the Mac command key. macOS editing combos (cmd+a, option+delete)
    run Chromium's editing commands. Headless Chromium has no window chrome,
    so the harness plays it:
    - cmd+l and cmd+t open a fake address bar drawn over the page.
    - cmd+r reloads.
    - cmd+[ and cmd+] go back and forward.
    - cmd+w and cmd+q do nothing.
  - Opener: `open "site.com"` loads the address, and `open "Chromium"` is fine.
    Anything else is `open_not_found`.
  - One app, "Chromium", is always in front.
- **Mock sites** (`sites/`): plain HTML and JS served on 127.0.0.1. State lives
  in localStorage so checks can read it.
  - `chat/`: Slack-like, with days of history, threads (hover actions) and
    editing your own messages.
  - `calendar/`: Google-Calendar-like. Today is fixed at Thu 17 Dec 2026.
    Events open to be edited or deleted.
  - `people/`: LinkedIn-like, with look-alike names.
  - `shop/`: filters, product options, basket steppers, discount codes and checkout.
  - `board/`: Trello-like, with a scrolling column, a card dialog and an archive tab.
  - Every site has an Apps launcher (bottom left) to the others. They share
    one origin, so a check can read any site's localStorage.
- **Suites** (`suites/`): a task text, a start URL, and a JavaScript
  `check` run in the page when the task ends. The model's own "done" never counts.
  - `default.json`: one everyday task per site, plus lichess.
  - `hard.json`: long and cross-site flows, threads, edits and moves,
    distractors, exact typed data, a question answered in words, a
    Wikipedia lookup and a stretch chess game.

## Run it

You need Chromium. Playwright's download is found by itself:

```sh
npx playwright install chromium
```

Otherwise set `RUSTFALL_CHROME=/path/to/chrome`.

Build the brain, then run the suite:

```sh
cargo build --release --locked -p rustfall-brain
cargo run -p rustfall-browser -- eval
```

By default `eval` starts a fresh `target/release/rustfall serve` for each task,
with `--provider chatgpt: --decider local`. That uses your ChatGPT plan through
the signed-in Codex CLI (`codex login`), so no API key is needed.

Other ways to run it:

```sh
cargo run -p rustfall-browser -- eval --only chat-dm-priya,shop-headphones-checkout
cargo run -p rustfall-browser -- eval --spawn-brain "--provider openai:gpt-5 --decider local"
cargo run -p rustfall-browser -- eval --brain ws://127.0.0.1:8765/v1/session   # a brain you started
cargo run -p rustfall-browser -- eval --scope app      # Private mode: the model also gets the element table
cargo run -p rustfall-browser -- eval --offline --no-stretch
cargo run -p rustfall-browser -- eval --suite hard --repeat 3            # pass rates over 3 runs
cargo run -p rustfall-browser -- eval --brain-bin /tmp/base/target/release/rustfall   # another brain build
cargo run -p rustfall-browser -- eval --help
```

The spawned brain inherits the environment, so brain settings such as
`RUSTFALL_MAX_TURNS=200` reach it. The stretch chess task needs that,
because a whole game is more than the default 40 turns.

The spawned brain is kept apart from yours:

- It gets its own token.
- `RUSTFALL_DATA_DIR` is set, so none of your tasks or memory are used.
- `RUSTFALL_EXIT_WITH_APP` is set, so it dies with the harness.
- Its run logs go to the output folder.

### Scope

- **`--scope screen`** (the default) is whole-screen like the Mac app. The model
  sees only pixels. The element table goes to the brain's safety gate only.
- **`--scope app`** binds the session to the browser (Private mode). The model
  also sees the element table and may use `press #N`. A web address cannot be
  opened in this mode (the client contract), so start tasks on the right site.

### Confirmations

The brain asks before some commands (sends, Return in a text field, and with
`--decider local` many more). The harness approves each one, as a user who
wants the task done would, and records it. Use `--confirm deny` to refuse
them, or `--confirm off` to tell the brain not to ask.

## Output

Results go to `target/browser-eval/<time>/`, or to `--out DIR`:

- `results.json` and `results.txt`: every task, plus the table printed at the end.
  With `--repeat N`, each run is in `<task>/run-K/`, and a second table gives
  each task's pass rate, median time and turns, and the confirmations asked for.
  `results.json` names the brain binary used.
- `<task>/result.json`: the full record for one task:
  - pass/fail and the check's detail
  - how the task ended (`done`, `stopped`, `timeout`, ...)
  - wall time
  - planner turns (from the run log)
  - every line the brain sent and every command result
  - what the brain said
  - confirmations and errors
- `<task>/final.jpg`: the page when it was judged.
- `<task>/frames/`: every distinct frame sent to the brain.
- `<task>/runs/*.jsonl`: the brain's run log. Each turn shows what the model
  was told (`context`) and what it wrote (`turn_done.text`).
- `<task>/brain.log`: the spawned brain's output.

The exit code is 0 when every task not marked as a stretch task passed.

## Debugging a page

```sh
cargo run -p rustfall-browser -- sites                       # serve the mock sites to look at
cargo run -p rustfall-browser -- elements /shop/             # the element table a page gives
cargo run -p rustfall-browser -- shot https://lichess.org x.jpg
cargo run -p rustfall-browser -- replay target/browser-eval/<time>/<task>/result.json   # re-post its lines, timed
```

## Tests

`cargo test --workspace` runs the unit tests: key and event mapping, the check
runner, the suite and the site server. It needs no browser.

The browser tests drive each mock site's golden path through the input
backend. They check that the suite's own check flips from fail to pass. They
are opt-in:

```sh
cargo test -p rustfall-browser --test e2e -- --ignored --test-threads 1
```

## Adding a task

Add an entry to `suites/default.json`, or to a suite of your own passed with `--suite`:

```json
{
  "name": "my-task",
  "start_url": "/shop/",
  "task": "what the user would type",
  "check": "return { pass: shopState().orders.length === 1, detail: '...' }",
  "timeout_s": 240
}
```

- `start_url` starting with `/` is on the mock site server.
- `check` is an expression, or a function body when it contains `return`.
  Read state with `localStorage.getItem(...)` when the task may end on
  another site.
- `"answer_check": "regex"` judges a question: the regex (JavaScript,
  case-insensitive) must match what the brain said or its done summary.
  `"answer_reject"` must not match (a hedge naming wrong candidates too).
  A task needs a `check`, an `answer_check`, or both.
- `setup` runs in the start page, which is then reloaded.
- The harness refuses a check that already passes before the task starts.
- `"online": true` marks a task that needs the internet.
- `"stretch": true` keeps a task out of the main score.
