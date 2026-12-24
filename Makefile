# Shelf — Native clipboard shelf & cross-device pasteboard engine (Fairly Certain).

.PHONY: run build check fmt fmt-fix clippy test pins path-deps hooks snap migrate install-cli install install-dev open clean

UNAME_S := $(shell uname -s)
CARGO ?= cargo
DIST_CARGO_ENV := env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR

# Auto-wire Ohm's shared build directory and bundled wild linker on Linux x86_64 ONLY for pure
# local development goals. Stock Rust, release/install, hooks, open, clean, and mixed invocations
# stay isolated from Ohm env vars.
OHM_DEV_GOALS := run build check fmt fmt-fix clippy test pins path-deps snap migrate
ifeq ($(RUSTUP_TOOLCHAIN),ohm)
ifneq ($(strip $(MAKECMDGOALS)),)
ifeq ($(filter-out $(OHM_DEV_GOALS),$(MAKECMDGOALS)),)
export CARGO_BUILD_BUILD_DIR ?= $(HOME)/.cache/ohm-build-dir
ifeq ($(shell uname -s)-$(shell uname -m),Linux-x86_64)
export RUSTFLAGS :=
endif
endif
endif
endif
ifeq ($(UNAME_S),Linux)
ifneq ($(wildcard /usr/lib/x86_64-linux-gnu),)
export LD_LIBRARY_PATH := $(if $(LD_LIBRARY_PATH),$(if $(filter /usr/lib/x86_64-linux-gnu,$(subst :, ,$(LD_LIBRARY_PATH))),$(LD_LIBRARY_PATH),$(LD_LIBRARY_PATH):/usr/lib/x86_64-linux-gnu),/usr/lib/x86_64-linux-gnu)
endif
export RUST_MIN_STACK ?= 8388608
endif

SCENE ?= default
THEME ?= dark
SNAP_OUT ?= /tmp/shelf-$(SCENE)-$(THEME).png
INSTALL_DIR ?= /Applications

run:
	$(CARGO) run -p shelf-desktop

build:
	$(CARGO) build --workspace

fmt:
	$(CARGO) fmt --all -- --check

fmt-fix:
	$(CARGO) fmt --all

clippy:
	$(CARGO) clippy --workspace --all-targets -- -D warnings

test:
	$(CARGO) test --workspace

pins:
	python3 scripts/check-rune-pins.py --self-test
	python3 scripts/check-rune-pins.py

path-deps:
	python3 scripts/check-path-deps.py

check: pins path-deps fmt clippy test

hooks:
	@current="$$(git config --get core.hooksPath || true)"; \
	if [ -n "$$current" ] && [ "$$current" != ".githooks" ] && [ "$${FORCE:-0}" != "1" ]; then \
		echo "error: core.hooksPath is already set to '$$current' (re-run with FORCE=1 to override)" >&2; \
		exit 1; \
	fi; \
	git config core.hooksPath .githooks

snap:
	$(CARGO) run -p shelf-desktop -- --snap "$(SNAP_OUT)" --scene "$(SCENE)" --theme "$(THEME)"

PASTE_BACKUP ?= $(HOME)/Backups/paste-setapp-2026-12-24
SHELF_DATA ?= $(HOME)/Library/Application Support/dev.fairlycertain.shelf

migrate:
	$(CARGO) run -p shelf-migrate -- --source "$(PASTE_BACKUP)" --dest "$(SHELF_DATA)" --report "$(SHELF_DATA)/paste-migration-report.json"

install-cli:
	$(DIST_CARGO_ENV) $(CARGO) build --release -p shelf-cli
	mkdir -p "$(HOME)/.local/bin"
	cp target/release/shelf "$(HOME)/.local/bin/shelf"
	chmod 755 "$(HOME)/.local/bin/shelf"

install:
ifeq ($(UNAME_S),Linux)
	$(DIST_CARGO_ENV) bash scripts/install-linux.sh
else
	$(DIST_CARGO_ENV) bash scripts/install-macos.sh --profile release --dir "$(INSTALL_DIR)" --open
endif

install-dev:
ifeq ($(UNAME_S),Linux)
	$(DIST_CARGO_ENV) bash scripts/install-linux.sh --profile dev
else
	$(DIST_CARGO_ENV) bash scripts/install-macos.sh --profile dev --dir "$(INSTALL_DIR)" --open
endif

open:
	open -a "$(INSTALL_DIR)/Shelf.app"

clean:
	$(CARGO) clean
