#!/usr/bin/env python3
"""Static guard for Shelf's mobile shared FFI crate, iOS shell, and build scripts under mobile/.

Checks, without requiring Xcode, Gradle, or network access:
  - Root Cargo.toml excludes `mobile/ffi`, and no Cargo.toml under `mobile/` joins the desktop
    workspace.
  - `mobile/ffi/Cargo.toml` matches root `[workspace.package].version`, declares its own
    `[workspace]`, builds `staticlib` and `cdylib`, and pins `uniffi` exactly to `=0.32.2`.
  - `mobile/ffi/bindgen/Cargo.toml` pins `uniffi` exactly to `=0.32.2`.
  - `mobile/ffi/Cargo.lock` exists.
  - `mobile/scripts/build-mobile-deps.sh` enforces 16 KB page alignment (`max-page-size=16384`),
    sets `-soname,libshelf_mobile_ffi.so`, and verifies ELF `LOAD` alignment with `llvm-objdump`.
  - `mobile/ios/` invariants when present:
    - `Shelf/Info.plist` version parity, `$(CURRENT_PROJECT_VERSION)`, `ShelfBuildSHA`,
      `UIRequiresFullScreen == False`, `CADisableMinimumFrameDurationOnPhone == True`,
      all 4 `UISupportedInterfaceOrientations~ipad`, `UIApplicationSceneManifest`,
      `shelf` URL scheme, and `NSAllowsArbitraryLoads` is not `True`.
    - `project.yml` `MARKETING_VERSION` parity, numeric `CURRENT_PROJECT_VERSION`,
      `product: ShelfMobileFFI` linked, empty `DEVELOPMENT_TEAM: ""`, no `info:` block
      overwriting `Info.plist`, and `TARGETED_DEVICE_FAMILY: "1,2"`.
    - Core Swift source files exist, and `KeychainStore.swift` uses
      `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` without touching `UserDefaults`.

Run with `--self-test` to verify both passing and planted-failure cases.
"""

from __future__ import annotations

import pathlib
import plistlib
import re
import sys
import tempfile
import tomllib

ROOT = pathlib.Path(__file__).resolve().parents[2]
EXPECTED_UNIFFI_PIN = "=0.32.2"
EXPECTED_IPAD_ORIENTATIONS = frozenset(
    {
        "UIInterfaceOrientationPortrait",
        "UIInterfaceOrientationPortraitUpsideDown",
        "UIInterfaceOrientationLandscapeLeft",
        "UIInterfaceOrientationLandscapeRight",
    }
)
REQUIRED_IOS_SOURCES = (
    "mobile/ios/ShelfShared/ShelfPalette.swift",
    "mobile/ios/ShelfShared/ShelfAppGroup.swift",
    "mobile/ios/ShelfShared/KeychainStore.swift",
    "mobile/ios/ShelfShared/RecentClipsCache.swift",
    "mobile/ios/ShelfShared/ImageTranscoder.swift",
    "mobile/ios/Shelf/ShelfApp.swift",
    "mobile/ios/Shelf/ShelfViewModel.swift",
    "mobile/ios/Shelf/MainShelfView.swift",
    "mobile/ios/Shelf/ClipCardView.swift",
    "mobile/ios/Shelf/ClipDetailView.swift",
    "mobile/ios/Shelf/AgentListenersSheet.swift",
    "mobile/ios/Shelf/OnboardingView.swift",
    "mobile/ios/Shelf/QrScannerSheet.swift",
    "mobile/ios/Shelf/SettingsView.swift",
    "mobile/ios/Shelf/SnapCameraView.swift",
    "mobile/ios/Shelf/PasteControlButton.swift",
)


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


def check_ios(root: pathlib.Path, version: str) -> list[str]:
    errors: list[str] = []
    ios_dir = root / "mobile/ios"
    if not ios_dir.is_dir():
        return errors

    plist_path = ios_dir / "Shelf/Info.plist"
    if not plist_path.is_file():
        errors.append("mobile/ios/Shelf/Info.plist: missing")
    else:
        try:
            with plist_path.open("rb") as f:
                plist = plistlib.load(f)
        except Exception as exc:  # pragma: no cover - defensive
            errors.append(f"mobile/ios/Shelf/Info.plist: invalid plist: {exc}")
            plist = {}

        if version and plist.get("CFBundleShortVersionString") != version:
            errors.append(
                "mobile/ios/Shelf/Info.plist: CFBundleShortVersionString must match "
                f"workspace version {version!r}, got {plist.get('CFBundleShortVersionString')!r}"
            )
        if plist.get("CFBundleVersion") != "$(CURRENT_PROJECT_VERSION)":
            errors.append(
                "mobile/ios/Shelf/Info.plist: CFBundleVersion must be '$(CURRENT_PROJECT_VERSION)'"
            )
        if not plist.get("ShelfBuildSHA"):
            errors.append("mobile/ios/Shelf/Info.plist: missing ShelfBuildSHA")
        if plist.get("UIRequiresFullScreen") is not False:
            errors.append("mobile/ios/Shelf/Info.plist: UIRequiresFullScreen must be false")
        if plist.get("CADisableMinimumFrameDurationOnPhone") is not True:
            errors.append(
                "mobile/ios/Shelf/Info.plist: CADisableMinimumFrameDurationOnPhone must be true"
            )
        ipad_orients = set(plist.get("UISupportedInterfaceOrientations~ipad", []))
        if not EXPECTED_IPAD_ORIENTATIONS <= ipad_orients:
            errors.append(
                "mobile/ios/Shelf/Info.plist: UISupportedInterfaceOrientations~ipad must include all 4 orientations"
            )
        if not isinstance(plist.get("UIApplicationSceneManifest"), dict):
            errors.append("mobile/ios/Shelf/Info.plist: missing UIApplicationSceneManifest")

        schemes: set[str] = set()
        for url_type in plist.get("CFBundleURLTypes", []) or []:
            if isinstance(url_type, dict):
                schemes.update(url_type.get("CFBundleURLSchemes", []) or [])
        if "shelf" not in schemes:
            errors.append("mobile/ios/Shelf/Info.plist: must register 'shelf' URL scheme")

        ats = plist.get("NSAppTransportSecurity", {})
        if isinstance(ats, dict) and ats.get("NSAllowsArbitraryLoads") is True:
            errors.append("mobile/ios/Shelf/Info.plist: NSAllowsArbitraryLoads must not be true")

    project_yml_path = ios_dir / "project.yml"
    if not project_yml_path.is_file():
        errors.append("mobile/ios/project.yml: missing")
    else:
        yml = project_yml_path.read_text(encoding="utf-8")
        if version:
            m = re.search(r'^\s*MARKETING_VERSION:\s*"([^"]+)"\s*$', yml, re.MULTILINE)
            if not m or m.group(1) != version:
                errors.append(
                    f"mobile/ios/project.yml: MARKETING_VERSION must match {version!r}"
                )
        m_build = re.search(r'^\s*CURRENT_PROJECT_VERSION:\s*"?([0-9]+)"?\s*$', yml, re.MULTILINE)
        if not m_build or int(m_build.group(1)) < 1:
            errors.append(
                "mobile/ios/project.yml: CURRENT_PROJECT_VERSION must be a positive integer"
            )
        if not re.search(r'^\s*product:\s*ShelfMobileFFI\s*$', yml, re.MULTILINE):
            errors.append("mobile/ios/project.yml: must link product: ShelfMobileFFI")
        if not re.search(r'^\s*DEVELOPMENT_TEAM:\s*""\s*$', yml, re.MULTILINE):
            errors.append(
                'mobile/ios/project.yml: DEVELOPMENT_TEAM must be empty ("") and injected at build time'
            )
        if re.search(r'^\s{4}info:\s*$', yml, re.MULTILINE):
            errors.append(
                "mobile/ios/project.yml: must not include target info: block (would overwrite Info.plist)"
            )
        if not re.search(r'^\s*TARGETED_DEVICE_FAMILY:\s*"1,2"\s*$', yml, re.MULTILINE):
            errors.append('mobile/ios/project.yml: TARGETED_DEVICE_FAMILY must be "1,2"')

    for rel in REQUIRED_IOS_SOURCES:
        if not (root / rel).is_file():
            errors.append(f"{rel}: missing")

    keychain_path = ios_dir / "ShelfShared/KeychainStore.swift"
    if keychain_path.is_file():
        kc = keychain_path.read_text(encoding="utf-8")
        code_only = re.sub(r"//.*$", "", kc, flags=re.MULTILINE)
        code_only = re.sub(r"/\*.*?\*/", "", code_only, flags=re.DOTALL)
        if "kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly" not in code_only:
            errors.append(
                "mobile/ios/ShelfShared/KeychainStore.swift: must use kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly"
            )
        if "UserDefaults" in code_only:
            errors.append(
                "mobile/ios/ShelfShared/KeychainStore.swift: must never store tokens in UserDefaults"
            )

    return errors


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

    errors.extend(check_ios(root, version))
    return errors


def _write_clean_fixture(root: pathlib.Path, *, include_ios: bool = False) -> None:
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
    if include_ios:
        (root / "mobile/ios/ShelfShared").mkdir(parents=True)
        (root / "mobile/ios/Shelf").mkdir(parents=True)
        plist_data = {
            "CFBundleShortVersionString": "0.1.0",
            "CFBundleVersion": "$(CURRENT_PROJECT_VERSION)",
            "ShelfBuildSHA": "$(SHELF_BUILD_SHA)",
            "UIRequiresFullScreen": False,
            "CADisableMinimumFrameDurationOnPhone": True,
            "UISupportedInterfaceOrientations~ipad": sorted(EXPECTED_IPAD_ORIENTATIONS),
            "UIApplicationSceneManifest": {"UIApplicationSupportsMultipleScenes": False},
            "CFBundleURLTypes": [{"CFBundleURLSchemes": ["shelf"]}],
            "NSAppTransportSecurity": {"NSAllowsArbitraryLoads": False},
        }
        with (root / "mobile/ios/Shelf/Info.plist").open("wb") as f:
            plistlib.dump(plist_data, f)
        (root / "mobile/ios/project.yml").write_text(
            'name: Shelf\n'
            'settings:\n'
            '  base:\n'
            '    MARKETING_VERSION: "0.1.0"\n'
            '    CURRENT_PROJECT_VERSION: "1"\n'
            'targets:\n'
            '  Shelf:\n'
            '    dependencies:\n'
            '      - package: ShelfMobileFFI\n'
            '        product: ShelfMobileFFI\n'
            '    settings:\n'
            '      base:\n'
            '        TARGETED_DEVICE_FAMILY: "1,2"\n'
            '        DEVELOPMENT_TEAM: ""\n',
            encoding="utf-8",
        )
        for rel in REQUIRED_IOS_SOURCES:
            content = "// stub\n"
            if rel.endswith("KeychainStore.swift"):
                content = "let a = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly\n"
            (root / rel).write_text(content, encoding="utf-8")


def self_test() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        base = pathlib.Path(tmp) / "clean"
        _write_clean_fixture(base, include_ios=True)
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

        # Planted iOS failures: ATS arbitrary loads, hardcoded team, target info block, UserDefaults token.
        bad_ios = pathlib.Path(tmp) / "bad_ios"
        _write_clean_fixture(bad_ios, include_ios=True)
        with (bad_ios / "mobile/ios/Shelf/Info.plist").open("wb") as f:
            plistlib.dump(
                {
                    "CFBundleShortVersionString": "9.9.9",
                    "CFBundleVersion": "1",
                    "UIRequiresFullScreen": True,
                    "NSAppTransportSecurity": {"NSAllowsArbitraryLoads": True},
                },
                f,
            )
        (bad_ios / "mobile/ios/project.yml").write_text(
            'name: Shelf\n'
            'settings:\n'
            '  base:\n'
            '    MARKETING_VERSION: "9.9.9"\n'
            '    CURRENT_PROJECT_VERSION: "dev"\n'
            'targets:\n'
            '  Shelf:\n'
            '    info:\n'
            '      path: Shelf/Info.plist\n'
            '    settings:\n'
            '      base:\n'
            '        DEVELOPMENT_TEAM: "AB12CD34EF"\n',
            encoding="utf-8",
        )
        (bad_ios / "mobile/ios/ShelfShared/KeychainStore.swift").write_text(
            "UserDefaults.standard.set(token, forKey: \"tok\")\n",
            encoding="utf-8",
        )
        ios_errs = check_all(bad_ios)
        assert any("NSAllowsArbitraryLoads" in e for e in ios_errs), ios_errs
        assert any("UIRequiresFullScreen" in e for e in ios_errs), ios_errs
        assert any("DEVELOPMENT_TEAM" in e for e in ios_errs), ios_errs
        assert any("info:" in e for e in ios_errs), ios_errs
        assert any("kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly" in e for e in ios_errs), ios_errs
        assert any("UserDefaults" in e for e in ios_errs), ios_errs

        # Keychain constant appearing only inside comments must fail.
        comment_only_kc = pathlib.Path(tmp) / "comment_only_kc"
        _write_clean_fixture(comment_only_kc, include_ios=True)
        (comment_only_kc / "mobile/ios/ShelfShared/KeychainStore.swift").write_text(
            "// kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly\n"
            "/* kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly */\n"
            "final class KeychainStore {}\n",
            encoding="utf-8",
        )
        kc_errs = check_all(comment_only_kc)
        assert any("kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly" in e for e in kc_errs), kc_errs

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
    print("check-mobile-shells: ok (shelf-mobile-ffi + iOS shell + workspace + build script)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
