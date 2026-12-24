#!/usr/bin/env bash
# Build, bundle, sign, and install Shelf.app on macOS.
#
# Usage:
#   scripts/install-macos.sh [--profile release|dev] [--dir /Applications] [--open]

set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "install-macos.sh only runs on macOS." >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

PROFILE="${PROFILE:-release}"
INSTALL_DIR="${INSTALL_DIR:-/Applications}"
APP_NAME="Shelf.app"
BIN_NAME="shelf-desktop"
BUNDLE_ID="dev.fairlycertain.shelf"
CODESIGN_IDENTITY="${CODESIGN_IDENTITY:-}"
OPEN_AFTER=0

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
      PROFILE="${2:-}"
      shift 2
      ;;
    --dir)
      INSTALL_DIR="${2:-}"
      shift 2
      ;;
    --open)
      OPEN_AFTER=1
      shift
      ;;
    -h|--help)
      sed -n '2,6p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

case "$PROFILE" in
  release)
    CARGO_FLAGS=(--release)
    TARGET_SUBDIR="release"
    ;;
  dev|debug)
    CARGO_FLAGS=()
    TARGET_SUBDIR="debug"
    ;;
  *)
    echo "Unsupported profile: $PROFILE (use release or dev)" >&2
    exit 2
    ;;
esac

echo "Building $BIN_NAME and shelf CLI ($PROFILE)..."
if [[ "$PROFILE" == "dev" || "$PROFILE" == "debug" ]]; then
  cargo build --manifest-path "$REPO_DIR/Cargo.toml" -p "$BIN_NAME" -p shelf-cli "${CARGO_FLAGS[@]}"
else
  env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR \
    cargo build --manifest-path "$REPO_DIR/Cargo.toml" -p "$BIN_NAME" -p shelf-cli "${CARGO_FLAGS[@]}"
fi

BIN_PATH="$REPO_DIR/target/$TARGET_SUBDIR/$BIN_NAME"
CLI_BIN_PATH="$REPO_DIR/target/$TARGET_SUBDIR/shelf"
if [[ ! -x "$BIN_PATH" ]]; then
  echo "Expected binary at $BIN_PATH" >&2
  exit 1
fi
if [[ ! -x "$CLI_BIN_PATH" ]]; then
  echo "Expected CLI binary at $CLI_BIN_PATH" >&2
  exit 1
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

mkdir -p "$INSTALL_DIR"
STAGE_DIR="$(mktemp -d "${INSTALL_DIR}/.shelf-stage.XXXXXX")"
trap 'rm -rf "$STAGE_DIR"' EXIT

STAGE_APP="$STAGE_DIR/$APP_NAME"
mkdir -p "$STAGE_APP/Contents/MacOS" "$STAGE_APP/Contents/Resources"

cp "$BIN_PATH" "$STAGE_APP/Contents/MacOS/$BIN_NAME"
chmod 755 "$STAGE_APP/Contents/MacOS/$BIN_NAME"
cp "$CLI_BIN_PATH" "$STAGE_APP/Contents/MacOS/shelf"
chmod 755 "$STAGE_APP/Contents/MacOS/shelf"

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
	<string>14.0</string>
	<key>LSUIElement</key>
	<true/>
	<key>NSHighResolutionCapable</key>
	<true/>
	<key>NSSupportsAutomaticGraphicsSwitching</key>
	<true/>
</dict>
</plist>
EOF

if [[ "$CODESIGN_IDENTITY" == "-" ]]; then
  codesign --force --deep --identifier "$BUNDLE_ID" --sign "-" "$STAGE_APP" >/dev/null
else
  codesign --force --deep --options runtime --identifier "$BUNDLE_ID" --sign "$CODESIGN_IDENTITY" "$STAGE_APP" >/dev/null
fi
codesign --verify --deep --strict "$STAGE_APP"

DEST_APP="$INSTALL_DIR/$APP_NAME"
WAS_RUNNING=0
if pgrep -x "$BIN_NAME" >/dev/null 2>&1; then
  WAS_RUNNING=1
  pkill -x "$BIN_NAME" >/dev/null 2>&1 || true
  sleep 0.3
fi

rm -rf "$DEST_APP"
mv "$STAGE_APP" "$DEST_APP"
touch "$DEST_APP"

mkdir -p "$HOME/.local/bin"
cp "$DEST_APP/Contents/MacOS/shelf" "$HOME/.local/bin/shelf"
chmod 755 "$HOME/.local/bin/shelf"

echo "Installed $DEST_APP and $HOME/.local/bin/shelf ($PROFILE, $PKG_VERSION build $BUILD_NUMBER, $GIT_SHA, signed with '$CODESIGN_IDENTITY')"

if [[ "$OPEN_AFTER" -eq 1 || "$WAS_RUNNING" -eq 1 ]]; then
  open -a "$DEST_APP"
fi
