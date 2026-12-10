OUT_DIR ?= $(CURDIR)/target/near

FACTORY_MANIFEST := factory/Cargo.toml
TOKEN_MANIFEST := token/Cargo.toml

.PHONY: build build-factory build-token build-token-no-registration check clippy-wasm clippy fmt test

build: build-factory build-token build-token-no-registration

build-factory:
	cargo near build reproducible-wasm --manifest-path $(FACTORY_MANIFEST) --out-dir $(OUT_DIR)

build-token:
	cargo near build reproducible-wasm --manifest-path $(TOKEN_MANIFEST) --out-dir $(OUT_DIR)

build-token-no-registration:
	cargo near build reproducible-wasm --variant no_registration --manifest-path $(TOKEN_MANIFEST) --out-dir $(OUT_DIR)/no-registration

check: fmt clippy clippy-wasm test

clippy:
	cargo clippy --locked --workspace --all-targets --all-features --features near-sdk/non-contract-usage

clippy-wasm:
	RUSTFLAGS='--cfg=near' cargo clippy --locked -p defuse-intents-bridge-factory --target wasm32-unknown-unknown --features=contract
	RUSTFLAGS='--cfg=near' cargo clippy --locked -p defuse-intents-bridge-token --target wasm32-unknown-unknown --features=contract
	RUSTFLAGS='--cfg=near' cargo clippy --locked -p defuse-intents-bridge-token --target wasm32-unknown-unknown --features=contract,no-registration

fmt:
	cargo fmt --all --check

test:
	cargo test --locked --workspace --features near-sdk/non-contract-usage
