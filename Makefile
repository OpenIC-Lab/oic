.PHONY: build test cross clean

build:
	./scripts/build.sh

test:
	cargo test

cross:
	./scripts/build.sh --all

clean:
	cargo clean
	rm -rf dist
