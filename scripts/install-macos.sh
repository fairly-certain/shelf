#!/usr/bin/env bash
# Build, bundle, sign, and install Shelf.app on macOS.
#
# Everything is made ready first. Then whatever has Shelf's history open is stopped, the app is
# replaced in one step and started again. If something will not stop, nothing is replaced.
#
# Usage:
#   scripts/install-macos.sh [--profile fast-release|release|dev] [--dir /Applications] [--app-only] [--open]

set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "install-macos.sh only runs on macOS." >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

PROFILE="${PROFILE:-fast-release}"
INSTALL_DIR="${INSTALL_DIR:-/Applications}"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_DIR/target}"
HISTORY="${SHELF_DATA_DIR:-$HOME/Library/Application Support/dev.fairlycertain.shelf}/history.sqlite"
APP_NAME="Shelf.app"
BIN_NAME="shelf-desktop"
BUNDLE_ID="${BUNDLE_ID:-dev.fairlycertain.shelf}"
INBOX_AGENT_LABEL="${BUNDLE_ID}.inbox"
INBOX_AGENT_PLIST="${HOME}/Library/LaunchAgents/${INBOX_AGENT_LABEL}.plist"
INBOX_AGENT_WAS_LOADED=0
CODESIGN_IDENTITY="${CODESIGN_IDENTITY:-}"
OPEN_AFTER=0
APP_ONLY=0

detect_codesign_identity() {
  local identities pattern found
  identities="$(security find-identity -v -p codesigning 2>/dev/null || true)"
  for pattern in "Fairly Certain Dev" "Apple Development:" "Developer ID Application:"; do
    found="$(printf '%s\n' "$identities" | sed -n "s/.*\"\\([^\"]*${pattern}[^\"]*\\)\".*/\\1/p" | head -n 1)"
    if [[ -n "$found" ]]; then
      printf '%s\n' "$found"
      return 0
    fi
  done
  printf '%s\n' "-"
}

if [[ -z "$CODESIGN_IDENTITY" ]]; then
  CODESIGN_IDENTITY="$(detect_codesign_identity)"
fi

while [[ $# -gt 0 ]]; do
  case "$1" in
    --profile)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "Missing value for --profile" >&2
        exit 2
      fi
      PROFILE="$2"
      shift 2
      ;;
    --dir)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "Missing value for --dir" >&2
        exit 2
      fi
      INSTALL_DIR="$2"
      shift 2
      ;;
    --app-only)
      APP_ONLY=1
      shift
      ;;
    --open)
      OPEN_AFTER=1
      shift
      ;;
    -h|--help)
      sed -n '2,8p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

case "$PROFILE" in
  fast-release)
    CARGO_PROFILE="fast-release"
    TARGET_SUBDIR="fast-release"
    ;;
  release)
    CARGO_PROFILE="release"
    TARGET_SUBDIR="release"
    ;;
  dev|debug)
    CARGO_PROFILE="dev"
    TARGET_SUBDIR="debug"
    ;;
  *)
    echo "Unsupported profile: $PROFILE (use fast-release, release, or dev)" >&2
    exit 2
    ;;
esac

mkdir -p "$INSTALL_DIR" "$HOME/.local/bin"
INSTALL_DIR="$(cd "$INSTALL_DIR" && pwd -P)"
DEST_APP="$INSTALL_DIR/$APP_NAME"

if [[ "$APP_ONLY" -eq 1 ]]; then
  if [[ ! -x "$DEST_APP/Contents/MacOS/shelf" || ! -x "$DEST_APP/Contents/MacOS/shelf-sense" ]]; then
    echo "--app-only requires an existing installed $DEST_APP with shelf and shelf-sense companions; run without --app-only first." >&2
    exit 1
  fi
fi

# Cargo looks for its config from the current folder, not from --manifest-path, so pass it.
# Keep Ohm active for `dev` installs; strip Ohm env vars for `fast-release` and `release`.
run_cargo_build() {
  if [[ "$CARGO_PROFILE" == "dev" ]]; then
    cargo build --config "$REPO_DIR/.cargo/config.toml" --manifest-path "$REPO_DIR/Cargo.toml" "$@" --profile "$CARGO_PROFILE"
  else
    env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR \
      cargo build --config "$REPO_DIR/.cargo/config.toml" --manifest-path "$REPO_DIR/Cargo.toml" "$@" --profile "$CARGO_PROFILE"
  fi
}

# Build separately so `shelf` CLI and `shelf-sense` do not unify `rune-objc` GUI features
# (`av-foundation`, `core-media`, `core-text`, `core-video`, `io-surface`, `metal`, `quartz-core`)
# or ONNX dependencies.
if [[ "$APP_ONLY" -eq 1 ]]; then
  echo "Building $BIN_NAME ($PROFILE, --app-only)..."
  run_cargo_build -p "$BIN_NAME"
else
  echo "Building $BIN_NAME, shelf CLI, and shelf-sense ($PROFILE)..."
  run_cargo_build -p "$BIN_NAME"
  run_cargo_build -p shelf-cli
  run_cargo_build -p shelf-sense --features embed-onnx
fi

BIN_PATH="$TARGET_DIR/$TARGET_SUBDIR/$BIN_NAME"
if [[ ! -x "$BIN_PATH" ]]; then
  echo "Expected binary at $BIN_PATH" >&2
  exit 1
fi

if [[ "$APP_ONLY" -eq 1 ]]; then
  CLI_BIN_PATH="$DEST_APP/Contents/MacOS/shelf"
  SENSE_BIN_PATH="$DEST_APP/Contents/MacOS/shelf-sense"
else
  CLI_BIN_PATH="$TARGET_DIR/$TARGET_SUBDIR/shelf"
  SENSE_BIN_PATH="$TARGET_DIR/$TARGET_SUBDIR/shelf-sense"
  if [[ ! -x "$CLI_BIN_PATH" ]]; then
    echo "Expected CLI binary at $CLI_BIN_PATH" >&2
    exit 1
  fi
  if [[ ! -x "$SENSE_BIN_PATH" ]]; then
    echo "Expected shelf-sense binary at $SENSE_BIN_PATH" >&2
    exit 1
  fi
fi

PKG_VERSION="$(awk -F'"' '/^version = /{print $2; exit}' "$REPO_DIR/Cargo.toml")"
if ! [[ "$PKG_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Cargo.toml version '$PKG_VERSION' must be strict MAJOR.MINOR.PATCH." >&2
  exit 1
fi
GIT_SHA="$(git -C "$REPO_DIR" rev-parse --short HEAD 2>/dev/null || echo "dev")"
BUILD_NUMBER="${BUILD_NUMBER:-$(git -C "$REPO_DIR" rev-list --count HEAD 2>/dev/null || echo 1)}"
if ! [[ "$BUILD_NUMBER" =~ ^[0-9]+$ ]] || [[ "$BUILD_NUMBER" -lt 1 ]]; then
  BUILD_NUMBER=1
fi

CLI_LINK="$HOME/.local/bin/shelf"
SENSE_LINK="$HOME/.local/bin/shelf-sense"
STAGE_DIR="$(mktemp -d "${INSTALL_DIR}/.shelf-stage.XXXXXX")"
STOPPED=""
# The apps that were asked to quit, and until when to wait for them.
QUITTING=""
QUIT_BY=0

# Processes running from the installed app (desktop, CLI, or OCR helpers).
running_from_app() {
  ps -axo pid=,comm= | DIR="$DEST_APP/Contents/MacOS/" awk '
    { pid = $1; sub(/^ *[0-9]+ +/, ""); if (index($0, ENVIRON["DIR"]) == 1) print pid }'
}

# Only the desktop app itself, so background `shelf-sense warm` never blocks reopening Shelf.app.
running_desktop() {
  ps -axo pid=,comm= | BIN="$DEST_APP/Contents/MacOS/$BIN_NAME" awk '
    { pid = $1; sub(/^ *[0-9]+ +/, ""); if ($0 == ENVIRON["BIN"]) print pid }'
}

# However this ends, copies are only kept while the app runs, and what was stopped is named.
finish() {
  trap '' INT TERM HUP
  rm -rf "$STAGE_DIR" "$CLI_LINK.$$" "$SENSE_LINK.$$" || true
  if [[ -n "$QUITTING" ]]; then
    # shellcheck disable=SC2086 # One argument for each.
    while kill -0 $QUITTING 2>/dev/null; do
      if ((SECONDS >= QUIT_BY + 2)); then
        echo "Shelf was asked to quit and has not. If it still does, open it again: it keeps no copies until then." >&2
        break
      fi
      sleep 0.1
    done
  fi
  if [[ "$OPEN_AFTER" -eq 1 && -d "$DEST_APP" && -z "$(running_desktop)" ]]; then
    open -a "$DEST_APP" || echo "Shelf is not running and could not be opened. It keeps no copies until it is." >&2
  fi
  if [[ -n "$STOPPED" ]]; then
    printf 'Stopped these. Start them again, or reconnect the program that uses them:\n%s' "$STOPPED"
  fi
}
trap finish EXIT

# The app, wherever it runs from, and `shelf watch`, `shelf mcp serve` and `shelf sync serve`: an
# old one left running would go on using a history that the new version has changed.
users_of_shelf() {
  {
    running_from_app
    [[ ! -e "$HISTORY" ]] || lsof -nPw -t -- "$HISTORY" || true
  } | sort -un
}

# Asks as Cmd+Q does, which needs no permission. Fails if the process is not an app.
quit_app() {
  osascript -l JavaScript - "$1" >/dev/null 2>&1 <<'EOF'
ObjC.import("AppKit");
function run([pid]) {
  const app = $.NSRunningApplication.runningApplicationWithProcessIdentifier(Number(pid));
  if (app.isNil() || !app.terminate) throw new Error("it did not listen");
}
EOF
}

# Asks everything that uses Shelf to stop, and waits until it has. `$1` says what state a failure
# leaves things in.
stop_shelf() {
  local left pid command asked=" "
  QUIT_BY=$((SECONDS + 10))
  while left="$(users_of_shelf)" && [[ -n "$left" ]]; do
    if ((SECONDS >= QUIT_BY)); then
      echo "$1 These would not stop using Shelf's history within 10 seconds. Quit them and run this again:" >&2
      ps -o pid=,command= -p "$(paste -sd, - <<<"$left")" >&2 || true
      return 1
    fi
    for pid in $left; do
      [[ "$asked" != *" $pid "* ]] || continue
      asked+="$pid "
      command="$(ps -o command= -p "$pid")" || continue
      case "$(basename "$(ps -o comm= -p "$pid")")" in
        "$BIN_NAME")
          OPEN_AFTER=1
          QUITTING+=" $pid"
          quit_app "$pid" || kill "$pid" 2>/dev/null || true
          ;;
        shelf|shelf-sense)
          # Something may start it again and again.
          [[ "$STOPPED" == *"  $command"$'\n'* ]] || STOPPED+="  $command"$'\n'
          kill "$pid" 2>/dev/null || true
          ;;
      esac
    done
    sleep 0.1
  done
}

# Exchanges two folders on the same disk in one step (`renamex_np` with `RENAME_SWAP`).
swap() {
  osascript -l JavaScript - "$1" "$2" >/dev/null <<'EOF'
ObjC.bindFunction("renamex_np", ["int", ["char *", "char *", "unsigned int"]]);
function run([one, other]) {
  if ($.renamex_np(one, other, 2) !== 0) throw new Error("could not replace " + other);
}
EOF
}

STAGE_APP="$STAGE_DIR/$APP_NAME"
mkdir -p "$STAGE_APP/Contents/MacOS" "$STAGE_APP/Contents/Resources"

cp "$BIN_PATH" "$STAGE_APP/Contents/MacOS/$BIN_NAME"
chmod 755 "$STAGE_APP/Contents/MacOS/$BIN_NAME"
cp "$CLI_BIN_PATH" "$STAGE_APP/Contents/MacOS/shelf"
chmod 755 "$STAGE_APP/Contents/MacOS/shelf"
cp "$SENSE_BIN_PATH" "$STAGE_APP/Contents/MacOS/shelf-sense"
chmod 755 "$STAGE_APP/Contents/MacOS/shelf-sense"
if [[ "$APP_ONLY" -eq 1 && -x "$DEST_APP/Contents/MacOS/shelf-vision-ocr" ]]; then
  cp "$DEST_APP/Contents/MacOS/shelf-vision-ocr" "$STAGE_APP/Contents/MacOS/shelf-vision-ocr"
else
  swiftc -O -target "$(uname -m)-apple-macos26.0" "$REPO_DIR/crates/shelf-sense/macos/shelf-vision-ocr.swift" -o "$STAGE_APP/Contents/MacOS/shelf-vision-ocr"
fi
chmod 755 "$STAGE_APP/Contents/MacOS/shelf-vision-ocr"

cat >"$STAGE_APP/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleDisplayName</key>
	<string>Shelf</string>
	<key>CFBundleExecutable</key>
	<string>${BIN_NAME}</string>
	<key>CFBundleIdentifier</key>
	<string>${BUNDLE_ID}</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>Shelf</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>${PKG_VERSION}</string>
	<key>CFBundleVersion</key>
	<string>${BUILD_NUMBER}</string>
	<key>ShelfBuildSHA</key>
	<string>${GIT_SHA}</string>
	<key>LSMinimumSystemVersion</key>
	<string>26.0</string>
	<key>LSUIElement</key>
	<true/>
	<key>NSHighResolutionCapable</key>
	<true/>
	<key>NSSupportsAutomaticGraphicsSwitching</key>
	<true/>
</dict>
</plist>
EOF

sign_bin() {
  local id="$1" path="$2"
  if [[ "$CODESIGN_IDENTITY" == "-" ]]; then
    codesign --force --identifier "$id" --sign "-" "$path" >/dev/null
  else
    codesign --force --options runtime --identifier "$id" --sign "$CODESIGN_IDENTITY" "$path" >/dev/null
  fi
}

# Sign nested CLI and OCR helpers with distinct identifiers before signing the app bundle
# (without --deep, so their identifiers are preserved and sealed into the outer signature).
sign_bin "${BUNDLE_ID}.cli" "$STAGE_APP/Contents/MacOS/shelf"
sign_bin "${BUNDLE_ID}.sense" "$STAGE_APP/Contents/MacOS/shelf-sense"
sign_bin "${BUNDLE_ID}.vision-ocr" "$STAGE_APP/Contents/MacOS/shelf-vision-ocr"
sign_bin "$BUNDLE_ID" "$STAGE_APP"
codesign --verify --deep --strict "$STAGE_APP"

touch "$STAGE_APP"

if [[ -f "$INBOX_AGENT_PLIST" ]] &&
  launchctl print "gui/$(id -u)/$INBOX_AGENT_LABEL" >/dev/null 2>&1; then
  INBOX_AGENT_WAS_LOADED=1
  launchctl bootout "gui/$(id -u)/$INBOX_AGENT_LABEL" >/dev/null 2>&1 || true
fi

stop_shelf "Nothing was replaced."

# The command is the one inside the app, so both change in the same step.
ln -s "$DEST_APP/Contents/MacOS/shelf" "$CLI_LINK.$$"
mv -f "$CLI_LINK.$$" "$CLI_LINK"
ln -s "$DEST_APP/Contents/MacOS/shelf-sense" "$SENSE_LINK.$$"
mv -f "$SENSE_LINK.$$" "$SENSE_LINK"
if [[ -e "$DEST_APP" ]]; then
  swap "$STAGE_APP" "$DEST_APP"
else
  mv "$STAGE_APP" "$DEST_APP"
fi

# Something may have started the old version again just before it was replaced.
stop_shelf "The new version is installed."

if [[ "$INBOX_AGENT_WAS_LOADED" == 1 && -f "$INBOX_AGENT_PLIST" ]]; then
  launchctl bootstrap "gui/$(id -u)" "$INBOX_AGENT_PLIST" >/dev/null 2>&1 || true
fi

# Warm Apple Vision / CoreML graph compilation detached in the background so first real OCR is fast.
nohup "$DEST_APP/Contents/MacOS/shelf-sense" warm >/dev/null 2>&1 </dev/null &

echo "Installed $DEST_APP, $CLI_LINK, and $SENSE_LINK ($PROFILE, $PKG_VERSION build $BUILD_NUMBER, $GIT_SHA, signed with '$CODESIGN_IDENTITY')"
