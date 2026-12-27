#!/usr/bin/env python3
"""Static public-repository hygiene checks for Shelf.

Walks all tracked/working text files in the repository (skipping build artifacts and binary
formats) and enforces generic leak-prevention patterns without embedding private identifiers in
public source:

  1. No real Tailscale tailnet suffixes (`*.tail<hex>.ts.net`; use `*.example.ts.net`).
  2. No Apple signing identities embedding developer emails or 10-char Team IDs.
  3. No real local `/Users/<name>/` or `/home/<name>/` paths outside safe placeholder names.
  4. No full-length live Shelf bearer tokens (`shf_<24+ Base64URL chars>`).
  5. Optional local-only private denylist loaded from `$SHELF_PRIVATE_DENYLIST` or
     `~/.config/shelf/hygiene-denylist.txt` (never checked into this repository).

Run with `--self-test` to verify planted violations are caught and clean fixtures pass.
"""

from __future__ import annotations

import os
import pathlib
import re
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent

SKIP_DIRS = frozenset(
    {
        ".git",
        "target",
        "__pycache__",
        ".gradle",
        ".kotlin",
        "build",
        ".claude",
        "node_modules",
    }
)

SKIP_REL_DIRS = frozenset(
    {
        "mobile/ios/vendor",
        "mobile/ios/Shelf.xcodeproj",
        "mobile/android/app/vendor",
        "mobile/android/app/src/main/jniLibs",
    }
)

SKIP_FILES = frozenset(
    {
        "Cargo.lock",
    }
)

BINARY_SUFFIXES = frozenset(
    {
        ".png",
        ".jpg",
        ".jpeg",
        ".webp",
        ".gif",
        ".ico",
        ".icns",
        ".pdf",
        ".jar",
        ".aar",
        ".apk",
        ".aab",
        ".so",
        ".a",
        ".dylib",
        ".dll",
        ".exe",
        ".zst",
        ".gz",
        ".zip",
        ".sqlite",
        ".db",
        ".onnx",
        ".bin",
        ".pyc",
        ".class",
        ".ttf",
        ".otf",
        ".woff",
        ".woff2",
    }
)

SELF_EXCLUDED_FILES = frozenset(
    {
        "scripts/check-public-hygiene.py",
        "scripts/check-android-guards.py",
    }
)

TAILNET_HOST_RE = re.compile(r"\.tail[0-9a-f]{4,}\.ts\.net\b", re.IGNORECASE)
APPLE_SIGN_ID_RE = re.compile(
    r"(?:Apple Development|Developer ID Application):[^\"\n]*\([A-Z0-9]{10}\)"
)
HOME_PATH_RE = re.compile(r"(?<![A-Za-z0-9_])/(?:Users|home)/([A-Za-z0-9._-]+)(?=/|\b)")
LIVE_LONG_TOKEN_RE = re.compile(r"\bshf_[A-Za-z0-9_-]{24,}\b")

SAFE_HOME_USERS = frozenset(
    {
        "alex",
        "alice",
        "ana",
        "bob",
        "carol",
        "ci",
        "dev",
        "example",
        "guest",
        "me",
        "name",
        "person",
        "runner",
        "shelf",
        "someone",
        "test",
        "ubuntu",
        "user",
        "username",
        "vscode",
        "you",
    }
)


def load_private_denylist(override_path: pathlib.Path | None = None) -> list[str]:
    """Load optional developer-local denylist terms (one literal per line, `#` comments)."""
    path = override_path
    if path is None:
        env = os.environ.get("SHELF_PRIVATE_DENYLIST", "").strip()
        if env:
            path = pathlib.Path(env).expanduser()
        else:
            default = pathlib.Path.home() / ".config/shelf/hygiene-denylist.txt"
            if default.is_file():
                path = default
    if path is None or not path.is_file():
        return []
    terms: list[str] = []
    for raw in path.read_text(encoding="utf-8", errors="ignore").splitlines():
        line = raw.strip()
        if line and not line.startswith("#"):
            terms.append(line)
    return terms


def _is_binary_bytes(raw: bytes) -> bool:
    return b"\x00" in raw[:8192]


def check_text(
    text: str,
    rel_path: str,
    private_terms: list[str] | None = None,
) -> list[str]:
    errors: list[str] = []
    lower_terms = [(t, t.lower()) for t in (private_terms or ())]

    for lineno, line in enumerate(text.splitlines(), start=1):
        host = TAILNET_HOST_RE.search(line)
        if host:
            errors.append(
                f"{rel_path}:{lineno}: private Tailscale tailnet suffix {host.group(0)!r} "
                "(use *.example.ts.net)"
            )

        sign = APPLE_SIGN_ID_RE.search(line)
        if sign:
            errors.append(
                f"{rel_path}:{lineno}: hardcoded Apple signing identity {sign.group(0)[:24]}..."
            )

        for home_match in HOME_PATH_RE.finditer(line):
            user = home_match.group(1)
            if user.lower() not in SAFE_HOME_USERS:
                errors.append(
                    f"{rel_path}:{lineno}: real local home path {home_match.group(0)!r} "
                    "(use a placeholder like /Users/alice or /home/user)"
                )

        tok = LIVE_LONG_TOKEN_RE.search(line)
        if tok:
            errors.append(
                f"{rel_path}:{lineno}: possible live Shelf token {tok.group(0)[:14]}..."
            )

        if lower_terms:
            lower_line = line.lower()
            for orig, needle in lower_terms:
                if needle in lower_line:
                    errors.append(
                        f"{rel_path}:{lineno}: matched local private denylist term "
                        f"({len(orig)} chars)"
                    )
    return errors


def _iter_repo_files(root: pathlib.Path) -> list[pathlib.Path]:
    files: list[pathlib.Path] = []
    for dirpath, dirnames, filenames in os.walk(root):
        base = pathlib.Path(dirpath)
        rel_dir = base.relative_to(root).as_posix()
        kept_dirs: list[str] = []
        for d in sorted(dirnames):
            if d in SKIP_DIRS:
                continue
            child_rel = d if rel_dir == "." else f"{rel_dir}/{d}"
            if child_rel in SKIP_REL_DIRS:
                continue
            kept_dirs.append(d)
        dirnames[:] = kept_dirs
        for name in sorted(filenames):
            if name in SKIP_FILES:
                continue
            path = base / name
            if path.is_symlink() or path.suffix.lower() in BINARY_SUFFIXES:
                continue
            files.append(path)
    return files


def run_all(
    root: pathlib.Path,
    private_terms: list[str] | None = None,
) -> tuple[list[str], int]:
    errors: list[str] = []
    scanned = 0
    terms = load_private_denylist() if private_terms is None else private_terms

    for path in _iter_repo_files(root):
        rel = path.relative_to(root).as_posix()
        if rel in SELF_EXCLUDED_FILES:
            continue
        raw = path.read_bytes()
        if _is_binary_bytes(raw):
            continue
        try:
            text = raw.decode("utf-8")
        except UnicodeDecodeError:
            continue
        errors.extend(check_text(text, rel, terms))
        scanned += 1

    return errors, scanned


def self_test() -> None:
    clean = (
        'url = "https://shelf-host.example.ts.net:8445"\n'
        'path = "/Users/alice/Documents/note.txt"\n'
        'linux = "/home/user/.local/bin/shelf"\n'
        'test_tok = "shf_abc123XYZ"\n'
    )
    assert check_text(clean, "README.md") == [], f"false positive: {check_text(clean, 'README.md')}"

    assert check_text('u = "https://box.tail12ab3.ts.net:8445"', "a.kt") != []
    assert (
        check_text('s = "Apple Development: dev@example.org (AB12CD34EF)"', "a.sh") != []
    )
    assert check_text('p = "/Users/jdoe/Development/shelf"', "a.rs") != []
    assert check_text('p = "/home/jdoe-work/shelf"', "a.rs") != []
    assert (
        check_text('t = "shf_0123456789abcdef0123456789abcdef"', "a.rs") != []
    )

    with tempfile.TemporaryDirectory() as tmp:
        tmp_root = pathlib.Path(tmp)
        (tmp_root / "crates/demo").mkdir(parents=True)
        (tmp_root / "mobile/android/app").mkdir(parents=True)
        (tmp_root / ".githooks").mkdir(parents=True)
        (tmp_root / "crates/demo/lib.rs").write_text(clean, encoding="utf-8")
        (tmp_root / "mobile/android/app/build.gradle.kts").write_text(
            'val host = "https://shelf.example.ts.net"\n', encoding="utf-8"
        )
        (tmp_root / "Cargo.toml").write_text('[workspace]\n', encoding="utf-8")
        (tmp_root / "crates/demo/shot.png").write_bytes(b"\x89PNG\r\n\x1a\n.tail12ab3.ts.net\x00")
        # Generated gitignored mobile vendor directories and .a archives are skipped,
        # while committed files under mobile/ remain scanned.
        (tmp_root / "mobile/ios/vendor/ShelfMobileFFI").mkdir(parents=True)
        (tmp_root / "mobile/ios/vendor/ShelfMobileFFI/gen.swift").write_text(
            'let host = "https://ignored.tail12ab3.ts.net"\n', encoding="utf-8"
        )
        (tmp_root / "mobile/ios/Shelf.xcodeproj").mkdir(parents=True)
        (tmp_root / "mobile/ios/Shelf.xcodeproj/project.pbxproj").write_text(
            'host = "https://ignored.tail12ab3.ts.net"\n', encoding="utf-8"
        )
        (tmp_root / "mobile/android/app/vendor/uniffi").mkdir(parents=True)
        (tmp_root / "mobile/android/app/vendor/uniffi/gen.kt").write_text(
            'val host = "https://ignored.tail12ab3.ts.net"\n', encoding="utf-8"
        )
        (tmp_root / "mobile/android/app/src/main/jniLibs/arm64-v8a").mkdir(parents=True)
        (tmp_root / "mobile/android/app/src/main/jniLibs/arm64-v8a/lib.so").write_bytes(
            b"\x7fELF.tail12ab3.ts.net"
        )
        (tmp_root / "crates/demo/libdemo.a").write_bytes(b"!<arch>\n.tail12ab3.ts.net")

        errs, scanned = run_all(tmp_root, private_terms=[])
        assert errs == [], f"unexpected errors: {errs}"
        assert scanned == 3, f"expected 3 scanned files, got {scanned}"

        # Planted tailnet leak inside mobile Gradle config is caught.
        (tmp_root / "mobile/android/app/build.gradle.kts").write_text(
            'val host = "https://box.tail9f01a.ts.net"\n', encoding="utf-8"
        )
        errs, _ = run_all(tmp_root, private_terms=[])
        assert any("build.gradle.kts" in e and "tailnet suffix" in e for e in errs), errs

        # Optional external private denylist catches exact custom identifiers.
        denylist = tmp_root / "private-deny.txt"
        denylist.write_text("# local only\nsynthetic-secret-handle\n", encoding="utf-8")
        loaded = load_private_denylist(denylist)
        assert loaded == ["synthetic-secret-handle"]
        assert check_text('val x = "SYNTHETIC-SECRET-HANDLE"', "x.rs", loaded) != []

    print("check-public-hygiene: self-test ok")


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        self_test()
        return 0
    errors, scanned = run_all(ROOT)
    if errors:
        for err in errors:
            print(f"check-public-hygiene: {err}", file=sys.stderr)
        return 1
    print(f"check-public-hygiene: ok ({scanned} files checked)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
