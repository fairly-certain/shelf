#!/usr/bin/env bash
# Build and install Shelf (`shelf-desktop` and `shelf` CLI) on Linux, and start it.
#
# Usage:
#   scripts/install-linux.sh [--profile fast-release|release|dev] [--no-deps] [--no-sense] [--app-only]
#
# One systemd user service runs Shelf. Login, the app grid and every shortcut go through it, so
# there is never a second copy. The service stops any older copy that is still running.

set -euo pipefail

if [[ "$(uname -s)" != "Linux" ]]; then
  echo "install-linux.sh only runs on Linux." >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$REPO_DIR/target}"

PROFILE="${PROFILE:-fast-release}"
APP_ID="dev.fairlycertain.shelf"
# The desktop reads the app's name out of the unit's.
UNIT="app-$APP_ID.service"
INBOX_UNIT="shelf-inbox.service"
BIN_DIR="${HOME}/.local/bin"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
LIB_DIR="$DATA_HOME/shelf"
# Over SSH these can be missing.
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-unix:path=$XDG_RUNTIME_DIR/bus}"
INSTALL_DEPS=1
INSTALL_SENSE=1
APP_ONLY=0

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
    --no-deps)
      INSTALL_DEPS=0
      shift
      ;;
    --no-sense)
      INSTALL_SENSE=0
      shift
      ;;
    --app-only)
      APP_ONLY=1
      shift
      ;;
    -h|--help)
      sed -n '2,8p' "${BASH_SOURCE[0]}"
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

ensure_linux_build_deps() {
  if command -v mold >/dev/null 2>&1 &&
    command -v pkg-config >/dev/null 2>&1 &&
    pkg-config --exists xkbcommon wayland-client x11 2>/dev/null; then
    return 0
  fi

  local pm="" hint=""
  if command -v apt-get >/dev/null 2>&1; then
    pm="apt"
    hint="sudo apt-get update && sudo apt-get install -y mold pkg-config libxkbcommon-dev libwayland-dev libx11-dev"
  elif command -v dnf >/dev/null 2>&1; then
    pm="dnf"
    hint="sudo dnf install -y mold pkgconf-pkg-config libxkbcommon-devel wayland-devel libX11-devel"
  elif command -v pacman >/dev/null 2>&1; then
    pm="pacman"
    hint="sudo pacman -S --needed --noconfirm mold pkgconf libxkbcommon wayland libx11"
  else
    echo "Warning: missing Linux build dependencies (mold, pkg-config, xkbcommon, wayland, x11)." >&2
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

  echo "Installing Linux build dependencies..."
  case "$pm" in
    apt)
      run_root apt-get update &&
        run_root apt-get install -y mold pkg-config libxkbcommon-dev libwayland-dev libx11-dev || true
      ;;
    dnf)
      run_root dnf install -y mold pkgconf-pkg-config libxkbcommon-devel wayland-devel libX11-devel || true
      ;;
    pacman)
      run_root pacman -S --needed --noconfirm mold pkgconf libxkbcommon wayland libx11 || true
      ;;
  esac
}

if [[ "$APP_ONLY" == 1 && ! -x "$BIN_DIR/shelf" ]]; then
  echo "--app-only requires an existing installed $BIN_DIR/shelf; run without --app-only first." >&2
  exit 1
fi

if [[ "$INSTALL_DEPS" == 1 ]]; then
  ensure_linux_build_deps
fi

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

if [[ "$APP_ONLY" == 1 ]]; then
  echo "Building shelf-desktop ($PROFILE, --app-only)..."
  run_cargo_build -p shelf-desktop
else
  echo "Building shelf-desktop and shelf CLI ($PROFILE)..."
  run_cargo_build -p shelf-desktop -p shelf-cli
fi

DESKTOP_BIN="$TARGET_DIR/$TARGET_SUBDIR/shelf-desktop"
if [[ ! -x "$DESKTOP_BIN" ]]; then
  echo "Expected binary at $DESKTOP_BIN" >&2
  exit 1
fi
if [[ "$APP_ONLY" == 0 ]]; then
  CLI_BIN="$TARGET_DIR/$TARGET_SUBDIR/shelf"
  if [[ ! -x "$CLI_BIN" ]]; then
    echo "Expected binary at $CLI_BIN" >&2
    exit 1
  fi
fi
if [[ "$APP_ONLY" == 0 && "$INSTALL_SENSE" == 1 ]]; then
  echo "Building shelf-sense with oar-ocr,embed-onnx ($PROFILE)..."
  run_cargo_build -p shelf-sense --features oar-ocr,embed-onnx
  SENSE_BIN="$TARGET_DIR/$TARGET_SUBDIR/shelf-sense"
  if [[ ! -x "$SENSE_BIN" ]]; then
    echo "Expected shelf-sense binary at $SENSE_BIN" >&2
    exit 1
  fi
fi

# Puts what comes in on standard input, or the file given third, in place in one step.
place() {
  local mode="$1" target="$2" from="${3:-/dev/stdin}" tmp
  mkdir -p "$(dirname "$target")"
  tmp="$(mktemp "$(dirname "$target")/.shelf.tmp-XXXXXX")"
  cat "$from" >"$tmp"
  chmod "$mode" "$tmp"
  mv -f -- "$tmp" "$target"
}

if [[ "$APP_ONLY" == 0 ]]; then
  place 0755 "$BIN_DIR/shelf" "$CLI_BIN"
  if [[ "$INSTALL_SENSE" == 1 ]]; then
    place 0755 "$BIN_DIR/shelf-sense" "$SENSE_BIN"
  fi
fi
place 0755 "$LIB_DIR/shelf-desktop" "$DESKTOP_BIN"

# On Ubuntu, AMD's own driver package has a libdrm that must not come before the system's.
SYSTEM_LIB="/usr/lib/x86_64-linux-gnu"
environment=""
if [[ -d /opt/amdgpu && -f "$SYSTEM_LIB/libdrm_amdgpu.so.1" ]]; then
  environment="Environment=LD_LIBRARY_PATH=$SYSTEM_LIB"
fi

# Copies are lost while Shelf is not running, so however it ends, it starts again. Only this start,
# with --service, stops other copies.
place 0644 "$CONFIG_HOME/systemd/user/$UNIT" <<EOF
[Unit]
Description=Shelf clipboard history
PartOf=graphical-session.target
After=graphical-session.target
StartLimitIntervalSec=0

[Service]
Type=exec
ExecStart=$LIB_DIR/shelf-desktop --hidden --service
Restart=always
RestartSec=2
$environment

[Install]
WantedBy=graphical-session.target
EOF

# Asking the session bus for Shelf starts that unit. `shelf toggle --spawn` does.
place 0644 "$DATA_HOME/dbus-1/services/$APP_ID.service" <<EOF
[D-BUS Service]
Name=$APP_ID
Exec=$LIB_DIR/shelf-desktop --hidden --service
SystemdService=$UNIT
EOF

place 0644 "$DATA_HOME/applications/$APP_ID.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Shelf
Comment=Fast native clipboard shelf and agent-first pasteboard
Exec=$BIN_DIR/shelf toggle --spawn
Terminal=false
Categories=Utility;
StartupNotify=false
EOF

# Earlier versions had a unit of another name, a wrapper, and an autostart entry, each of which
# could start a copy of its own.
systemctl --user disable --now shelf.service 2>/dev/null || true
rm -f -- "$CONFIG_HOME/systemd/user/shelf.service" "$BIN_DIR/shelf-desktop" \
  "$CONFIG_HOME/autostart/$APP_ID.desktop"
systemctl --user stop "app-$APP_ID@*.service" 2>/dev/null || true
systemctl --user daemon-reload
gdbus call --session --dest org.freedesktop.DBus --object-path /org/freedesktop/DBus \
  --method org.freedesktop.DBus.ReloadConfig >/dev/null
systemctl --user enable "$UNIT"

# `shelf mcp serve`, `shelf watch` and `shelf sync serve`: an old one left running would go on using
# a history that the new version has changed, and would find nothing in it. Skip any process owned
# by `shelf-inbox.service` because we restart that unit cleanly via systemd below.
stop_old_commands() {
  local entry pid words stopped="" inbox_pid=""
  inbox_pid="$(systemctl --user show --property=MainPID --value "$INBOX_UNIT" 2>/dev/null || true)"
  for entry in /proc/[0-9]*; do
    pid="${entry#/proc/}"
    [[ -n "$inbox_pid" && "$inbox_pid" != "0" && "$pid" == "$inbox_pid" ]] && continue
    [[ -O "$entry" && "$(basename "$(readlink "$entry/exe" 2>/dev/null)")" =~ ^shelf(-sense)?( \(deleted\))?$ ]] ||
      continue
    [[ -n "$(find "$entry/fd" -lname "$LIB_DIR/history.sqlite" -print -quit 2>/dev/null)" ]] || continue
    words="$(tr '\0' ' ' <"$entry/cmdline" 2>/dev/null)" || continue
    [[ " $words" =~ " mcp "|" watch "|" sync serve "|" ocr "|" rebuild "|" embed "|" audition "|" search "|" serve " ]] || continue
    if kill "$pid" 2>/dev/null; then
      stopped+="  $words"$'\n'
    fi
  done
  if [[ -n "$stopped" ]]; then
    printf 'Stopped these. Start them again, or reconnect the program that uses them:\n%s' "$stopped"
  fi
}
stop_old_commands
# Any other copy still running is stopped by the one this starts.
systemctl --user restart "$UNIT"
# Restart the phone inbox service if installed and enabled/active so it picks up the new CLI binary
# instead of being left stopped behind Tailscale Serve (which would surface HTTP 502 on phones).
if [[ "$APP_ONLY" == 0 ]]; then
  if systemctl --user is-active --quiet "$INBOX_UNIT" 2>/dev/null ||
    systemctl --user is-enabled --quiet "$INBOX_UNIT" 2>/dev/null; then
    systemctl --user restart "$INBOX_UNIT"
  fi
fi

# Say it worked only if it did.
in_order() {
  local status
  [[ -x "$BIN_DIR/shelf" ]] || return 1
  status="$("$BIN_DIR/shelf" status --json 2>&1)" &&
    [[ "$status" == *"\"program\": \"$LIB_DIR/shelf-desktop\""* ]] &&
    [[ "$status" == *'"outdated": false'* && "$status" == *'"other_copies": []'* ]] &&
    [[ -z "${1:-}" || "$status" != *'"shortcuts": []'* ]]
}
soon_in_order() {
  [[ -x "$BIN_DIR/shelf" ]] || return 1
  for _ in $(seq 50); do
    if in_order "$@"; then
      return 0
    fi
    sleep 0.2
  done
  return 1
}
soon_in_order || true

# Gives a key to `shelf toggle`, unless GNOME Settings already has that shortcut, perhaps with
# another key by now. $1 is its name in the settings, $2 the key.
#
# GNOME asks for a key only when the setting changes, and does not get one that something still
# holds, as older versions of Shelf did. So this comes last and always changes it.
gnome_shortcut() {
  local keys="org.gnome.settings-daemon.plugins.media-keys"
  local path="/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/$1/"
  local entry="$keys.custom-keybinding:$path" all binding
  all="$(gsettings get "$keys" custom-keybindings)"
  gsettings set "$entry" command "$BIN_DIR/shelf toggle --spawn"
  if [[ "$all" != *"'$path'"* ]]; then
    gsettings set "$entry" name "Shelf"
    gsettings set "$entry" binding "$2"
    all="${all#@as }"
    all="${all%]}"
    [[ "$all" == "[" ]] || all+=", "
    gsettings set "$keys" custom-keybindings "$all'$path']"
  else
    binding="$(gsettings get "$entry" binding)"
    gsettings set "$entry" binding ""
    sleep 0.2
    gsettings set "$entry" binding "$binding"
  fi
}
if gsettings list-schemas 2>/dev/null | grep -qx org.gnome.settings-daemon.plugins.media-keys; then
  gnome_shortcut shelf "<Control><Shift>b"
  # Command+Shift+B on a Mac keyboard, whenever no remapper such as Toshy turns it into another.
  gnome_shortcut shelf-super "<Shift><Super>b"
fi
if ! soon_in_order with-shortcuts; then
  echo "Shelf is installed, but not in order:" >&2
  "$BIN_DIR/shelf" status >&2 || true
  echo "See: journalctl --user -u $UNIT" >&2
  exit 1
fi
"$BIN_DIR/shelf" status
echo "Installed Shelf ($PROFILE) and started $UNIT."
