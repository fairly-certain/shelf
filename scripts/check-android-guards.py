#!/usr/bin/env python3
"""Static Android security and hygiene guards enforced by `make check` and CI.

Scans `mobile/android/app/src/{main,play,personal,release}/` (and Gradle build/catalog files for
deprecated crypto dependencies) and fails loudly with `path:line: reason` on regressions:
1. `EncryptedSharedPreferences` / `androidx.security:security-crypto` forbidden (use DataStore +
   Tink `Aead`).
2. Manifest backup hygiene (parsed structurally with `xml.etree.ElementTree`):
   - `src/main/AndroidManifest.xml` must explicitly set `android:allowBackup="false"`.
   - No `AndroidManifest.xml` under `mobile/android/app/src/` may set `android:allowBackup="true"`.
3. Cleartext hygiene (parsed structurally with `xml.etree.ElementTree`):
   - `android:usesCleartextTraffic="true"` forbidden in `src/{main,play,personal,release}/`
     manifests.
   - `res/xml/network_security_config*.xml` under `src/{main,play,personal,release}/` may not set
     `cleartextTrafficPermitted="true"` on `<base-config>`, nor on `<domain-config>` unless every
     `<domain>` inside it is a loopback address (`localhost`, `127.0.0.1`, `::1`, `10.0.2.2`).
4. `runBlocking` forbidden in any `*Service.kt` file under `src/{main,play,personal,release}/`.
5. Reference-only notifications & WorkManager `Data` (comment-stripped, multiline-aware):
   - `EXTRA_CLIP_TEXT` forbidden anywhere under `src/{main,play,personal,release}/`.
   - `putExtra` / `PendingIntent` calls must not pass `KEY_TEXT`, `KEY_CLIP_TEXT`,
     `EXTRA_CLIP_TEXT`, `"text"`, or `"clip_text"`.
   - `workDataOf(...)` and `putString(...)` must not pass `KEY_TEXT`, `KEY_CLIP_TEXT`, `"text"`,
     or `"clip_text"`.
6. Internal capture/notification/sync components must explicitly set `android:exported="false"`.
   System-bound components (`ShelfClipboardImeService`, `ShelfTileService`) must enforce their
   Android system bind permission when exported.
7. No real Tailscale tailnet suffixes (`*.tail<hex>.ts.net`) anywhere under `mobile/android/`
   (including `test/`, `androidTest/`, and Gradle configs). No live Shelf tokens
   (`shf_[A-Za-z0-9_-]{6,}`) in `src/{main,play,personal,release}/` (tests excluded so fake
   test tokens remain allowed).
8. R8 full-mode keep rules in `mobile/android/app/proguard-rules.pro`:
   - Must keep `<init>()` on `extends androidx.room.RoomDatabase` (required under AGP 9 R8 full
     mode because `room-runtime:2.6.1` pulled in by WorkManager omits `{ <init>(); }`).
   - Must keep `dev.fairlycertain.shelf.data.ClipUploadWorker`.
"""

from __future__ import annotations

import pathlib
import re
import sys
import tempfile
import xml.etree.ElementTree as ET

ROOT = pathlib.Path(__file__).resolve().parent.parent
ANDROID_NS = "{http://schemas.android.com/apk/res/android}"
PROD_SOURCE_SETS = ("main", "play", "personal", "release")

ENCRYPTED_PREFS_RE = re.compile(r"\bEncryptedSharedPreferences\b")
SECURITY_CRYPTO_RE = re.compile(r"androidx\.security:security-crypto")
TOML_SECURITY_CRYPTO_RE = re.compile(r"""["']security-crypto["']""")
RUN_BLOCKING_RE = re.compile(r"\brunBlocking\b")
EXTRA_CLIP_TEXT_RE = re.compile(r"\bEXTRA_CLIP_TEXT\b")

PUT_EXTRA_CALL_RE = re.compile(r"\bputExtra\s*\(")
PUT_EXTRA_FORBIDDEN_KEY_RE = re.compile(
    r"""^\s*(?:[\w.]+\.)?(?:KEY_TEXT|KEY_CLIP_TEXT|EXTRA_CLIP_TEXT)\b\s*,|^\s*["'](?:text|clip_text)["']\s*,""",
    re.DOTALL,
)
WORK_DATA_OF_RE = re.compile(r"\bworkDataOf\s*\(")
WORK_DATA_FORBIDDEN_KEY_RE = re.compile(
    r"""(?:\b(?:KEY_TEXT|KEY_CLIP_TEXT)\b|["'](?:text|clip_text)["'])\s+to\b""",
    re.DOTALL,
)
PUT_STRING_CALL_RE = re.compile(r"\bputString\s*\(")
PUT_STRING_FORBIDDEN_KEY_RE = re.compile(
    r"""^\s*(?:[\w.]+\.)?(?:KEY_TEXT|KEY_CLIP_TEXT)\b\s*,|^\s*["'](?:text|clip_text)["']\s*,""",
    re.DOTALL,
)

INTERNAL_COMPONENT_RE = re.compile(
    r"(?:^|\.)("
    r"TileCaptureActivity|ClipboardNotificationReceiver|ClipboardCaptureActivity|"
    r"ClipTileService|ShareReceiverActivity|ScreenshotConfirmReceiver|"
    r"ShelfSyncService|QrScannerActivity|SnapCameraActivity"
    r")$"
)
SYSTEM_BOUND_COMPONENT_PERMISSIONS = {
    "ShelfClipboardImeService": "android.permission.BIND_INPUT_METHOD",
    "ShelfTileService": "android.permission.BIND_QUICK_SETTINGS_TILE",
}
SYSTEM_BOUND_COMPONENT_RE = re.compile(
    r"(?:^|\.)(" + "|".join(SYSTEM_BOUND_COMPONENT_PERMISSIONS) + r")$"
)

LOOPBACK_DOMAINS = frozenset({"localhost", "127.0.0.1", "::1", "10.0.2.2"})
TAILNET_HOST_RE = re.compile(r"\.tail[0-9a-f]{4,}\.ts\.net\b", re.IGNORECASE)
LIVE_TOKEN_RE = re.compile(r"\bshf_[A-Za-z0-9_-]{6,}\b")

TEXT_SUFFIXES = {".kt", ".kts", ".gradle", ".xml", ".pro", ".properties", ".java", ".json", ".toml"}
CODE_SUFFIXES = {".kt", ".kts", ".gradle", ".java"}
ANDROID_SKIP_DIRS = {".gradle", ".kotlin", "build"}


def _line_of_offset(text: str, offset: int) -> int:
    return text.count("\n", 0, offset) + 1


def _find_line(text: str, needle: str) -> int:
    for lineno, line in enumerate(text.splitlines(), start=1):
        if needle in line:
            return lineno
    return 1


def _strip_xml_comments(text: str) -> str:
    return re.sub(
        r"<!--.*?-->",
        lambda m: re.sub(r"[^\n]", " ", m.group(0)),
        text,
        flags=re.DOTALL,
    )


def _strip_kotlin_comments(text: str) -> str:
    """Replace Kotlin `//` and nested `/* ... */` comments with spaces, preserving newlines."""
    out: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        nxt = text[i + 1] if i + 1 < n else ""

        # Line comment
        if ch == "/" and nxt == "/":
            out.append("  ")
            i += 2
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue

        # Nested block comment
        if ch == "/" and nxt == "*":
            depth = 1
            out.append("  ")
            i += 2
            while i < n and depth > 0:
                if text[i] == "/" and i + 1 < n and text[i + 1] == "*":
                    depth += 1
                    out.append("  ")
                    i += 2
                elif text[i] == "*" and i + 1 < n and text[i + 1] == "/":
                    depth -= 1
                    out.append("  ")
                    i += 2
                else:
                    out.append("\n" if text[i] == "\n" else " ")
                    i += 1
            continue

        # Triple-quoted raw string
        if text[i : i + 3] == '"""':
            out.append('"""')
            i += 3
            while i < n:
                if text[i : i + 3] == '"""':
                    out.append('"""')
                    i += 3
                    break
                out.append(text[i])
                i += 1
            continue

        # Normal string literal
        if ch == '"':
            out.append(ch)
            i += 1
            while i < n:
                c = text[i]
                out.append(c)
                i += 1
                if c == "\\" and i < n:
                    out.append(text[i])
                    i += 1
                elif c == '"':
                    break
            continue

        # Char literal
        if ch == "'":
            out.append(ch)
            i += 1
            while i < n:
                c = text[i]
                out.append(c)
                i += 1
                if c == "\\" and i < n:
                    out.append(text[i])
                    i += 1
                elif c == "'":
                    break
            continue

        out.append(ch)
        i += 1
    return "".join(out)


def _extract_call_args(text: str, open_paren_idx: int) -> str:
    """Return contents inside balanced parentheses starting at `open_paren_idx`."""
    depth = 0
    i = open_paren_idx
    n = len(text)
    while i < n:
        ch = text[i]
        if text[i : i + 3] == '"""':
            i += 3
            while i < n and text[i : i + 3] != '"""':
                i += 1
            i += 3
            continue
        if ch == '"':
            i += 1
            while i < n:
                if text[i] == "\\":
                    i += 2
                    continue
                if text[i] == '"':
                    i += 1
                    break
                i += 1
            continue
        if ch == "'":
            i += 1
            while i < n:
                if text[i] == "\\":
                    i += 2
                    continue
                if text[i] == "'":
                    i += 1
                    break
                i += 1
            continue
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                return text[open_paren_idx + 1 : i]
        i += 1
    return text[open_paren_idx + 1 :]


def check_no_encrypted_prefs(text: str, rel_path: str) -> list[str]:
    errors: list[str] = []
    is_toml = rel_path.endswith(".toml")
    cleaned = text if is_toml else _strip_kotlin_comments(text)
    for lineno, line in enumerate(cleaned.splitlines(), start=1):
        if is_toml and line.strip().startswith("#"):
            continue
        if ENCRYPTED_PREFS_RE.search(line):
            errors.append(
                f"{rel_path}:{lineno}: EncryptedSharedPreferences is forbidden; "
                "use DataStore + Tink Aead"
            )
        if SECURITY_CRYPTO_RE.search(line) or (is_toml and TOML_SECURITY_CRYPTO_RE.search(line)):
            errors.append(
                f"{rel_path}:{lineno}: androidx.security:security-crypto is forbidden; "
                "use DataStore + Tink Aead"
            )
    return errors


def check_manifest_backup(
    text: str, rel_path: str, *, require_explicit_false: bool = False
) -> list[str]:
    errors: list[str] = []
    try:
        root = ET.fromstring(text)
    except ET.ParseError as exc:
        return [f"{rel_path}:{exc.position[0]}: invalid AndroidManifest.xml: {exc}"]

    applications = list(root.findall("application"))
    if require_explicit_false and not applications:
        errors.append(
            f"{rel_path}:1: missing <application> element with explicit "
            'android:allowBackup="false"'
        )
        return errors

    for app in applications:
        allow_backup = app.attrib.get(f"{ANDROID_NS}allowBackup")
        if allow_backup is not None and allow_backup.strip().lower() == "true":
            lineno = _find_line(text, "allowBackup")
            errors.append(
                f"{rel_path}:{lineno}: android:allowBackup=\"true\" is forbidden; "
                'keep backup disabled (android:allowBackup="false")'
            )
        elif require_explicit_false and (
            allow_backup is None or allow_backup.strip().lower() != "false"
        ):
            lineno = _find_line(text, "<application")
            found = (
                f'android:allowBackup="{allow_backup}"'
                if allow_backup is not None
                else "missing android:allowBackup"
            )
            errors.append(
                f"{rel_path}:{lineno}: main manifest <application> must explicitly set "
                f'android:allowBackup="false" ({found}; Android defaults to true)'
            )
    return errors


def check_no_cleartext_traffic(text: str, rel_path: str) -> list[str]:
    errors: list[str] = []
    try:
        root = ET.fromstring(text)
    except ET.ParseError as exc:
        return [f"{rel_path}:{exc.position[0]}: invalid AndroidManifest.xml: {exc}"]

    for app in root.iter("application"):
        cleartext = app.attrib.get(f"{ANDROID_NS}usesCleartextTraffic")
        if cleartext is not None and cleartext.strip().lower() == "true":
            lineno = _find_line(text, "usesCleartextTraffic")
            errors.append(
                f"{rel_path}:{lineno}: android:usesCleartextTraffic=\"true\" is forbidden "
                "in main/play/personal/release manifests; isolate loopback HTTP in src/debug/"
            )
    return errors


def _check_domain_config_cleartext(
    elem: ET.Element, text: str, rel_path: str, inherited_cleartext: bool, errors: list[str]
) -> None:
    attr = elem.attrib.get("cleartextTrafficPermitted")
    if attr is not None:
        cleartext = attr.strip().lower() == "true"
    else:
        cleartext = inherited_cleartext

    if cleartext:
        direct_domains = elem.findall("domain")
        if not direct_domains and not elem.findall("domain-config"):
            lineno = _find_line(text, "cleartextTrafficPermitted")
            errors.append(
                f"{rel_path}:{lineno}: <domain-config cleartextTrafficPermitted=\"true\"> "
                "must declare explicit loopback <domain> entries"
            )
        for domain_elem in direct_domains:
            domain = (domain_elem.text or "").strip().lower()
            if domain not in LOOPBACK_DOMAINS:
                lineno = _find_line(text, domain) if domain else _find_line(text, "<domain")
                errors.append(
                    f"{rel_path}:{lineno}: <domain-config cleartextTrafficPermitted=\"true\"> "
                    f"forbids non-loopback domain {domain!r} (allowed: {sorted(LOOPBACK_DOMAINS)})"
                )

    for child in elem.findall("domain-config"):
        _check_domain_config_cleartext(child, text, rel_path, cleartext, errors)


def check_network_security_config(text: str, rel_path: str) -> list[str]:
    errors: list[str] = []
    try:
        root = ET.fromstring(text)
    except ET.ParseError as exc:
        return [f"{rel_path}:{exc.position[0]}: invalid network_security_config XML: {exc}"]

    for base in root.findall("base-config"):
        attr = base.attrib.get("cleartextTrafficPermitted")
        if attr is not None and attr.strip().lower() == "true":
            lineno = _find_line(text, "base-config")
            errors.append(
                f"{rel_path}:{lineno}: <base-config cleartextTrafficPermitted=\"true\"> "
                "is forbidden in production source sets"
            )

    for domain_cfg in root.findall("domain-config"):
        _check_domain_config_cleartext(domain_cfg, text, rel_path, False, errors)

    return errors


def check_no_service_run_blocking(text: str, rel_path: str) -> list[str]:
    errors: list[str] = []
    cleaned = _strip_kotlin_comments(text)
    for lineno, line in enumerate(cleaned.splitlines(), start=1):
        if RUN_BLOCKING_RE.search(line):
            errors.append(
                f"{rel_path}:{lineno}: runBlocking is forbidden in Service/Tile files; "
                "use an async coroutine scope"
            )
    return errors


def check_no_plaintext_pending_intent(text: str, rel_path: str) -> list[str]:
    errors: list[str] = []
    is_xml = rel_path.endswith(".xml")
    cleaned = _strip_xml_comments(text) if is_xml else _strip_kotlin_comments(text)

    for match in EXTRA_CLIP_TEXT_RE.finditer(cleaned):
        lineno = _line_of_offset(cleaned, match.start())
        errors.append(
            f"{rel_path}:{lineno}: EXTRA_CLIP_TEXT is forbidden; notifications must carry "
            "ItemId references only, never clip plaintext in PendingIntents"
        )

    if is_xml:
        return errors

    for match in PUT_EXTRA_CALL_RE.finditer(cleaned):
        args = _extract_call_args(cleaned, match.end() - 1)
        if PUT_EXTRA_FORBIDDEN_KEY_RE.search(args):
            lineno = _line_of_offset(cleaned, match.start())
            errors.append(
                f"{rel_path}:{lineno}: putExtra must not carry clip plaintext key; "
                "pass ItemId references only"
            )
    return errors


def check_no_plaintext_workmanager_data(text: str, rel_path: str) -> list[str]:
    errors: list[str] = []
    cleaned = _strip_kotlin_comments(text)

    for match in WORK_DATA_OF_RE.finditer(cleaned):
        args = _extract_call_args(cleaned, match.end() - 1)
        if WORK_DATA_FORBIDDEN_KEY_RE.search(args):
            lineno = _line_of_offset(cleaned, match.start())
            errors.append(
                f"{rel_path}:{lineno}: workDataOf must not carry KEY_TEXT/\"text\" plaintext; "
                "pass a private temp file path instead"
            )

    for match in PUT_STRING_CALL_RE.finditer(cleaned):
        args = _extract_call_args(cleaned, match.end() - 1)
        if PUT_STRING_FORBIDDEN_KEY_RE.search(args):
            lineno = _line_of_offset(cleaned, match.start())
            errors.append(
                f"{rel_path}:{lineno}: putString must not write KEY_TEXT/\"text\" into Data; "
                "pass a private temp file path instead"
            )
    return errors


def check_internal_components_not_exported(text: str, rel_path: str) -> list[str]:
    errors: list[str] = []
    try:
        root = ET.fromstring(text)
    except ET.ParseError as exc:
        return [f"{rel_path}:{exc.position[0]}: invalid AndroidManifest.xml: {exc}"]
    for elem in root.iter():
        if elem.tag not in ("activity", "activity-alias", "receiver", "service"):
            continue
        name = elem.attrib.get(f"{ANDROID_NS}name", "")
        match = INTERNAL_COMPONENT_RE.search(name)
        if match:
            exported = elem.attrib.get(f"{ANDROID_NS}exported")
            if exported != "false":
                lineno = _find_line(text, name)
                found = (
                    f'android:exported="{exported}"'
                    if exported is not None
                    else "missing android:exported"
                )
                errors.append(
                    f"{rel_path}:{lineno}: internal component {match.group(1)} must set "
                    f'android:exported="false" ({found})'
                )
            continue

        sys_match = SYSTEM_BOUND_COMPONENT_RE.search(name)
        if sys_match:
            comp_name = sys_match.group(1)
            exported = elem.attrib.get(f"{ANDROID_NS}exported")
            required_perm = SYSTEM_BOUND_COMPONENT_PERMISSIONS[comp_name]
            actual_perm = elem.attrib.get(f"{ANDROID_NS}permission")
            if exported != "false" and actual_perm != required_perm:
                lineno = _find_line(text, name)
                found = (
                    f'android:permission="{actual_perm}"'
                    if actual_perm is not None
                    else "missing android:permission"
                )
                errors.append(
                    f"{rel_path}:{lineno}: system-bound component {comp_name} must require "
                    f'android:permission="{required_perm}" when exported ({found})'
                )
    return errors


def check_no_personal_strings(text: str, rel_path: str) -> list[str]:
    errors: list[str] = []
    for lineno, line in enumerate(text.splitlines(), start=1):
        host = TAILNET_HOST_RE.search(line)
        if host:
            errors.append(
                f"{rel_path}:{lineno}: private Tailscale tailnet suffix {host.group(0)!r} "
                "in Android file (use *.example.ts.net in tests/docs)"
            )
    return errors


def check_no_live_tokens(text: str, rel_path: str) -> list[str]:
    errors: list[str] = []
    for lineno, line in enumerate(text.splitlines(), start=1):
        token = LIVE_TOKEN_RE.search(line)
        if token:
            errors.append(
                f"{rel_path}:{lineno}: possible live Shelf token {token.group(0)[:14]}... "
                "in production Android source"
            )
    return errors


def check_no_personal_strings_or_secrets(text: str, rel_path: str) -> list[str]:
    return check_no_personal_strings(text, rel_path) + check_no_live_tokens(text, rel_path)


def run_all(root: pathlib.Path) -> tuple[list[str], int]:
    errors: list[str] = []
    scanned = 0
    seen_files: set[pathlib.Path] = set()

    app_src = root / "mobile/android/app/src"
    if not app_src.is_dir():
        return ["mobile/android/app/src: missing directory"], 0

    for manifest in sorted(app_src.rglob("AndroidManifest.xml")):
        rel = manifest.relative_to(root).as_posix()
        text = manifest.read_text(encoding="utf-8")
        is_main = manifest == app_src / "main/AndroidManifest.xml"
        errors.extend(check_manifest_backup(text, rel, require_explicit_false=is_main))
        seen_files.add(manifest)
        scanned += 1

    for gradle_rel in (
        "mobile/android/build.gradle.kts",
        "mobile/android/app/build.gradle.kts",
        "mobile/android/gradle/libs.versions.toml",
    ):
        gradle_path = root / gradle_rel
        if not gradle_path.is_file():
            continue
        errors.extend(check_no_encrypted_prefs(gradle_path.read_text(encoding="utf-8"), gradle_rel))
        seen_files.add(gradle_path)
        scanned += 1

    android_root = root / "mobile/android"
    for path in sorted(android_root.rglob("*")):
        if not path.is_file() or path.suffix not in TEXT_SUFFIXES:
            continue
        if any(part in ANDROID_SKIP_DIRS for part in path.relative_to(android_root).parts):
            continue
        rel = path.relative_to(root).as_posix()
        text = path.read_text(encoding="utf-8")
        errors.extend(check_no_personal_strings(text, rel))
        if path not in seen_files:
            scanned += 1
            seen_files.add(path)

    for source_set in PROD_SOURCE_SETS:
        ss_dir = app_src / source_set
        if not ss_dir.is_dir():
            continue
        for path in sorted(ss_dir.rglob("*")):
            if not path.is_file() or path.suffix not in TEXT_SUFFIXES:
                continue
            rel = path.relative_to(root).as_posix()
            text = path.read_text(encoding="utf-8")
            if path not in seen_files:
                scanned += 1
                seen_files.add(path)

            if path.suffix in CODE_SUFFIXES:
                errors.extend(check_no_encrypted_prefs(text, rel))
            if path.name == "AndroidManifest.xml":
                errors.extend(check_no_cleartext_traffic(text, rel))
                errors.extend(check_internal_components_not_exported(text, rel))
            if (
                path.name.startswith("network_security_config")
                and path.suffix == ".xml"
                and path.parent.name == "xml"
                and path.parent.parent.name == "res"
            ):
                errors.extend(check_network_security_config(text, rel))
            if path.name.endswith("Service.kt"):
                errors.extend(check_no_service_run_blocking(text, rel))
            if path.suffix == ".kt":
                errors.extend(check_no_plaintext_workmanager_data(text, rel))
            errors.extend(check_no_plaintext_pending_intent(text, rel))
            errors.extend(check_no_live_tokens(text, rel))

    # Check R8 full-mode ProGuard rules when present (required in real repo).
    proguard_path = android_root / "app/proguard-rules.pro"
    if proguard_path.is_file():
        errors.extend(
            check_proguard_r8_rules(
                proguard_path.read_text(encoding="utf-8"),
                proguard_path.relative_to(root).as_posix(),
            )
        )

    return errors, scanned


def _strip_proguard_comments(text: str) -> str:
    return "\n".join(re.sub(r"#.*$", "", line) for line in text.splitlines())


def check_proguard_r8_rules(text: str, rel: str) -> list[str]:
    """Verify R8 full-mode keep rules for Room/WorkManager and ClipUploadWorker."""
    errors: list[str] = []
    cleaned = _strip_proguard_comments(text)
    room_keep_re = re.compile(
        r"-keep\s+class\s+\*\s+extends\s+androidx\.room\.RoomDatabase\s*\{[^}]*<init>\s*\(\s*\)\s*;[^}]*\}",
        re.DOTALL,
    )
    if not room_keep_re.search(cleaned):
        errors.append(
            f"{rel}:1: missing `-keep class * extends androidx.room.RoomDatabase {{ <init>(); }}` "
            "(required under AGP 9 R8 full mode so WorkManager WorkDatabase_Impl does not crash on startup)"
        )
    worker_keep_re = re.compile(
        r"-keep\s+class\s+dev\.fairlycertain\.shelf\.data\.ClipUploadWorker\s*\{[^}]*<init>\s*\([^)]*\)[^}]*\}",
        re.DOTALL,
    )
    if not worker_keep_re.search(cleaned):
        errors.append(
            f"{rel}:1: missing `-keep class dev.fairlycertain.shelf.data.ClipUploadWorker` constructor rule"
        )
    return errors


def self_test() -> None:
    # 1. EncryptedSharedPreferences & security-crypto
    assert check_no_encrypted_prefs("val s = EncryptedSharedPreferences.create()", "a.kt") != []
    assert check_no_encrypted_prefs("// EncryptedSharedPreferences.create()", "a.kt") == []
    assert check_no_encrypted_prefs("/* EncryptedSharedPreferences */", "a.kt") == []
    assert check_no_encrypted_prefs("val ds = DataStoreFactory.create()", "a.kt") == []
    assert (
        check_no_encrypted_prefs(
            'implementation("androidx.security:security-crypto:1.1.0-alpha06")',
            "app/build.gradle.kts",
        )
        != []
    )
    assert (
        check_no_encrypted_prefs(
            'tink = { group = "com.google.crypto.tink", name = "tink-android" }',
            "gradle/libs.versions.toml",
        )
        == []
    )
    assert (
        check_no_encrypted_prefs(
            'sec = { group = "androidx.security", name = "security-crypto", version = "1.1.0" }',
            "gradle/libs.versions.toml",
        )
        != []
    )

    # 2. Structural manifest backup hygiene (single-line, multiline, omitted in main)
    assert (
        check_manifest_backup(
            '<manifest xmlns:android="http://schemas.android.com/apk/res/android">'
            '<application android:allowBackup="false" /></manifest>',
            "m.xml",
            require_explicit_false=True,
        )
        == []
    )
    assert (
        check_manifest_backup(
            '<manifest xmlns:android="http://schemas.android.com/apk/res/android">\n'
            "  <application\n"
            '      android:name=".App"\n'
            '      android:allowBackup="true" />\n'
            "</manifest>",
            "m.xml",
        )
        != []
    )
    assert (
        check_manifest_backup(
            '<manifest xmlns:android="http://schemas.android.com/apk/res/android">\n'
            '  <application android:name=".App" />\n'
            "</manifest>",
            "main/AndroidManifest.xml",
            require_explicit_false=True,
        )
        != []
    )

    # 3. Structural cleartext hygiene & network_security_config
    assert (
        check_no_cleartext_traffic(
            '<manifest xmlns:android="http://schemas.android.com/apk/res/android">'
            '<application android:usesCleartextTraffic="false" /></manifest>',
            "m.xml",
        )
        == []
    )
    assert (
        check_no_cleartext_traffic(
            '<manifest xmlns:android="http://schemas.android.com/apk/res/android">\n'
            "  <application\n"
            '      android:name=".App"\n'
            '      android:usesCleartextTraffic="true" />\n'
            "</manifest>",
            "m.xml",
        )
        != []
    )
    assert (
        check_network_security_config(
            '<network-security-config>'
            '<base-config cleartextTrafficPermitted="true" />'
            "</network-security-config>",
            "nsc.xml",
        )
        != []
    )
    assert (
        check_network_security_config(
            '<network-security-config>'
            '<base-config cleartextTrafficPermitted="false" />'
            '<domain-config cleartextTrafficPermitted="true">'
            "<domain>localhost</domain>"
            "<domain>example.com</domain>"
            "</domain-config>"
            "</network-security-config>",
            "nsc.xml",
        )
        != []
    )
    assert (
        check_network_security_config(
            '<network-security-config>'
            '<base-config cleartextTrafficPermitted="false" />'
            '<domain-config cleartextTrafficPermitted="true">'
            "<domain>localhost</domain>"
            "<domain>127.0.0.1</domain>"
            "<domain>::1</domain>"
            "<domain>10.0.2.2</domain>"
            "</domain-config>"
            "</network-security-config>",
            "nsc.xml",
        )
        == []
    )

    # 4. No runBlocking in *Service.kt
    assert check_no_service_run_blocking("scope.launch { work() }", "ShelfTileService.kt") == []
    assert check_no_service_run_blocking("/* runBlocking { } */", "ShelfTileService.kt") == []
    assert check_no_service_run_blocking("val x = runBlocking { work() }", "ShelfTileService.kt") != []

    # 5. Reference-only notifications & WorkManager Data (multiline + comment stripping)
    assert check_no_plaintext_pending_intent('const val EXTRA_ITEM_ID = "item_id"', "R.kt") == []
    assert check_no_plaintext_pending_intent('const val EXTRA_CLIP_TEXT = "clip_text"', "R.kt") != []
    assert (
        check_no_plaintext_pending_intent(
            "// Never put EXTRA_CLIP_TEXT in PendingIntent\n"
            "/* putExtra(KEY_TEXT, value) */\n"
            "intent.putExtra(EXTRA_ITEM_ID, id)\n",
            "S.kt",
        )
        == []
    )
    assert (
        check_no_plaintext_pending_intent(
            "val p = PendingIntent.getBroadcast(\n"
            "    ctx,\n"
            "    0,\n"
            "    Intent(ctx, R::class.java).putExtra(\n"
            "        KEY_TEXT,\n"
            "        clipText,\n"
            "    ),\n"
            "    0,\n"
            ")\n",
            "S.kt",
        )
        != []
    )
    assert (
        check_no_plaintext_workmanager_data(
            ".putString(KEY_FILE_PATH, file.absolutePath)", "ClipUploadWorker.kt"
        )
        == []
    )
    assert (
        check_no_plaintext_workmanager_data(
            "// Data.Builder().putString(KEY_TEXT, x)\n"
            "/* workDataOf(KEY_TEXT to clip) */\n",
            "ClipUploadWorker.kt",
        )
        == []
    )
    assert (
        check_no_plaintext_workmanager_data(
            "val d = workDataOf(\n    KEY_TEXT to clip,\n)\n",
            "ClipUploadWorker.kt",
        )
        != []
    )
    assert (
        check_no_plaintext_workmanager_data(
            "val d = Data.Builder()\n    .putString(\n        \"text\",\n        clip,\n    )\n    .build()\n",
            "ClipUploadWorker.kt",
        )
        != []
    )

    # 6. Internal components must set android:exported="false"; system-bound must require permission
    good_manifest = """<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android">
    <application android:allowBackup="false">
        <activity android:name=".ui.TileCaptureActivity" android:exported="false" />
        <activity android:name=".ui.QrScannerActivity" android:exported="false" />
        <activity android:name=".ui.SnapCameraActivity" android:exported="false" />
        <receiver android:name=".ui.ClipboardNotificationReceiver" android:exported="false" />
        <receiver android:name=".personal.ScreenshotConfirmReceiver" android:exported="false" />
        <service android:name=".personal.ShelfSyncService" android:exported="false" />
        <service
            android:name=".personal.ShelfClipboardImeService"
            android:exported="true"
            android:permission="android.permission.BIND_INPUT_METHOD" />
    </application>
</manifest>
"""
    assert check_internal_components_not_exported(good_manifest, "AndroidManifest.xml") == []
    for comp in (
        "TileCaptureActivity",
        "ClipboardNotificationReceiver",
        "ScreenshotConfirmReceiver",
        "ShelfSyncService",
    ):
        bad = good_manifest.replace(
            f'{comp}" android:exported="false"',
            f'{comp}" android:exported="true"',
        )
        assert check_internal_components_not_exported(bad, "AndroidManifest.xml") != [], comp
    bad_receiver_missing = good_manifest.replace(
        'ClipboardNotificationReceiver" android:exported="false"',
        'ClipboardNotificationReceiver"',
    )
    assert check_internal_components_not_exported(bad_receiver_missing, "AndroidManifest.xml") != []
    bad_ime = good_manifest.replace(
        'android:permission="android.permission.BIND_INPUT_METHOD"',
        "",
    )
    assert check_internal_components_not_exported(bad_ime, "AndroidManifest.xml") != []

    # 7. Real Tailscale tailnet hostnames / live secrets (synthetic fixtures only)
    assert check_no_personal_strings_or_secrets('val url = "https://shelf.example.ts.net"', "A.kt") == []
    assert check_no_personal_strings_or_secrets('val net = "host.tail12ab3.ts.net"', "A.kt") != []
    assert check_no_personal_strings_or_secrets('val tok = "shf_Ab12Cd34"', "A.kt") != []
    assert check_no_personal_strings_or_secrets('val tok = "shf_ab-cd_ef12"', "A.kt") != []
    assert check_no_personal_strings_or_secrets('val hint = "shf_..."', "A.kt") == []

    # 8. R8 full-mode ProGuard keep rules
    good_pg = (
        "-keep class dev.fairlycertain.shelf.data.ClipUploadWorker {\n"
        "    public <init>(android.content.Context, androidx.work.WorkerParameters);\n"
        "}\n"
        "-keep class * extends androidx.room.RoomDatabase {\n"
        "    <init>();\n"
        "}\n"
    )
    assert check_proguard_r8_rules(good_pg, "proguard-rules.pro") == []
    assert check_proguard_r8_rules("-keep class * extends androidx.room.RoomDatabase\n", "proguard-rules.pro") != []
    assert check_proguard_r8_rules("# -keep class * extends androidx.room.RoomDatabase { <init>(); }\n", "proguard-rules.pro") != []

    # End-to-end clean fixture via run_all()
    with tempfile.TemporaryDirectory() as tmp:
        tmp_root = pathlib.Path(tmp)
        main_dir = tmp_root / "mobile/android/app/src/main"
        data_dir = main_dir / "java/dev/fairlycertain/shelf/data"
        ui_dir = main_dir / "java/dev/fairlycertain/shelf/ui"
        xml_dir = main_dir / "res/xml"
        data_dir.mkdir(parents=True)
        ui_dir.mkdir(parents=True)
        xml_dir.mkdir(parents=True)
        (main_dir / "AndroidManifest.xml").write_text(good_manifest, encoding="utf-8")
        (xml_dir / "network_security_config.xml").write_text(
            '<network-security-config><base-config cleartextTrafficPermitted="false" /></network-security-config>',
            encoding="utf-8",
        )
        (data_dir / "ClipUploadWorker.kt").write_text(
            "fun enqueue() { Data.Builder().putString(KEY_FILE_PATH, p) }\n",
            encoding="utf-8",
        )
        (ui_dir / "ShelfTileService.kt").write_text(
            "class ShelfTileService { fun onClick() {} }\n",
            encoding="utf-8",
        )
        errs, scanned = run_all(tmp_root)
        assert errs == [], f"unexpected self-test errors: {errs}"
        assert scanned >= 4

        # Planted failure in debug manifest allowBackup="true"
        debug_dir = tmp_root / "mobile/android/app/src/debug"
        debug_dir.mkdir(parents=True)
        (debug_dir / "AndroidManifest.xml").write_text(
            '<manifest xmlns:android="http://schemas.android.com/apk/res/android">'
            '<application android:allowBackup="true" /></manifest>',
            encoding="utf-8",
        )
        errs, _ = run_all(tmp_root)
        assert len(errs) == 1 and "allowBackup" in errs[0], f"unexpected errors: {errs}"

        # Planted failure in release network_security_config.xml
        rel_xml_dir = tmp_root / "mobile/android/app/src/release/res/xml"
        rel_xml_dir.mkdir(parents=True)
        (rel_xml_dir / "network_security_config.xml").write_text(
            '<network-security-config><base-config cleartextTrafficPermitted="true" /></network-security-config>',
            encoding="utf-8",
        )
        errs, _ = run_all(tmp_root)
        assert any("base-config" in e for e in errs), f"expected base-config error: {errs}"

        # Fake test token is allowed in src/test/, but personal hostnames are caught.
        test_dir = tmp_root / "mobile/android/app/src/test/java/dev/fairlycertain/shelf"
        test_dir.mkdir(parents=True)
        foo_test = test_dir / "FooTest.kt"
        foo_test.write_text(
            'class FooTest { val uri = "https://shelf-host.example.ts.net:8445/#token=shf_abc123" }\n',
            encoding="utf-8",
        )
        errs, _ = run_all(tmp_root)
        assert not any("FooTest.kt" in e for e in errs), f"fake test token rejected: {errs}"

        foo_test.write_text(
            'class FooTest { val uri = "https://box.tail9f01a.ts.net:8445/#token=shf_abc123" }\n',
            encoding="utf-8",
        )
        errs, _ = run_all(tmp_root)
        assert any(
            "FooTest.kt" in e and "tailnet suffix" in e for e in errs
        ), f"expected tailnet hostname in FooTest.kt to be caught: {errs}"

        # Gradle config outside app/src is also scanned for real tailnet hostnames.
        gradle_kts = tmp_root / "mobile/android/app/build.gradle.kts"
        gradle_kts.write_text(
            'val host = "https://box.tail9f01a.ts.net:8445"\n',
            encoding="utf-8",
        )
        errs, _ = run_all(tmp_root)
        assert any(
            "build.gradle.kts" in e and "tailnet suffix" in e for e in errs
        ), f"expected tailnet hostname in build.gradle.kts to be caught: {errs}"

        # Missing RoomDatabase <init>() in proguard-rules.pro is caught by run_all().
        pg_file = tmp_root / "mobile/android/app/proguard-rules.pro"
        pg_file.write_text("-keep class * extends androidx.room.RoomDatabase\n", encoding="utf-8")
        errs, _ = run_all(tmp_root)
        assert any(
            "proguard-rules.pro" in e and "RoomDatabase" in e for e in errs
        ), f"expected missing RoomDatabase <init>() to be caught: {errs}"

    print("check-android-guards: self-test ok")


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        self_test()
        return 0
    errors, scanned = run_all(ROOT)
    if errors:
        for err in errors:
            print(f"check-android-guards: {err}", file=sys.stderr)
        return 1
    print(f"check-android-guards: ok ({scanned} files checked)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
