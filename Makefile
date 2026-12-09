CARGO ?= cargo
NPM ?= npm

.PHONY: check test packages all

all: check test packages

check:
	cd crates && $(CARGO) check --workspace --offline

test:
	cd crates && $(CARGO) test --workspace --offline

packages:
	$(NPM) test --prefix packages/mobile-bridge
	$(NPM) run smoke --prefix packages/protocol-cli
