.PHONY: fmt fmt-check clippy test check build run

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

clippy:
	cargo clippy --all-targets -- -D warnings

test:
	cargo test

check: fmt-check clippy test

build:
	cargo build --release

run:
	cargo run
