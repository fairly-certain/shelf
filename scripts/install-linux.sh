#!/usr/bin/env bash
# Build and install Shelf (`shelf-desktop` and `shelf` CLI) on Linux.
#
# Usage:
#   scripts/install-linux.sh [--profile release|dev] [--no-deps]

set -euo pipefail

if [[ "$(uname -s)" != "Linux" ]]; then
  echo "install-linux.sh only runs on Linux." >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_DIR/target}"

PROFILE="${PROFILE:-release}"
BIN_DIR="${HOME}/.local/bin"
APP_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
INSTALL_DEPS=1

while [[ $# -gt 0 ]]; do
  case "$1" in
    --profile)
      PROFILE="${2:-}"
      shift 2
      ;;
    --no-deps)
      INSTALL_DEPS=0
      shift
      ;;
    -h|--help)
      sed -n '2,6p' "${BASH_SOURCE[0]}"
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

ensure_linux_build_deps() {
  if command -v pkg-config >/dev/null 2>&1 &&
    pkg-config --exists xkbcommon wayland-client x11 2>/dev/null; then
    return 0
  fi

  local pm="" hint=""
  if command -v apt-get >/dev/null 2>&1; then
    pm="apt"
    hint="sudo apt-get update && sudo apt-get install -y pkg-config libxkbcommon-dev libwayland-dev libx11-dev wl-clipboard xclip"
  elif command -v dnf >/dev/null 2>&1; then
    pm="dnf"
    hint="sudo dnf install -y pkgconf-pkg-config libxkbcommon-devel wayland-devel libX11-devel wl-clipboard xclip"
  elif command -v pacman >/dev/null 2>&1; then
    pm="pacman"
    hint="sudo pacman -S --needed --noconfirm pkgconf libxkbcommon wayland libx11 wl-clipboard xclip"
  else
    echo "Warning: missing Linux build libraries (pkg-config, xkbcommon, wayland, x11)." >&2
    return 0
  fi

  local can_elevate=0
  if [[ "$(id -u)" -eq 0 ]]; then
    can_elevate=1
  elif command -v sudo >/dev/null 2>&1 && (sudo -n true 2>/dev/null || [[ -t 0 ]]); then
    can_elevate=1
  fi
  if [[ "$can_elevate" -ne 1 ]]; then
    echo "Warning: Linux build dependencies are missing. Run: $hint" >&2
    return 0
  fi

  run_root() {
    if [[ "$(id -u)" -eq 0 ]]; then
      "$@"
    else
      sudo "$@"
    fi
  }

  echo "Installing Linux build and clipboard dependencies..."
  case "$pm" in
    apt)
      run_root apt-get update &&
        run_root apt-get install -y pkg-config libxkbcommon-dev libwayland-dev libx11-dev wl-clipboard xclip || true
      ;;
    dnf)
      run_root dnf install -y pkgconf-pkg-config libxkbcommon-devel wayland-devel libX11-devel wl-clipboard xclip || true
      ;;
    pacman)
      run_root pacman -S --needed --noconfirm pkgconf libxkbcommon wayland libx11 wl-clipboard xclip || true
      ;;
  esac
}

if [[ "$INSTALL_DEPS" == 1 ]]; then
  ensure_linux_build_deps
fi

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

echo "Building shelf-desktop and shelf CLI ($PROFILE)..."
if [[ "$PROFILE" == "dev" || "$PROFILE" == "debug" ]]; then
  cargo build --manifest-path "$REPO_DIR/Cargo.toml" -p shelf-desktop -p shelf-cli "${CARGO_FLAGS[@]}"
else
  env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR \
    cargo build --manifest-path "$REPO_DIR/Cargo.toml" -p shelf-desktop -p shelf-cli "${CARGO_FLAGS[@]}"
fi

DESKTOP_BIN="$TARGET_DIR/$TARGET_SUBDIR/shelf-desktop"
CLI_BIN="$TARGET_DIR/$TARGET_SUBDIR/shelf"
if [[ ! -x "$DESKTOP_BIN" ]]; then
  echo "Expected binary at $DESKTOP_BIN" >&2
  exit 1
fi
if [[ ! -x "$CLI_BIN" ]]; then
  echo "Expected binary at $CLI_BIN" >&2
  exit 1
fi

mkdir -p "$BIN_DIR" "$APP_DIR"
tmp_files=()
cleanup_tmp() {
  for p in "${tmp_files[@]:-}"; do
    [[ -n "$p" ]] && rm -rf -- "$p"
  done
}
trap cleanup_tmp EXIT

# Atomic install for both binaries.
tmp_cli="$(mktemp "$BIN_DIR/.shelf.tmp-XXXXXX")"
tmp_files+=("$tmp_cli")
install -m 0755 "$CLI_BIN" "$tmp_cli"
mv -f -- "$tmp_cli" "$BIN_DIR/shelf"

# Install the desktop binary into `~/.local/share/shelf/shelf-desktop` behind a tiny wrapper at
# `~/.local/bin/shelf-desktop` that:
# 1. Guards against `/opt/amdgpu` libdrm shadowing system Mesa on Ubuntu hosts.
# 2. Selects XWayland (`WINIT_UNIX_BACKEND=x11`) on GNOME sessions when DISPLAY is active so Shelf
#    can dock flush to the bottom edge of the monitor and skip the taskbar cleanly.
SYSTEM_LIB="/usr/lib/x86_64-linux-gnu"
LIB_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/shelf"
mkdir -p "$LIB_DIR"
tmp_bin="$(mktemp "$LIB_DIR/.shelf-desktop.tmp-XXXXXX")"
tmp_files+=("$tmp_bin")
install -m 0755 "$DESKTOP_BIN" "$tmp_bin"
mv -f -- "$tmp_bin" "$LIB_DIR/shelf-desktop"

tmp_wrap="$(mktemp "$BIN_DIR/.shelf-desktop.tmp-XXXXXX")"
tmp_files+=("$tmp_wrap")
cat >"$tmp_wrap" <<EOF
#!/usr/bin/env bash
set -euo pipefail
if [[ -d /opt/amdgpu && -f "${SYSTEM_LIB}/libdrm_amdgpu.so.1" ]]; then
  export LD_LIBRARY_PATH="${SYSTEM_LIB}\${LD_LIBRARY_PATH:+:\$LD_LIBRARY_PATH}"
fi
if [[ -z "\${WINIT_UNIX_BACKEND:-}" && -n "\${DISPLAY:-}" ]]; then
  case "\${XDG_CURRENT_DESKTOP:-}" in
    *GNOME*|*gnome*)
      export WINIT_UNIX_BACKEND=x11
      ;;
  esac
fi
exec "${LIB_DIR}/shelf-desktop" "\$@"
EOF
chmod 0755 "$tmp_wrap"
mv -f -- "$tmp_wrap" "$BIN_DIR/shelf-desktop"

# Install freedesktop desktop entry.
DESKTOP_FILE="$APP_DIR/dev.fairlycertain.shelf.desktop"
tmp_desktop="$(mktemp "$APP_DIR/.shelf.desktop.tmp-XXXXXX")"
tmp_files+=("$tmp_desktop")
cat >"$tmp_desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Shelf
Comment=Fast native clipboard shelf and agent-first pasteboard
Exec=${BIN_DIR}/shelf-desktop
Terminal=false
Categories=Utility;
StartupNotify=false
EOF
mv -f -- "$tmp_desktop" "$DESKTOP_FILE"

echo "Installed $BIN_DIR/shelf-desktop, $BIN_DIR/shelf, and $DESKTOP_FILE ($PROFILE)"
