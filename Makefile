# Recap — build, test and install shortcuts.

INSTALL_DIR ?= $(HOME)/.local/bin
UNINSTALL_ARGS ?=

.PHONY: build test check install uninstall

build:
	cargo build --release

test:
	cargo test

check:
	cargo check

install:
	./install.sh --prefix "$(INSTALL_DIR)"

uninstall:
	./uninstall.sh --prefix "$(INSTALL_DIR)" $(UNINSTALL_ARGS)
