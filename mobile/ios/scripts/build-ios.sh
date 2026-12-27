#!/usr/bin/env bash
# Generate, build, test, and optionally install Shelf for iOS & iPadOS (0.1.0):
#   CFBundleShortVersionString = 0.1.0 (Info.plist)
#   CFBundleVersion            = BUILD_NUMBER or `git rev-list --count HEAD` (numeric)
#   ShelfBuildSHA              = short git SHA
#
# Usage: scripts/build-ios.sh [--simulator | --build-tests | --test | --device | --unsigned] [--install] [--team ID] [--udid UDID] [--app-group ID | --no-app-groups]
#   --simulator      unsigned iOS Simulator Release build (all 4 targets)
#   --build-tests    compile Shelf + extensions + ShelfTests for Simulator (never boots a simulator)
#   --test           build and run ShelfTests on an available iOS Simulator
#   --device         signed iphoneos Release build (Apple Development, automatic signing)
#   --install        verify signature and install on --udid (or first paired device) with `xcrun devicectl`
#   --unsigned       unsigned iphoneos Release compile check (default, all 4 targets)
#   --team ID        DEVELOPMENT_TEAM (default: auto-detected from local provisioning profiles)
#   --udid UDID      target device UDID for profile selection and --install
#   --app-group ID   override SHELF_APP_GROUP build setting
#   --no-app-groups  dev-only: build single-app Shelf without entitlements or extensions

set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "build-ios.sh only runs on macOS." >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
IOS_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
MODE=unsigned
INSTALL=0
TEAM="${DEVELOPMENT_TEAM:-}"
UDID="${IOS_DEVICE_UDID:-}"
APP_GROUP=""
NO_APP_GROUPS=0
TEMP_SPEC=""

cleanup() {
  if [[ -n "$TEMP_SPEC" && -f "$TEMP_SPEC" ]]; then
    rm -f "$TEMP_SPEC"
  fi
}
trap cleanup EXIT

while [[ $# -gt 0 ]]; do
  case "$1" in
    --simulator) MODE=simulator; shift ;;
    --build-tests) MODE=build-tests; shift ;;
    --test) MODE=test; shift ;;
    --device|--sign) MODE=device; shift ;;
    --unsigned) MODE=unsigned; shift ;;
    --install) MODE=device; INSTALL=1; shift ;;
    --team) TEAM="$2"; shift 2 ;;
    --udid) UDID="$2"; shift 2 ;;
    --app-group) APP_GROUP="$2"; shift 2 ;;
    --no-app-groups) NO_APP_GROUPS=1; shift ;;
    -h|--help) sed -n '2,18p' "$0"; exit 0 ;;
    *) echo "Unknown argument: $1" >&2; exit 2 ;;
  esac
done

if [[ ! -d "$IOS_DIR/vendor/ShelfMobileFFI/ShelfMobileFFI.xcframework" ]]; then
  echo "Missing vendor/ShelfMobileFFI/ShelfMobileFFI.xcframework. Run ../scripts/build-mobile-deps.sh --ios first." >&2
  exit 1
fi
command -v xcodegen >/dev/null 2>&1 || { echo "xcodegen is required (brew install xcodegen)." >&2; exit 1; }

BUILD_NUMBER="${BUILD_NUMBER:-$(git -C "$IOS_DIR" rev-list --count HEAD 2>/dev/null || echo 1)}"
if ! [[ "$BUILD_NUMBER" =~ ^[0-9]+$ ]] || [[ "$BUILD_NUMBER" -lt 1 ]]; then
  echo "BUILD_NUMBER '$BUILD_NUMBER' must be a positive integer for CFBundleVersion." >&2
  exit 1
fi
SHELF_BUILD_SHA="$(git -C "$IOS_DIR" rev-parse --short HEAD 2>/dev/null || echo dev)"

# Prefer a local profile that explicitly lists $UDID (wildcard or exact bundle id),
# preferring paid/long-lived profiles (>30 days remaining) over 7-day personal profiles.
detect_team() {
  local dir profile plist app_id team_id expiry is_long
  local long_fallback=""
  local short_fallback=""
  for dir in "$HOME/Library/Developer/Xcode/UserData/Provisioning Profiles" \
    "$HOME/Library/MobileDevice/Provisioning Profiles"; do
    [[ -d "$dir" ]] || continue
    for profile in "$dir"/*.mobileprovision; do
      [[ -f "$profile" ]] || continue
      plist="$(security cms -D -i "$profile" 2>/dev/null || true)"
      [[ -n "$plist" ]] || continue
      app_id="$(plutil -extract Entitlements.application-identifier raw -o - - <<<"$plist" 2>/dev/null || true)"
      team_id="$(plutil -extract TeamIdentifier.0 raw -o - - <<<"$plist" 2>/dev/null || true)"
      [[ -n "$team_id" ]] || continue
      expiry="$(plutil -extract ExpirationDate raw -o - - <<<"$plist" 2>/dev/null || true)"
      is_long="$(python3 - "$expiry" <<'PY'
import datetime, sys
raw = sys.argv[1].strip()
if not raw:
    print("0")
    raise SystemExit(0)
try:
    dt = datetime.datetime.fromisoformat(raw.replace("Z", "+00:00"))
    remaining = (dt - datetime.datetime.now(datetime.timezone.utc)).total_seconds()
    print("1" if remaining > 30 * 86400 else "0")
except Exception:
    print("0")
PY
)"
      if [[ -n "$UDID" ]] && grep -q "$UDID" <<<"$plist"; then
        if [[ "$app_id" == *".dev.fairlycertain.shelf" || "$app_id" == *".*" ]]; then
          if [[ "$is_long" == "1" ]]; then
            echo "$team_id"
            return 0
          fi
          [[ -n "$short_fallback" ]] || short_fallback="$team_id"
        fi
      elif [[ "$app_id" == *".*" ]]; then
        if [[ "$is_long" == "1" && -z "$long_fallback" ]]; then
          long_fallback="$team_id"
        elif [[ -z "$short_fallback" ]]; then
          short_fallback="$team_id"
        fi
      fi
    done
  done
  if [[ -n "$long_fallback" ]]; then
    echo "$long_fallback"
    return 0
  fi
  if [[ -n "$short_fallback" ]]; then
    echo "$short_fallback"
    return 0
  fi
  return 1
}

find_simulator_id() {
  python3 - <<'PY'
import json, re, subprocess, sys
raw = subprocess.check_output(["xcrun", "simctl", "list", "devices", "available", "--json"], text=True)
data = json.loads(raw)
booted = []
available = []
runtime_re = re.compile(r"SimRuntime\.iOS-(\d+)-(\d+)(?:-(\d+))?$")
for runtime, devs in data.get("devices", {}).items():
    m = runtime_re.search(runtime)
    if not m:
        continue
    major = int(m.group(1))
    minor = int(m.group(2))
    patch = int(m.group(3) or 0)
    if major < 26:
        continue
    version_key = (major, minor, patch)
    for d in devs:
        if not d.get("isAvailable"):
            continue
        name = d.get("name", "")
        if "iPhone" not in name and "iPad" not in name:
            continue
        prefer_iphone = 1 if "iPhone" in name else 0
        entry = (version_key, prefer_iphone, name, d["udid"])
        if d.get("state") == "Booted":
            booted.append(entry)
        else:
            available.append(entry)
booted.sort(reverse=True)
available.sort(reverse=True)
if booted:
    print(booted[0][3])
elif available:
    print(available[0][3])
else:
    sys.exit(1)
PY
}

generate_no_app_groups_spec() {
  local src="$1"
  local dst="$2"
  mkdir -p "$(dirname "$dst")"
  python3 - "$src" "$dst" <<'PY'
import sys

src, dst = sys.argv[1], sys.argv[2]
ext_targets = ("ShelfShareExtension", "ShelfKeyboardExtension", "ShelfControls")
lines = open(src, encoding="utf-8").read().splitlines(keepends=True)
out = []
removed_deps = set()
skip_indent = None
i = 0
while i < len(lines):
    line = lines[i]
    stripped = line.strip()
    indent = len(line) - len(line.lstrip(" "))

    # Skip the 3 extension target blocks under `targets:`.
    if skip_indent is not None:
        if stripped and indent <= skip_indent:
            skip_indent = None
        else:
            i += 1
            continue

    matched_ext_target = False
    for name in ext_targets:
        if indent == 2 and stripped == f"{name}:":
            skip_indent = indent
            matched_ext_target = True
            break
    if matched_ext_target:
        i += 1
        continue

    # Strip embedded extension dependencies from Shelf target.
    matched_dep = False
    for name in ext_targets:
        if stripped == f"- target: {name}":
            removed_deps.add(name)
            matched_dep = True
            if i + 1 < len(lines) and lines[i + 1].strip() == "embed: true":
                i += 1
            break
    if matched_dep:
        i += 1
        continue

    # Strip extension build entries from schemes.
    if any(stripped == f"{name}: all" for name in ext_targets):
        i += 1
        continue

    out.append(line)
    i += 1

missing = set(ext_targets) - removed_deps
if missing:
    raise SystemExit(f"Failed to strip extension dependencies from spec: {sorted(missing)}")

open(dst, "w", encoding="utf-8").writelines(out)
PY
}

DERIVED="$IOS_DIR/build/DerivedData"
cd "$IOS_DIR"

SPEC_TO_USE="project.yml"
if [[ "$NO_APP_GROUPS" -eq 1 ]]; then
  echo "Warning: building single-app Shelf without entitlements or extensions (--no-app-groups); dev-only local install mode." >&2
  TEMP_SPEC="$IOS_DIR/build/no-app-groups-spec.yml"
  generate_no_app_groups_spec "$IOS_DIR/project.yml" "$TEMP_SPEC"
  SPEC_TO_USE="$TEMP_SPEC"
fi

xcodegen generate --spec "$SPEC_TO_USE" --project "$IOS_DIR" --project-root "$IOS_DIR"

COMMON_ARGS=(
  -project Shelf.xcodeproj
  -scheme Shelf
  -derivedDataPath "$DERIVED"
  CURRENT_PROJECT_VERSION="$BUILD_NUMBER"
  SHELF_BUILD_SHA="$SHELF_BUILD_SHA"
)
if [[ -n "$APP_GROUP" ]]; then
  COMMON_ARGS+=(SHELF_APP_GROUP="$APP_GROUP")
fi
if [[ "$NO_APP_GROUPS" -eq 1 ]]; then
  COMMON_ARGS+=(CODE_SIGN_ENTITLEMENTS="")
fi

case "$MODE" in
  simulator)
    xcodebuild "${COMMON_ARGS[@]}" \
      -configuration Release \
      -destination "generic/platform=iOS Simulator" \
      ARCHS=arm64 \
      CODE_SIGNING_ALLOWED=YES \
      CODE_SIGN_IDENTITY="-" \
      CODE_SIGNING_REQUIRED=NO \
      build
    APP="$DERIVED/Build/Products/Release-iphonesimulator/Shelf.app"
    echo "Built $APP: Shelf 0.1.0 build $BUILD_NUMBER ($SHELF_BUILD_SHA)"
    ;;
  build-tests)
    xcodebuild "${COMMON_ARGS[@]}" \
      -configuration Debug \
      -destination "generic/platform=iOS Simulator" \
      ARCHS=arm64 \
      CODE_SIGNING_ALLOWED=YES \
      CODE_SIGN_IDENTITY="-" \
      CODE_SIGNING_REQUIRED=NO \
      build-for-testing
    APP="$DERIVED/Build/Products/Debug-iphonesimulator/Shelf.app"
    echo "Built tests for $APP: Shelf 0.1.0 build $BUILD_NUMBER ($SHELF_BUILD_SHA)"
    ;;
  test)
    SIM_ID="$(find_simulator_id || true)"
    [[ -n "$SIM_ID" ]] || { echo "No available iOS Simulator (>= iOS 26.0) found." >&2; exit 1; }
    echo "Running ShelfTests on simulator $SIM_ID"
    SHELF_CONTRACTS_DIR="$(cd "$IOS_DIR/../../contracts/inbox-v2" && pwd)" \
      xcodebuild "${COMMON_ARGS[@]}" \
      -configuration Debug \
      -destination "platform=iOS Simulator,id=$SIM_ID" \
      ARCHS=arm64 \
      CODE_SIGNING_ALLOWED=YES \
      CODE_SIGN_IDENTITY="-" \
      CODE_SIGNING_REQUIRED=NO \
      test
    exit 0
    ;;
  unsigned)
    xcodebuild "${COMMON_ARGS[@]}" \
      -configuration Release \
      -destination "generic/platform=iOS" \
      ARCHS=arm64 \
      CODE_SIGNING_ALLOWED=NO \
      build
    APP="$DERIVED/Build/Products/Release-iphoneos/Shelf.app"
    echo "Built $APP: Shelf 0.1.0 build $BUILD_NUMBER ($SHELF_BUILD_SHA)"
    ;;
  device)
    [[ -n "$TEAM" ]] || TEAM="$(detect_team || true)"
    [[ -n "$TEAM" ]] || { echo "No DEVELOPMENT_TEAM; pass --team or install a development profile." >&2; exit 1; }
    echo "Signing with DEVELOPMENT_TEAM=$TEAM (Apple Development, automatic)"
    SIGN_ARGS=(
      -configuration Release
      -destination "generic/platform=iOS"
      ARCHS=arm64
      DEVELOPMENT_TEAM="$TEAM"
      CODE_SIGN_STYLE=Automatic
      -allowProvisioningUpdates
    )
    [[ -z "$UDID" ]] || SIGN_ARGS+=(-allowProvisioningDeviceRegistration)
    xcodebuild "${COMMON_ARGS[@]}" "${SIGN_ARGS[@]}" build
    APP="$DERIVED/Build/Products/Release-iphoneos/Shelf.app"
    echo "Built $APP: Shelf 0.1.0 build $BUILD_NUMBER ($SHELF_BUILD_SHA)"
    ;;
esac

/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' -c 'Print :CFBundleVersion' -c 'Print :ShelfBuildSHA' "$APP/Info.plist"

if [[ "$INSTALL" -eq 1 ]]; then
  if [[ -z "$UDID" ]]; then
    UDID="$(xcrun devicectl list devices 2>/dev/null | awk '/available \(paired\)|connected/ { for (i = 1; i <= NF; i++) if ($i ~ /^[0-9A-F]{8}-[0-9A-F]{16}$/) { print $i; exit } }' || true)"
  fi
  [[ -n "$UDID" ]] || { echo "No paired iOS device found; pass --udid." >&2; exit 1; }
  codesign --verify --deep --strict "$APP"
  xcrun devicectl device install app --device "$UDID" "$APP"
fi
