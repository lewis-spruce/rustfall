# Freefall: one-word entry points. Everything builds inside this folder (target/).
CARGO   ?= cargo
FREEFALL := $(CARGO) run --release --locked -p freefall-brain --
BUNDLE  := clients/macos-app/scripts/bundle.sh

.PHONY: help app brain doctor demo test lint fmt clean

help:
	@echo "make app      build the brain and the Freefall menu-bar app"
	@echo "make brain    run the brain on ws://127.0.0.1:8765 (the app starts one by itself)"
	@echo "make doctor   check permissions, keys and models, with fixes in plain words"
	@echo "make demo     safe dry run in the terminal with the scripted demo model (no key)"
	@echo "make test     every crate's tests"
	@echo "make lint     clippy (warnings are errors) and rustfmt --check"
	@echo "make fmt      format the workspace"
	@echo "make clean    remove build output"

app:
	$(CARGO) build --release --locked -p freefall-brain -p freefall-app
	@if [ -x $(BUNDLE) ]; then $(BUNDLE); else echo "note: $(BUNDLE) not found; binaries are built but not bundled"; fi

brain:
	$(FREEFALL) serve

doctor:
	$(FREEFALL) doctor

demo:
	$(FREEFALL) run --provider fake:demo --decider local --text "show me a dry run"

test:
	$(CARGO) test --workspace --locked

lint:
	$(CARGO) clippy --workspace --all-targets --locked -- -D warnings
	$(CARGO) fmt --all --check

fmt:
	$(CARGO) fmt --all

clean:
	$(CARGO) clean
