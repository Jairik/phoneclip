PREFIX  ?= $(HOME)/.local
BINDIR  ?= $(PREFIX)/bin
DESTDIR ?=
CARGO   ?= cargo
VERSION := $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

.PHONY: build build-terminal test install uninstall benchmark dist clean

build:
	$(CARGO) build --release --locked

# Terminal-only binary (no Wayland window, no libxkbcommon).
build-terminal:
	$(CARGO) build --release --locked --no-default-features

test:
	$(CARGO) fmt --check
	$(CARGO) clippy --all-targets --locked -- -D warnings
	$(CARGO) test --locked

install: build
	install -Dm755 target/release/phoneclip "$(DESTDIR)$(BINDIR)/phoneclip"
	@echo "installed $(DESTDIR)$(BINDIR)/phoneclip"

uninstall:
	rm -f "$(DESTDIR)$(BINDIR)/phoneclip"

benchmark:
	scripts/benchmark.sh

# Prebuilt tarball for machines without a Rust toolchain.
dist: build
	rm -rf dist/phoneclip-$(VERSION)
	mkdir -p dist/phoneclip-$(VERSION)/docs
	cp target/release/phoneclip README.md LICENSE OFL-NotoSans.txt config.example.toml dist/phoneclip-$(VERSION)/
	cp -r docs/screenshots dist/phoneclip-$(VERSION)/docs/
	cp -r contrib dist/phoneclip-$(VERSION)/
	tar -C dist -czf dist/phoneclip-$(VERSION)-x86_64-linux.tar.gz phoneclip-$(VERSION)
	@echo "dist/phoneclip-$(VERSION)-x86_64-linux.tar.gz"

clean:
	$(CARGO) clean
	rm -rf dist
