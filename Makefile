# Shelf — Native clipboard shelf & cross-device pasteboard engine (Fairly Certain).

.PHONY: run build check fmt fmt-fix clippy test pins path-deps perf-guards scripts-test hooks climb climb-build climb-log climb-keep climb-budget polish tokens snap qa-linux qa-remote migrate install-cli install-sense install install-app install-release install-dev install-dev-app open clean

UNAME_S := $(shell uname -s)
CARGO ?= cargo
DIST_CARGO_ENV := env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR

# Auto-wire Ohm's shared build directory and bundled wild linker on Linux x86_64 ONLY for pure
# local development goals. Stock Rust, release/install, hooks, open, clean, and mixed invocations
# stay isolated from Ohm env vars.
OHM_DEV_GOALS := run build check fmt fmt-fix clippy test pins path-deps perf-guards scripts-test climb-budget tokens snap qa-linux migrate install-dev install-dev-app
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
QA_OUT ?= /tmp/shelf-linux-qa
QA_HOST ?= linux-host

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

perf-guards:
	python3 scripts/check-perf-guards.py --self-test
	python3 scripts/check-perf-guards.py

scripts-test:
	python3 scripts/climb.py --self-test
	python3 scripts/polish.py --self-test
	python3 scripts/check-design-tokens.py --self-test
	python3 scripts/check-android-guards.py --self-test
	python3 scripts/check-android-guards.py
	python3 mobile/scripts/check-mobile-shells.py --self-test
	python3 mobile/scripts/check-mobile-shells.py
	python3 scripts/check-public-hygiene.py --self-test
	python3 scripts/check-public-hygiene.py

# Work budgets (`perf/budget.json`) are ordinary tests in crates/shelf-climb, so `test` holds them.
check: pins path-deps perf-guards scripts-test tokens fmt clippy test

# Speed, one area at a time. The rules are at the top of scripts/climb.py.
#   make climb AREA=search                    this build against the baseline
#   make climb AREA=search OLD=dir NEW=dir    two builds, taking turns
#   make climb AREA=open TIMINGS=file         what the running app stamped: open step search-box
#                                             paste
#   make climb AREA=idle PID=n                wake-ups or footprint of a running app
#   make climb-log AREA=search WHY="..."      log an attempt that was thrown away
#   make climb-keep AREA=search WHY="..."     log it as kept and move the baseline
AREA ?= search
SET ?= tuning
NEW ?= target/release
climb-build:
	$(DIST_CARGO_ENV) $(CARGO) build --release -p shelf-climb
	$(DIST_CARGO_ENV) $(CARGO) build --release -p shelf-cli

ifneq ($(TIMINGS)$(PID),)
climb:
	python3 scripts/climb.py desktop "$(AREA)" $(if $(TIMINGS),--timings "$(TIMINGS)") $(if $(PID),--pid "$(PID)")
else
climb: $(if $(filter target/release,$(NEW)),climb-build)
	python3 scripts/climb.py run "$(AREA)" --set "$(SET)" --new "$(NEW)" $(if $(OLD),--old "$(OLD)")
endif

climb-log:
	python3 scripts/climb.py log "$(AREA)" thrown "$(WHY)"

climb-keep:
	python3 scripts/climb.py keep "$(AREA)" "$(WHY)" --new "$(NEW)"

# Every scene at every size, checked by machine, and one picture of them all. Not in `check` until
# the scenes pass. ONLY=name draws one scene.
POLISH_OUT ?= target/polish
POLISH_BIN ?= target/release/shelf-desktop
polish:
	$(DIST_CARGO_ENV) $(CARGO) build --release -p shelf-desktop
	uv run --quiet --script scripts/polish.py --bin "$(POLISH_BIN)" --out "$(POLISH_OUT)" $(if $(ONLY),--scene "$(ONLY)")

tokens:
	python3 scripts/check-design-tokens.py

climb-budget:
	SHELF_WRITE_BUDGET=1 $(CARGO) test -p shelf-climb --test budget

hooks:
	@current="$$(git config --get core.hooksPath || true)"; \
	if [ -n "$$current" ] && [ "$$current" != ".githooks" ] && [ "$${FORCE:-0}" != "1" ]; then \
		echo "error: core.hooksPath is already set to '$$current' (re-run with FORCE=1 to override)" >&2; \
		exit 1; \
	fi; \
	git config core.hooksPath .githooks

snap:
	$(CARGO) run -p shelf-desktop -- --snap "$(SNAP_OUT)" --scene "$(SCENE)" --theme "$(THEME)"

qa-linux:
	$(CARGO) build -p shelf-desktop -p shelf-cli
	python3 scripts/qa-linux-smoke.py \
		--desktop-bin target/debug/shelf-desktop \
		--cli-bin target/debug/shelf \
		--out "$(QA_OUT)"

qa-remote:
	ssh "$(QA_HOST)" 'cd ~/shelf && git pull --ff-only && RUSTUP_TOOLCHAIN=ohm make check && RUSTUP_TOOLCHAIN=ohm make qa-linux'

PASTE_BACKUP ?= $(HOME)/Backups/paste-export
SHELF_DATA ?= $(HOME)/Library/Application Support/dev.fairlycertain.shelf

migrate:
	$(CARGO) run -p shelf-migrate -- --source "$(PASTE_BACKUP)" --dest "$(SHELF_DATA)" --report "$(SHELF_DATA)/paste-migration-report.json"

install-cli:
	$(DIST_CARGO_ENV) $(CARGO) build --release -p shelf-cli
	mkdir -p "$(HOME)/.local/bin"
	install -m 755 "$${CARGO_TARGET_DIR:-target}/release/shelf" "$(HOME)/.local/bin/.shelf.new"
	mv -f "$(HOME)/.local/bin/.shelf.new" "$(HOME)/.local/bin/shelf"

install-sense:
ifeq ($(UNAME_S),Linux)
	$(DIST_CARGO_ENV) $(CARGO) build --release -p shelf-sense --features oar-ocr,embed-onnx
	mkdir -p "$(HOME)/.local/bin"
	install -m 755 "$${CARGO_TARGET_DIR:-target}/release/shelf-sense" "$(HOME)/.local/bin/.shelf-sense.new"
	mv -f "$(HOME)/.local/bin/.shelf-sense.new" "$(HOME)/.local/bin/shelf-sense"
else
	$(DIST_CARGO_ENV) $(CARGO) build --release -p shelf-sense --features embed-onnx
	mkdir -p "$(HOME)/.local/bin"
	install -m 755 "$${CARGO_TARGET_DIR:-target}/release/shelf-sense" "$(HOME)/.local/bin/.shelf-sense.new"
	mv -f "$(HOME)/.local/bin/.shelf-sense.new" "$(HOME)/.local/bin/shelf-sense"
	swiftc -O -target "$$(uname -m)-apple-macos26.0" crates/shelf-sense/macos/shelf-vision-ocr.swift -o "$(HOME)/.local/bin/.shelf-vision-ocr.new"
	chmod 755 "$(HOME)/.local/bin/.shelf-vision-ocr.new"
	mv -f "$(HOME)/.local/bin/.shelf-vision-ocr.new" "$(HOME)/.local/bin/shelf-vision-ocr"
endif

install:
ifeq ($(UNAME_S),Linux)
	$(DIST_CARGO_ENV) bash scripts/install-linux.sh --profile fast-release --no-deps
else
	$(DIST_CARGO_ENV) bash scripts/install-macos.sh --profile fast-release --dir "$(INSTALL_DIR)" --open
endif

install-app:
ifeq ($(UNAME_S),Linux)
	$(DIST_CARGO_ENV) bash scripts/install-linux.sh --profile fast-release --no-deps --app-only
else
	$(DIST_CARGO_ENV) bash scripts/install-macos.sh --profile fast-release --app-only --dir "$(INSTALL_DIR)" --open
endif

install-release:
ifeq ($(UNAME_S),Linux)
	$(DIST_CARGO_ENV) bash scripts/install-linux.sh --profile release --no-deps
else
	$(DIST_CARGO_ENV) bash scripts/install-macos.sh --profile release --dir "$(INSTALL_DIR)" --open
endif

install-dev:
ifeq ($(UNAME_S),Linux)
	bash scripts/install-linux.sh --profile dev --no-deps
else
	bash scripts/install-macos.sh --profile dev --dir "$(INSTALL_DIR)" --open
endif

install-dev-app:
ifeq ($(UNAME_S),Linux)
	bash scripts/install-linux.sh --profile dev --no-deps --app-only
else
	bash scripts/install-macos.sh --profile dev --app-only --dir "$(INSTALL_DIR)" --open
endif

open:
	open -a "$(INSTALL_DIR)/Shelf.app"

clean:
	$(CARGO) clean
