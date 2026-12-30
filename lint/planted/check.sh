#!/usr/bin/env bash
# Planted proof that every path in clippy.toml's disallowed-methods genuinely fires.
# A typo or missing dependency in clippy.toml fails silently, so a temporary crate
# outside the workspace calls each banned path once and verifies clippy reports it,
# while an #[expect(clippy::disallowed_methods, reason = "...")] site stays clean.
#
# Reuses target/planted (or $CARGO_TARGET_DIR/planted) for the build cache and removes
# the scratch dir on exit.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT

crate="$scratch/planted"
mkdir -p "$crate/src"

python3 - "$root" > "$crate/Cargo.toml" <<'PY'
import sys, tomllib
from pathlib import Path

root = Path(sys.argv[1])
lock = tomllib.loads((root / "Cargo.lock").read_text(encoding="utf-8"))
versions: dict[str, str] = {}
for pkg in lock.get("package", []):
    name = pkg["name"]
    if name in ("rusqlite", "tokio", "image") and name not in versions:
        versions[name] = pkg["version"]

print(f'''[package]
name = "planted"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[dependencies]
image = {{ version = "={versions["image"]}", default-features = false, features = ["png"] }}
rusqlite = {{ version = "={versions["rusqlite"]}", features = ["bundled"] }}
shelf-protocol = {{ path = "{root}/crates/shelf-protocol" }}
shelf-store = {{ path = "{root}/crates/shelf-store" }}
tokio = {{ version = "={versions["tokio"]}", default-features = false, features = ["rt", "rt-multi-thread"] }}
''')
PY
cp "$root/Cargo.lock" "$crate/Cargo.lock"

cat > "$crate/src/lib.rs" <<'RS'
//! Each function calls one banned path from clippy.toml.
use std::path::Path;
use std::time::Duration;

pub fn time_std_thread_sleep() { std::thread::sleep(Duration::ZERO); }
pub fn time_instant_now() -> std::time::Instant { std::time::Instant::now() }
pub fn time_system_time_now() -> std::time::SystemTime { std::time::SystemTime::now() }

pub fn files_std_write(p: &Path) { let _ = std::fs::write(p, b""); }
pub fn files_std_rename(p: &Path) { let _ = std::fs::rename(p, p); }
pub fn files_std_copy(p: &Path) { let _ = std::fs::copy(p, p); }
pub fn files_std_create(p: &Path) { let _ = std::fs::File::create(p); }
pub fn files_std_open_options(p: &Path) { let _ = std::fs::OpenOptions::new().write(true).open(p); }
pub fn files_sync_all(f: &std::fs::File) { let _ = f.sync_all(); }
pub fn files_sync_data(f: &std::fs::File) { let _ = f.sync_data(); }

pub fn sqlite_open(p: &Path) { let _ = rusqlite::Connection::open(p); }
pub fn sqlite_open_with_flags(p: &Path) {
    let _ = rusqlite::Connection::open_with_flags(p, rusqlite::OpenFlags::default());
}
pub fn sqlite_test_without_drive(cfg: &shelf_store::StoreConfig, dev: shelf_protocol::DeviceId) {
    let _ = shelf_store::ShelfStore::open_for_test_without_drive(cfg, dev);
}

pub fn process_std() { let _ = std::process::Command::new("true"); }
pub fn spawn_std_thread() { drop(std::thread::spawn(|| {})); }
pub fn spawn_std_builder() { drop(std::thread::Builder::new().spawn(|| {})); }
pub fn perf_tokio_runtime_new() { let _ = tokio::runtime::Runtime::new(); }
pub fn perf_image_load_from_memory(b: &[u8]) { let _ = image::load_from_memory(b); }

/// A marked site: the expectation is fulfilled, so nothing is reported here.
pub fn marked() {
    #[expect(clippy::disallowed_methods, reason = "home(planted): proof that expect suppresses the lint")]
    std::thread::sleep(Duration::ZERO);
}
RS

target_dir="${CARGO_TARGET_DIR:-$root/target}/planted"
CLIPPY_CONF_DIR="$root" cargo clippy --quiet --offline --manifest-path "$crate/Cargo.toml" \
  --target-dir "$target_dir" --message-format=json \
  2>"$scratch/clippy.err" >"$scratch/clippy.json" || true

python3 - "$root/clippy.toml" "$scratch/clippy.json" "$crate/src/lib.rs" "$scratch/clippy.err" <<'PY'
import json, re, sys, tomllib
from pathlib import Path

banned = [e["path"] for e in tomllib.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))["disallowed-methods"]]
seen: set[str] = set()
other: list[str] = []
lines: set[int] = set()

for row in Path(sys.argv[2]).read_text(encoding="utf-8").splitlines():
    try:
        m = json.loads(row)
    except ValueError:
        continue
    if m.get("reason") != "compiler-message":
        continue
    d = m["message"]
    code = (d.get("code") or {}).get("code")
    if code == "clippy::disallowed_methods":
        match = re.search(r"`([^`]+)`", d["message"])
        if match:
            seen.add(match.group(1))
        if d.get("spans"):
            lines.add(d["spans"][0]["line_start"])
    elif code == "unfulfilled_lint_expectations" or (
        d["level"] == "error" and not d["message"].startswith("aborting")
    ):
        other.append(d["rendered"])

if other:
    sys.exit("planted crate failed to build or left a mark unfulfilled:\n" + "\n".join(other[:5]))
if not seen:
    err = Path(sys.argv[4]).read_text(encoding="utf-8").strip()
    sys.exit(f"planted crate produced no clippy::disallowed_methods diagnostics\n{err}")

missing = [p for p in banned if p not in seen]
if missing:
    sys.exit("clippy.toml paths that did not fire on their planted call: " + ", ".join(missing))

src = Path(sys.argv[3]).read_text(encoding="utf-8").splitlines()
marked = next(i for i, line in enumerate(src, 1) if "proof that expect suppresses" in line) + 1
if marked in lines:
    sys.exit("the #[expect] mark did not cover its site")

print(f"planted: all {len(banned)} clippy.toml disallowed-methods paths fire; marked site stays clean")
PY
