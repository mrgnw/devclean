build:
	cargo build

release:
	cargo build --release

install: release
	install -m 755 target/release/devclean "$HOME/.cargo/bin/devclean"

check:
	cargo check

test:
	cargo test

fmt:
	cargo fmt

ci:
	cargo fmt --check
	cargo test
	cargo check
