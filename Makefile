# Recap — build, test and install shortcuts (Blood toolchain).

INSTALL_DIR ?= $(HOME)/.local/bin
UNINSTALL_ARGS ?=
BLOOD ?= $(HOME)/.blood/bin/blood

# Blood 0.0.28 needs Clang 17+ to link on macOS (Apple clang 16 fails on
# _inline-asm). Linux links with the system Clang 16+.
UNAME_S := $(shell uname -s)
ifeq ($(UNAME_S),Darwin)
XCODE_CLANG ?= /Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang
BLOOD_CC ?= $(XCODE_CLANG)
else
BLOOD_CC ?= clang
endif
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
	./install.sh --from-source --prefix "$(INSTALL_DIR)"

uninstall:
	./uninstall.sh --prefix "$(INSTALL_DIR)" $(UNINSTALL_ARGS)
