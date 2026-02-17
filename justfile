build:
	cargo build

release:
	cargo build --release

install: release
	cp target/release/devclean ~/.local/bin/

ci: build
