CARGO ?= cargo
# The crates come from the local cache; pass CARGO_FLAGS= to let cargo download them.
CARGO_FLAGS ?= --offline

.PHONY: test install uninstall rust test-rust clippy

test:
	$(CARGO) test -q $(CARGO_FLAGS)

rust:
	$(CARGO) build --release -q $(CARGO_FLAGS)

test-rust: rust test

clippy:
	$(CARGO) clippy -q $(CARGO_FLAGS) -- -D warnings

install:
	./install.sh

uninstall:
	./uninstall.sh
