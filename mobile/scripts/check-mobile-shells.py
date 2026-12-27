#!/usr/bin/env python3
"""Static guard for Shelf's mobile shared FFI crate, iOS shell, extensions, and build scripts under mobile/.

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
      `product: ShelfMobileFFI` linked on `Shelf`, empty `DEVELOPMENT_TEAM: ""`, no `info:` block
      overwriting `Info.plist`, and `TARGETED_DEVICE_FAMILY: "1,2"`.
    - All 3 OS extension targets (`ShelfShareExtension`, `ShelfKeyboardExtension`, `ShelfControls`)
      exist in `project.yml`, do NOT link `ShelfMobileFFI`, share `MARKETING_VERSION` parity via
      their `Info.plist` files, declare `ShelfAppIdentifierPrefix == $(AppIdentifierPrefix)`, and
      have the expected `NSExtensionPointIdentifier`.
    - `ShelfShared/ExtensionInboxClient.swift` refuses HTTP redirects (`willPerformHTTPRedirection`
      calling `completionHandler(nil)`), never references `UserDefaults`, and never imports
      `ShelfMobileFFI`.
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
EXTENSION_TARGETS = {
    "ShelfShareExtension": (
        "mobile/ios/ShelfShareExtension/Info.plist",
        "com.apple.share-services",
    ),
    "ShelfKeyboardExtension": (
        "mobile/ios/ShelfKeyboardExtension/Info.plist",
        "com.apple.keyboard-service",
    ),
    "ShelfControls": (
        "mobile/ios/ShelfControls/Info.plist",
        "com.apple.widgetkit-extension",
    ),
}
REQUIRED_IOS_SOURCES = (
    "mobile/ios/ShelfShared/ShelfPalette.swift",
    "mobile/ios/ShelfShared/ShelfAppGroup.swift",
    "mobile/ios/ShelfShared/KeychainStore.swift",
    "mobile/ios/ShelfShared/RecentClipsCache.swift",
    "mobile/ios/ShelfShared/ImageTranscoder.swift",
    "mobile/ios/ShelfShared/ExtensionInboxClient.swift",
    "mobile/ios/ShelfShared/ShelfActionRoute.swift",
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
    "mobile/ios/ShelfShareExtension/ShareViewController.swift",
    "mobile/ios/ShelfKeyboardExtension/ShelfKeyboardViewController.swift",
    "mobile/ios/ShelfControls/ShelfControlsBundle.swift",
    "mobile/ios/ShelfControls/ShelfIntents.swift",
)


def _strip_c_style_comments(source: str) -> str:
    """Character-level Swift/Kotlin comment stripper supporting nested block comments and string literals."""
    out: list[str] = []
    i = 0
    n = len(source)
    block_depth = 0
    in_line_comment = False
    in_string = False
    in_multiline_string = False

    while i < n:
        ch = source[i]
        nxt = source[i + 1] if i + 1 < n else ""

        if in_line_comment:
            if ch == "\n":
                in_line_comment = False
                out.append(ch)
            i += 1
            continue

        if block_depth > 0:
            if ch == "/" and nxt == "*":
                block_depth += 1
                i += 2
            elif ch == "*" and nxt == "/":
                block_depth -= 1
                i += 2
            else:
                if ch == "\n":
                    out.append(ch)
                i += 1
            continue

        if in_multiline_string:
            if source.startswith('"""', i):
                out.append('"""')
                in_multiline_string = False
                i += 3
            elif ch == "\\" and i + 1 < n:
                out.append(source[i : i + 2])
                i += 2
            else:
                out.append(ch)
                i += 1
            continue

        if in_string:
            if ch == "\\" and i + 1 < n:
                out.append(source[i : i + 2])
                i += 2
            elif ch == '"':
                out.append(ch)
                in_string = False
                i += 1
            else:
                out.append(ch)
                i += 1
            continue

        if source.startswith('"""', i):
            out.append('"""')
            in_multiline_string = True
            i += 3
        elif ch == '"':
            out.append(ch)
            in_string = True
            i += 1
        elif ch == "/" and nxt == "/":
            in_line_comment = True
            i += 2
        elif ch == "/" and nxt == "*":
            block_depth = 1
            i += 2
        else:
            out.append(ch)
            i += 1

    return "".join(out)


def _strip_yaml_comment(line: str) -> str:
    """Removes YAML `#` comments outside single/double-quoted scalars."""
    in_single = False
    in_double = False
    i = 0
    n = len(line)
    while i < n:
        ch = line[i]
        if in_single:
            if ch == "'":
                if i + 1 < n and line[i + 1] == "'":
                    i += 2
                    continue
                in_single = False
        elif in_double:
            if ch == "\\" and i + 1 < n:
                i += 2
                continue
            if ch == '"':
                in_double = False
        else:
            if ch == "'":
                in_single = True
            elif ch == '"':
                in_double = True
            elif ch == "#":
                return line[:i]
        i += 1
    return line


def _unquote_yaml_scalar(value: str) -> str:
    v = value.strip()
    if len(v) >= 2 and ((v[0] == '"' and v[-1] == '"') or (v[0] == "'" and v[-1] == "'")):
        return v[1:-1]
    return v


def _extract_target_dependencies(target_block: str) -> list[tuple[str, str]]:
    """Extracts `(key, value)` entries for `package`, `product`, and `target` under a target's
    `dependencies:`, supporting both block-style and inline/multi-line flow-style YAML."""
    entries: list[tuple[str, str]] = []
    dep_indent: int | None = None
    key_re = re.compile(r'^(?:-\s*)?(package|product|target):\s*(.+?)\s*$')
    flow_kv_re = re.compile(
        r'\b(package|product|target)\s*:\s*("(?:[^"\\]|\\.)*"|\'(?:[^\'\\]|\\.)*\'|[^,}\]\s]+)'
    )

    def scan_text(text: str) -> None:
        if "{" in text or "[" in text:
            for m in flow_kv_re.finditer(text):
                entries.append((m.group(1), _unquote_yaml_scalar(m.group(2))))
            return
        m = key_re.match(text)
        if m:
            entries.append((m.group(1), _unquote_yaml_scalar(m.group(2))))

    for raw_line in target_block.splitlines():
        line = _strip_yaml_comment(raw_line)
        stripped = line.strip()
        if not stripped:
            continue
        indent = len(line) - len(line.lstrip(" "))
        if dep_indent is None:
            if stripped == "dependencies:":
                dep_indent = indent
            elif stripped.startswith("dependencies:"):
                rest = stripped[len("dependencies:") :].strip()
                if rest:
                    scan_text(rest)
                dep_indent = indent
            continue
        if indent <= dep_indent and not stripped.startswith(("]", "}", ",")):
            dep_indent = None
            if stripped == "dependencies:":
                dep_indent = indent
            elif stripped.startswith("dependencies:"):
                rest = stripped[len("dependencies:") :].strip()
                if rest:
                    scan_text(rest)
                dep_indent = indent
            continue
        scan_text(stripped)
    return entries


def _extract_target_blocks(yml: str) -> dict[str, str]:
    """Extracts top-level YAML blocks under `targets:` using indentation (stdlib only)."""
    blocks: dict[str, str] = {}
    lines = yml.splitlines(keepends=True)
    in_targets = False
    current_name: str | None = None
    current_lines: list[str] = []

    for line in lines:
        clean = _strip_yaml_comment(line)
        stripped = clean.strip()
        indent = len(clean) - len(clean.lstrip(" "))
        if not in_targets:
            if indent == 0 and stripped == "targets:":
                in_targets = True
            continue
        if stripped and indent == 0:
            if current_name is not None:
                blocks[current_name] = "".join(current_lines)
            break
        if indent == 2 and stripped.endswith(":") and not stripped.startswith("-"):
            if current_name is not None:
                blocks[current_name] = "".join(current_lines)
            current_name = stripped[:-1].strip()
            current_lines = [line]
        elif current_name is not None:
            current_lines.append(line)
    else:
        if current_name is not None:
            blocks[current_name] = "".join(current_lines)

    return blocks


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

        target_blocks = _extract_target_blocks(yml)
        for ext_name in EXTENSION_TARGETS:
            block = target_blocks.get(ext_name)
            if block is None:
                errors.append(f"mobile/ios/project.yml: missing extension target {ext_name}")
                continue
            deps = _extract_target_dependencies(block)
            if any(dep_val == "ShelfMobileFFI" for _, dep_val in deps):
                errors.append(
                    f"mobile/ios/project.yml: extension target {ext_name} must NOT link ShelfMobileFFI"
                )
            has_app_extension_type = any(
                _strip_yaml_comment(raw_line).strip() == "type: app-extension"
                for raw_line in block.splitlines()
            )
            if not has_app_extension_type:
                errors.append(
                    f"mobile/ios/project.yml: extension target {ext_name} must have type: app-extension"
                )

    for ext_name, (rel_plist, expected_point) in EXTENSION_TARGETS.items():
        ext_plist_path = root / rel_plist
        if not ext_plist_path.is_file():
            errors.append(f"{rel_plist}: missing")
            continue
        try:
            with ext_plist_path.open("rb") as f:
                ext_plist = plistlib.load(f)
        except Exception as exc:  # pragma: no cover - defensive
            errors.append(f"{rel_plist}: invalid plist: {exc}")
            continue

        if version and ext_plist.get("CFBundleShortVersionString") != version:
            errors.append(
                f"{rel_plist}: CFBundleShortVersionString must match workspace version {version!r}, "
                f"got {ext_plist.get('CFBundleShortVersionString')!r}"
            )
        if ext_plist.get("CFBundleVersion") != "$(CURRENT_PROJECT_VERSION)":
            errors.append(f"{rel_plist}: CFBundleVersion must be '$(CURRENT_PROJECT_VERSION)'")
        if not ext_plist.get("ShelfBuildSHA"):
            errors.append(f"{rel_plist}: missing ShelfBuildSHA")
        if ext_plist.get("ShelfAppIdentifierPrefix") != "$(AppIdentifierPrefix)":
            errors.append(
                f"{rel_plist}: ShelfAppIdentifierPrefix must be '$(AppIdentifierPrefix)'"
            )
        ext_ats = ext_plist.get("NSAppTransportSecurity", {})
        if isinstance(ext_ats, dict) and ext_ats.get("NSAllowsArbitraryLoads") is True:
            errors.append(f"{rel_plist}: NSAllowsArbitraryLoads must not be true")
        ext_dict = ext_plist.get("NSExtension", {})
        actual_point = ext_dict.get("NSExtensionPointIdentifier") if isinstance(ext_dict, dict) else None
        if actual_point != expected_point:
            errors.append(
                f"{rel_plist}: NSExtensionPointIdentifier must be {expected_point!r}, got {actual_point!r}"
            )

    for rel in REQUIRED_IOS_SOURCES:
        if not (root / rel).is_file():
            errors.append(f"{rel}: missing")

    keychain_path = ios_dir / "ShelfShared/KeychainStore.swift"
    if keychain_path.is_file():
        code_only = _strip_c_style_comments(keychain_path.read_text(encoding="utf-8"))
        if "kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly" not in code_only:
            errors.append(
                "mobile/ios/ShelfShared/KeychainStore.swift: must use kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly"
            )
        if "UserDefaults" in code_only:
            errors.append(
                "mobile/ios/ShelfShared/KeychainStore.swift: must never store tokens in UserDefaults"
            )

    ext_client_path = ios_dir / "ShelfShared/ExtensionInboxClient.swift"
    if ext_client_path.is_file():
        code_only = _strip_c_style_comments(ext_client_path.read_text(encoding="utf-8"))
        if "willPerformHTTPRedirection" not in code_only or "completionHandler(nil)" not in code_only:
            errors.append(
                "mobile/ios/ShelfShared/ExtensionInboxClient.swift: must refuse redirects via willPerformHTTPRedirection calling completionHandler(nil)"
            )
        if "UserDefaults" in code_only:
            errors.append(
                "mobile/ios/ShelfShared/ExtensionInboxClient.swift: must never store tokens in UserDefaults"
            )
        if re.search(r'^\s*import\s+ShelfMobileFFI\b', code_only, re.MULTILINE):
            errors.append(
                "mobile/ios/ShelfShared/ExtensionInboxClient.swift: must never import ShelfMobileFFI"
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
    errors.extend(check_android(root, version))
    return errors


def _strip_hash_comments(text: str) -> str:
    return "\n".join(re.sub(r"#.*$", "", line) for line in text.splitlines())


def check_android(root: pathlib.Path, version: str) -> list[str]:
    errors: list[str] = []
    android_dir = root / "mobile/android"
    if not android_dir.is_dir():
        return errors

    gradle_path = android_dir / "app/build.gradle.kts"
    if not gradle_path.is_file():
        errors.append("mobile/android/app/build.gradle.kts: missing")
    else:
        gradle = _strip_c_style_comments(gradle_path.read_text(encoding="utf-8"))
        if version:
            m = re.search(r'^\s*versionName\s*=\s*"([^"]+)"\s*$', gradle, re.MULTILINE)
            if not m or m.group(1) != version:
                errors.append(
                    f"mobile/android/app/build.gradle.kts: versionName must match {version!r}, "
                    f"got {m.group(1) if m else None!r}"
                )
        if not re.search(r'\buseLegacyPackaging\s*=\s*false\b', gradle):
            errors.append(
                "mobile/android/app/build.gradle.kts: jniLibs must set useLegacyPackaging = false for 16 KB alignment"
            )
        if "vendor/uniffi" not in gradle:
            errors.append(
                "mobile/android/app/build.gradle.kts: must include vendor/uniffi in sourceSets"
            )
        if "net.java.dev.jna:jna:" not in gradle:
            errors.append(
                "mobile/android/app/build.gradle.kts: must depend on net.java.dev.jna:jna:"
            )
        if re.search(r'\bokhttp\b', gradle, re.IGNORECASE):
            errors.append(
                "mobile/android/app/build.gradle.kts: must not depend on okhttp (use shelf-mobile-ffi)"
            )

    catalog_path = android_dir / "gradle/libs.versions.toml"
    if catalog_path.is_file():
        catalog_text = _strip_hash_comments(catalog_path.read_text(encoding="utf-8"))
        if re.search(r'\bokhttp\b', catalog_text, re.IGNORECASE):
            errors.append(
                "mobile/android/gradle/libs.versions.toml: must not declare okhttp (use shelf-mobile-ffi)"
            )

    proguard_path = android_dir / "app/proguard-rules.pro"
    if not proguard_path.is_file():
        errors.append("mobile/android/app/proguard-rules.pro: missing")
    else:
        proguard = _strip_hash_comments(proguard_path.read_text(encoding="utf-8"))
        if not re.search(
            r'^\s*-keep\s+class\s+com\.sun\.jna\.\*\*\s*\{\s*\*\s*;\s*\}',
            proguard,
            re.MULTILINE,
        ):
            errors.append(
                "mobile/android/app/proguard-rules.pro: must keep com.sun.jna.** { *; }"
            )
        if not re.search(
            r'^\s*-keep\s+class\s+uniffi\.shelf_mobile_ffi\.\*\*\s*\{\s*\*\s*;\s*\}',
            proguard,
            re.MULTILINE,
        ):
            errors.append(
                "mobile/android/app/proguard-rules.pro: must keep uniffi.shelf_mobile_ffi.** { *; }"
            )

    return errors


def _write_clean_fixture(
    root: pathlib.Path,
    *,
    include_ios: bool = False,
    include_android: bool = False,
) -> None:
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
        for d in (
            "mobile/ios/ShelfShared",
            "mobile/ios/Shelf",
            "mobile/ios/ShelfShareExtension",
            "mobile/ios/ShelfKeyboardExtension",
            "mobile/ios/ShelfControls",
        ):
            (root / d).mkdir(parents=True)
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
        for ext_name, (rel_plist, point) in EXTENSION_TARGETS.items():
            ext_plist = {
                "CFBundleShortVersionString": "0.1.0",
                "CFBundleVersion": "$(CURRENT_PROJECT_VERSION)",
                "ShelfBuildSHA": "$(SHELF_BUILD_SHA)",
                "ShelfAppIdentifierPrefix": "$(AppIdentifierPrefix)",
                "NSAppTransportSecurity": {"NSAllowsArbitraryLoads": False},
                "NSExtension": {"NSExtensionPointIdentifier": point},
            }
            with (root / rel_plist).open("wb") as f:
                plistlib.dump(ext_plist, f)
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
            '        DEVELOPMENT_TEAM: ""\n'
            '  ShelfShareExtension:\n'
            '    type: app-extension\n'
            '    settings:\n'
            '      base:\n'
            '        DEVELOPMENT_TEAM: ""\n'
            '  ShelfKeyboardExtension:\n'
            '    type: app-extension\n'
            '    settings:\n'
            '      base:\n'
            '        DEVELOPMENT_TEAM: ""\n'
            '  ShelfControls:\n'
            '    type: app-extension\n'
            '    settings:\n'
            '      base:\n'
            '        DEVELOPMENT_TEAM: ""\n',
            encoding="utf-8",
        )
        for rel in REQUIRED_IOS_SOURCES:
            content = "// stub\n"
            if rel.endswith("KeychainStore.swift"):
                content = "let a = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly\n"
            elif rel.endswith("ExtensionInboxClient.swift"):
                content = (
                    "func urlSession(_ s: URLSession, task: URLSessionTask, "
                    "willPerformHTTPRedirection r: HTTPURLResponse, "
                    "newRequest q: URLRequest, completionHandler: @escaping (URLRequest?) -> Void) {\n"
                    "    completionHandler(nil)\n"
                    "}\n"
                )
            (root / rel).write_text(content, encoding="utf-8")
    if include_android:
        (root / "mobile/android/app").mkdir(parents=True)
        (root / "mobile/android/gradle").mkdir(parents=True)
        (root / "mobile/android/app/build.gradle.kts").write_text(
            'android {\n'
            '    defaultConfig {\n'
            '        versionName = "0.1.0"\n'
            '    }\n'
            '    sourceSets { getByName("main") { kotlin.srcDir("vendor/uniffi") } }\n'
            '    packaging { jniLibs { useLegacyPackaging = false } }\n'
            '}\n'
            'dependencies {\n'
            '    implementation("net.java.dev.jna:jna:5.17.0@aar")\n'
            '}\n',
            encoding="utf-8",
        )
        (root / "mobile/android/gradle/libs.versions.toml").write_text(
            '[versions]\njna = "5.17.0"\n',
            encoding="utf-8",
        )
        (root / "mobile/android/app/proguard-rules.pro").write_text(
            '-keep class com.sun.jna.** { *; }\n'
            '-keep class uniffi.shelf_mobile_ffi.** { *; }\n',
            encoding="utf-8",
        )


def self_test() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        base = pathlib.Path(tmp) / "clean"
        _write_clean_fixture(base, include_ios=True, include_android=True)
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

        # Keychain constant appearing only inside nested/line comments must fail.
        comment_only_kc = pathlib.Path(tmp) / "comment_only_kc"
        _write_clean_fixture(comment_only_kc, include_ios=True)
        (comment_only_kc / "mobile/ios/ShelfShared/KeychainStore.swift").write_text(
            "// kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly\n"
            "/* outer /* nested */ still comment kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly */\n"
            'let note = "/* not a comment */ https://example.com"\n'
            "final class KeychainStore {}\n",
            encoding="utf-8",
        )
        kc_errs = check_all(comment_only_kc)
        assert any("kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly" in e for e in kc_errs), kc_errs

        # String literal containing `//` or `/*` must not hide code that follows.
        str_literal_ok = pathlib.Path(tmp) / "str_literal_ok"
        _write_clean_fixture(str_literal_ok, include_ios=True)
        (str_literal_ok / "mobile/ios/ShelfShared/KeychainStore.swift").write_text(
            'let url = "https://example.com"\n'
            'let block = "/* not a comment"\n'
            "let a = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly\n",
            encoding="utf-8",
        )
        assert check_all(str_literal_ok) == [], check_all(str_literal_ok)

        # Comment mentioning ShelfMobileFFI in an extension target must pass.
        comment_ffi_ok = pathlib.Path(tmp) / "comment_ffi_ok"
        _write_clean_fixture(comment_ffi_ok, include_ios=True)
        yml_ok = (comment_ffi_ok / "mobile/ios/project.yml").read_text(encoding="utf-8")
        yml_ok = yml_ok.replace(
            "  ShelfShareExtension:\n    type: app-extension\n",
            "  ShelfShareExtension:\n    type: app-extension # never link ShelfMobileFFI\n"
            "    dependencies:\n      # - package: ShelfMobileFFI\n",
        )
        (comment_ffi_ok / "mobile/ios/project.yml").write_text(yml_ok, encoding="utf-8")
        assert check_all(comment_ffi_ok) == [], check_all(comment_ffi_ok)

        # Flow-style YAML dependencies linking ShelfMobileFFI must be caught too.
        for label, snippet in [
            ("inline_flow", "    dependencies: [{package: ShelfMobileFFI, product: ShelfMobileFFI}]\n"),
            ("item_flow", "    dependencies:\n      - {package: ShelfMobileFFI}\n"),
        ]:
            flow_bad = pathlib.Path(tmp) / f"flow_bad_{label}"
            _write_clean_fixture(flow_bad, include_ios=True)
            yml_flow = (flow_bad / "mobile/ios/project.yml").read_text(encoding="utf-8")
            yml_flow = yml_flow.replace(
                "  ShelfShareExtension:\n    type: app-extension\n",
                f"  ShelfShareExtension:\n    type: app-extension\n{snippet}",
            )
            (flow_bad / "mobile/ios/project.yml").write_text(yml_flow, encoding="utf-8")
            flow_errs = check_all(flow_bad)
            assert any("ShelfShareExtension must NOT link ShelfMobileFFI" in e for e in flow_errs), (
                label,
                flow_errs,
            )

        # Extension violations: linking ShelfMobileFFI, missing Info.plist, wrong extension point,
        # bad ExtensionInboxClient (missing no-redirect, UserDefaults, ShelfMobileFFI import).
        bad_ext = pathlib.Path(tmp) / "bad_ext"
        _write_clean_fixture(bad_ext, include_ios=True)
        yml = (bad_ext / "mobile/ios/project.yml").read_text(encoding="utf-8")
        yml = yml.replace(
            "  ShelfKeyboardExtension:\n    type: app-extension\n",
            "  ShelfKeyboardExtension:\n    type: app-extension\n    dependencies:\n      - package: ShelfMobileFFI\n        product: ShelfMobileFFI\n",
        )
        (bad_ext / "mobile/ios/project.yml").write_text(yml, encoding="utf-8")
        (bad_ext / "mobile/ios/ShelfControls/Info.plist").unlink()
        with (bad_ext / "mobile/ios/ShelfShareExtension/Info.plist").open("wb") as f:
            plistlib.dump(
                {
                    "CFBundleShortVersionString": "0.1.0",
                    "CFBundleVersion": "$(CURRENT_PROJECT_VERSION)",
                    "ShelfBuildSHA": "$(SHELF_BUILD_SHA)",
                    "ShelfAppIdentifierPrefix": "$(AppIdentifierPrefix)",
                    "NSExtension": {"NSExtensionPointIdentifier": "com.apple.wrong-point"},
                },
                f,
            )
        (bad_ext / "mobile/ios/ShelfShared/ExtensionInboxClient.swift").write_text(
            "import ShelfMobileFFI\nUserDefaults.standard.set(token, forKey: \"t\")\n",
            encoding="utf-8",
        )
        ext_errs = check_all(bad_ext)
        assert any("ShelfKeyboardExtension must NOT link ShelfMobileFFI" in e for e in ext_errs), ext_errs
        assert any("ShelfControls/Info.plist: missing" in e for e in ext_errs), ext_errs
        assert any("com.apple.share-services" in e for e in ext_errs), ext_errs
        assert any("willPerformHTTPRedirection" in e for e in ext_errs), ext_errs
        assert any("ExtensionInboxClient.swift: must never store tokens in UserDefaults" in e for e in ext_errs), ext_errs
        assert any("ExtensionInboxClient.swift: must never import ShelfMobileFFI" in e for e in ext_errs), ext_errs

        # Planted Android failures: wrong versionName, legacy packaging, missing vendor/uniffi,
        # missing JNA, okhttp reintroduced, missing R8 keep rules.
        bad_android = pathlib.Path(tmp) / "bad_android"
        _write_clean_fixture(bad_android, include_android=True)
        (bad_android / "mobile/android/app/build.gradle.kts").write_text(
            'android {\n'
            '    defaultConfig { versionName = "9.9.9" }\n'
            '    packaging { jniLibs { useLegacyPackaging = true } }\n'
            '}\n'
            'dependencies {\n'
            '    implementation(libs.okhttp)\n'
            '}\n',
            encoding="utf-8",
        )
        (bad_android / "mobile/android/gradle/libs.versions.toml").write_text(
            '[versions]\nokhttp = "4.12.0"\n',
            encoding="utf-8",
        )
        (bad_android / "mobile/android/app/proguard-rules.pro").write_text(
            '# -keep class com.sun.jna.** { *; }\n',
            encoding="utf-8",
        )
        android_errs = check_all(bad_android)
        assert any("versionName must match" in e for e in android_errs), android_errs
        assert any("useLegacyPackaging = false" in e for e in android_errs), android_errs
        assert any("vendor/uniffi" in e for e in android_errs), android_errs
        assert any("net.java.dev.jna:jna:" in e for e in android_errs), android_errs
        assert any("build.gradle.kts: must not depend on okhttp" in e for e in android_errs), android_errs
        assert any("libs.versions.toml: must not declare okhttp" in e for e in android_errs), android_errs
        assert any("com.sun.jna.**" in e for e in android_errs), android_errs
        assert any("uniffi.shelf_mobile_ffi.**" in e for e in android_errs), android_errs

        # Commented-out Android Gradle requirements and bare ProGuard -keep rules must fail.
        commented_android = pathlib.Path(tmp) / "commented_android"
        _write_clean_fixture(commented_android, include_android=True)
        (commented_android / "mobile/android/app/build.gradle.kts").write_text(
            'android {\n'
            '    defaultConfig { versionName = "0.1.0" }\n'
            '    // sourceSets { getByName("main") { kotlin.srcDir("vendor/uniffi") } }\n'
            '    /* outer /* nested */ packaging { jniLibs { useLegacyPackaging = false } } */\n'
            '}\n'
            'dependencies {\n'
            '    // implementation("net.java.dev.jna:jna:5.17.0@aar")\n'
            '}\n',
            encoding="utf-8",
        )
        (commented_android / "mobile/android/app/proguard-rules.pro").write_text(
            '-keep class com.sun.jna.**\n'
            '-keep class uniffi.shelf_mobile_ffi.** { *; }\n',
            encoding="utf-8",
        )
        commented_errs = check_all(commented_android)
        assert any("useLegacyPackaging = false" in e for e in commented_errs), commented_errs
        assert any("vendor/uniffi" in e for e in commented_errs), commented_errs
        assert any("net.java.dev.jna:jna:" in e for e in commented_errs), commented_errs
        assert any("com.sun.jna.** { *; }" in e for e in commented_errs), commented_errs
        assert not any("uniffi.shelf_mobile_ffi.**" in e for e in commented_errs), commented_errs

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
    print("check-mobile-shells: ok (shelf-mobile-ffi + iOS shell + extensions + Android shell + workspace + build script)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
