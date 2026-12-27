#!/usr/bin/env python3
"""Static guard for Shelf's mobile shared FFI crate and build scripts under mobile/.

Checks, without requiring Xcode, Gradle, or network access:
  - Root Cargo.toml excludes `mobile/ffi`, and no Cargo.toml under `mobile/` joins the desktop
    workspace.
  - `mobile/ffi/Cargo.toml` matches root `[workspace.package].version`, declares its own
    `[workspace]`, builds `staticlib` and `cdylib`, and pins `uniffi` exactly to `=0.32.2`.
  - `mobile/ffi/bindgen/Cargo.toml` pins `uniffi` exactly to `=0.32.2`.
  - `mobile/ffi/Cargo.lock` exists.
  - `mobile/scripts/build-mobile-deps.sh` enforces 16 KB page alignment (`max-page-size=16384`),
    sets `-soname,libshelf_mobile_ffi.so`, and verifies ELF `LOAD` alignment with `llvm-objdump`.

Run with `--self-test` to verify both passing and planted-failure cases.
"""

from __future__ import annotations

import pathlib
import sys
import tempfile
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[2]
EXPECTED_UNIFFI_PIN = "=0.32.2"


def _load_toml(path: pathlib.Path) -> dict:
    with path.open("rb") as f:
        return tomllib.load(f)


def _uniffi_version(manifest: dict) -> str | None:
    deps = manifest.get("dependencies", {})
    entry = deps.get("uniffi")
    if isinstance(entry, str):
        return entry
    if isinstance(entry, dict):
        version = entry.get("version")
        return version if isinstance(version, str) else None
    return None


def check_all(root: pathlib.Path) -> list[str]:
    errors: list[str] = []
    root_manifest_path = root / "Cargo.toml"
    if not root_manifest_path.is_file():
        return ["Cargo.toml: missing"]

    root_manifest = _load_toml(root_manifest_path)
    workspace = root_manifest.get("workspace", {})
    version = workspace.get("package", {}).get("version")
    if not isinstance(version, str) or not version:
        errors.append("Cargo.toml: missing [workspace.package].version")
        version = ""

    excluded = set(workspace.get("exclude", []))
    members = set(workspace.get("members", []))
    if "mobile/ffi" not in excluded:
        errors.append("Cargo.toml: [workspace] exclude must contain 'mobile/ffi'")

    mobile = root / "mobile"
    if mobile.is_dir():
        for manifest_path in sorted(mobile.rglob("Cargo.toml")):
            rel = manifest_path.parent.relative_to(root).as_posix()
            if rel in members or any(m.startswith("mobile/") for m in members):
                errors.append(f"{rel}/Cargo.toml: mobile crate must not join desktop members")
            if not any(rel == e or rel.startswith(e + "/") for e in excluded):
                errors.append(f"{rel}/Cargo.toml: must be excluded in root [workspace] exclude")

    ffi_dir = mobile / "ffi"
    ffi_manifest_path = ffi_dir / "Cargo.toml"
    if not ffi_manifest_path.is_file():
        errors.append("mobile/ffi/Cargo.toml: missing")
    else:
        ffi_manifest = _load_toml(ffi_manifest_path)
        pkg = ffi_manifest.get("package", {})
        if pkg.get("name") != "shelf-mobile-ffi":
            errors.append("mobile/ffi/Cargo.toml: package.name must be 'shelf-mobile-ffi'")
        if version and pkg.get("version") != version:
            errors.append(
                f"mobile/ffi/Cargo.toml: version must match root workspace ({version!r})"
            )
        if "workspace" not in ffi_manifest:
            errors.append("mobile/ffi/Cargo.toml: must declare its own [workspace]")
        crate_types = set(ffi_manifest.get("lib", {}).get("crate-type", []))
        if not {"staticlib", "cdylib"} <= crate_types:
            errors.append(
                "mobile/ffi/Cargo.toml: [lib] crate-type must include staticlib and cdylib"
            )
        ffi_uniffi = _uniffi_version(ffi_manifest)
        if ffi_uniffi != EXPECTED_UNIFFI_PIN:
            errors.append(
                f"mobile/ffi/Cargo.toml: uniffi must be pinned to {EXPECTED_UNIFFI_PIN!r}, "
                f"got {ffi_uniffi!r}"
            )

    bindgen_manifest_path = ffi_dir / "bindgen/Cargo.toml"
    if not bindgen_manifest_path.is_file():
        errors.append("mobile/ffi/bindgen/Cargo.toml: missing")
    else:
        bindgen_manifest = _load_toml(bindgen_manifest_path)
        bindgen_uniffi = _uniffi_version(bindgen_manifest)
        if bindgen_uniffi != EXPECTED_UNIFFI_PIN:
            errors.append(
                f"mobile/ffi/bindgen/Cargo.toml: uniffi must be pinned to "
                f"{EXPECTED_UNIFFI_PIN!r}, got {bindgen_uniffi!r}"
            )

    if not (ffi_dir / "Cargo.lock").is_file():
        errors.append("mobile/ffi/Cargo.lock: missing")

    script_path = mobile / "scripts/build-mobile-deps.sh"
    if not script_path.is_file():
        errors.append("mobile/scripts/build-mobile-deps.sh: missing")
    else:
        script = script_path.read_text(encoding="utf-8")
        for needle, why in [
            ("max-page-size=16384", "Android link must set max-page-size=16384"),
            ("-soname,libshelf_mobile_ffi.so", "Android .so must set SONAME libshelf_mobile_ffi.so"),
            ("llvm-objdump", "Android build must verify ELF LOAD alignment with llvm-objdump"),
            ("2**14", "Android build must verify 16 KB (2**14) LOAD alignment"),
        ]:
            if needle not in script:
                errors.append(f"mobile/scripts/build-mobile-deps.sh: {why}")

    return errors


def _write_clean_fixture(root: pathlib.Path) -> None:
    (root / "mobile/ffi/bindgen").mkdir(parents=True)
    (root / "mobile/scripts").mkdir(parents=True)
    (root / "Cargo.toml").write_text(
        '[workspace]\nmembers = ["crates/core"]\nexclude = ["mobile/ffi"]\n'
        '[workspace.package]\nversion = "0.1.0"\n',
        encoding="utf-8",
    )
    (root / "mobile/ffi/Cargo.toml").write_text(
        '[package]\nname = "shelf-mobile-ffi"\nversion = "0.1.0"\n'
        '[workspace]\nmembers = ["bindgen"]\n'
        '[lib]\ncrate-type = ["lib", "staticlib", "cdylib"]\n'
        '[dependencies]\nuniffi = { version = "=0.32.2", default-features = false }\n',
        encoding="utf-8",
    )
    (root / "mobile/ffi/bindgen/Cargo.toml").write_text(
        '[package]\nname = "shelf-mobile-ffi-bindgen"\nversion = "0.1.0"\n'
        '[dependencies]\nuniffi = { version = "=0.32.2", default-features = false, features = ["cli"] }\n',
        encoding="utf-8",
    )
    (root / "mobile/ffi/Cargo.lock").write_text("version = 4\n", encoding="utf-8")
    (root / "mobile/scripts/build-mobile-deps.sh").write_text(
        "max-page-size=16384\n-soname,libshelf_mobile_ffi.so\nllvm-objdump\n2**14\n",
        encoding="utf-8",
    )


def self_test() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        base = pathlib.Path(tmp) / "clean"
        _write_clean_fixture(base)
        assert check_all(base) == [], f"clean fixture failed: {check_all(base)}"

        # Missing exclude in root Cargo.toml.
        no_exclude = pathlib.Path(tmp) / "no_exclude"
        _write_clean_fixture(no_exclude)
        (no_exclude / "Cargo.toml").write_text(
            '[workspace]\nmembers = ["crates/core"]\nexclude = []\n'
            '[workspace.package]\nversion = "0.1.0"\n',
            encoding="utf-8",
        )
        assert any("exclude" in e for e in check_all(no_exclude))

        # Drifted version in mobile/ffi/Cargo.toml.
        bad_ver = pathlib.Path(tmp) / "bad_ver"
        _write_clean_fixture(bad_ver)
        (bad_ver / "mobile/ffi/Cargo.toml").write_text(
            '[package]\nname = "shelf-mobile-ffi"\nversion = "9.9.9"\n'
            '[workspace]\nmembers = ["bindgen"]\n'
            '[lib]\ncrate-type = ["lib", "staticlib", "cdylib"]\n'
            '[dependencies]\nuniffi = { version = "=0.32.2", default-features = false }\n',
            encoding="utf-8",
        )
        assert any("version must match" in e for e in check_all(bad_ver))

        # Unpinned uniffi in bindgen.
        bad_pin = pathlib.Path(tmp) / "bad_pin"
        _write_clean_fixture(bad_pin)
        (bad_pin / "mobile/ffi/bindgen/Cargo.toml").write_text(
            '[package]\nname = "shelf-mobile-ffi-bindgen"\nversion = "0.1.0"\n'
            '[dependencies]\nuniffi = "0.32"\n',
            encoding="utf-8",
        )
        assert any("bindgen/Cargo.toml" in e and "pinned" in e for e in check_all(bad_pin))

        # Missing Cargo.lock.
        no_lock = pathlib.Path(tmp) / "no_lock"
        _write_clean_fixture(no_lock)
        (no_lock / "mobile/ffi/Cargo.lock").unlink()
        assert any("Cargo.lock" in e for e in check_all(no_lock))

        # Missing llvm-objdump / 16 KB check in build script.
        bad_script = pathlib.Path(tmp) / "bad_script"
        _write_clean_fixture(bad_script)
        (bad_script / "mobile/scripts/build-mobile-deps.sh").write_text(
            "echo build\n", encoding="utf-8"
        )
        errs = check_all(bad_script)
        assert any("max-page-size=16384" in e for e in errs)
        assert any("soname" in e.lower() for e in errs)
        assert any("llvm-objdump" in e for e in errs)

    print("check-mobile-shells: self-test ok")


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        self_test()
        return 0
    errors = check_all(ROOT)
    if errors:
        for err in errors:
            print(f"check-mobile-shells: {err}", file=sys.stderr)
        return 1
    print("check-mobile-shells: ok (shelf-mobile-ffi + workspace + build script)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
