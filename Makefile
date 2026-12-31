# Recap — build, test and install shortcuts (Blood toolchain).

INSTALL_DIR ?= $(HOME)/.local/bin
UNINSTALL_ARGS ?=
BLOOD ?= $(HOME)/.blood/bin/blood
XCODE_CLANG ?= /Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang
BLOOD_CC ?= $(XCODE_CLANG)
export BLOOD_CC

.PHONY: build test check lint parity install uninstall

build:
	$(BLOOD) build recap.main -o target/recap

test:
	$(BLOOD) test

check:
	$(BLOOD) check

lint:
	$(BLOOD) lint

parity:
	./scripts/parity.sh

install:
	./install.sh --prefix "$(INSTALL_DIR)"

uninstall:
	./uninstall.sh --prefix "$(INSTALL_DIR)" $(UNINSTALL_ARGS)
