#!/usr/bin/env python3
"""Static architectural and performance guards enforced by `make check` and pre-commit.

Catches structural performance and privacy regressions before code ever compiles or ships:
1. `shelf-cli` never depends on `rune` or `shelf-desktop` (keeps CLI lean and zero GUI frameworks).
2. `schema.rs` never uses `WITHOUT ROWID` on tables holding erasable clip bytes (prevents SQLite
   B-tree leaf-rebalance privacy leaks on random BLAKE3 hashes).
3. `state.rs` and `ui.rs` never stuff filter tokens into `search_edit.text` (`FilterState` stays
   the single orthogonal source of truth).
4. Non-test `tokio::runtime::Builder` calls always set `.max_blocking_threads(...)` (prevents
   unbounded default 512-thread blocking pools).
5. `macos/context.rs` keeps a bounded `CARET_TOTAL_BUDGET` (<= 10 ms) so synchronous AX IPC never
   stalls panel open.
"""

from __future__ import annotations

import pathlib
import re
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent

FORBIDDEN_CLI_DEPS = {"rune", "shelf-desktop", "rune-highlights", "rune-gpu"}
FORBIDDEN_OCR_DEPS = {"shelf-sense", "oar-ocr", "ort", "tokenizers", "ndarray"}
ERASABLE_TABLES = (
    "inline_blobs",
    "items",
    "item_context",
    "item_ocr",
    "item_vectors",
    "clip_events",
)
SEARCH_TEXT_STUFF_RE = re.compile(
    r"search_edit\.text\s*\.\s*(?:push_str|push|insert_str)\s*\([^\n]*(?:after:|before:|is:|has:|from:|app:|site:|type:)"
)
BUILDER_RE = re.compile(r"tokio::runtime::Builder::new_(?:current|multi)_thread\s*\(")
CFG_TEST_RE = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")
CARET_BUDGET_RE = re.compile(r"const\s+CARET_TOTAL_BUDGET\s*:\s*Duration\s*=\s*Duration::from_millis\((\d+)\)")


def check_cli_no_gui_deps(cli_manifest_text: str) -> list[str]:
    data = tomllib.loads(cli_manifest_text)
    errors: list[str] = []
    for section in ("dependencies", "dev-dependencies", "build-dependencies"):
        table = data.get(section)
        if not isinstance(table, dict):
            continue
        for dep in sorted(FORBIDDEN_CLI_DEPS & set(table)):
            errors.append(
                f"crates/shelf-cli/Cargo.toml [{section}] must not depend on GUI crate {dep!r}"
            )
    return errors


def _iter_dep_tables(data: dict[str, object]) -> list[tuple[str, dict[str, object]]]:
    sections: list[tuple[str, dict[str, object]]] = []
    for section in ("dependencies", "dev-dependencies", "build-dependencies"):
        table = data.get(section)
        if isinstance(table, dict):
            sections.append((section, table))
    targets = data.get("target")
    if isinstance(targets, dict):
        for target_name, target_table in targets.items():
            if not isinstance(target_table, dict):
                continue
            for section in ("dependencies", "dev-dependencies", "build-dependencies"):
                table = target_table.get(section)
                if isinstance(table, dict):
                    sections.append((f"target.{target_name}.{section}", table))
    return sections


def check_no_ocr_deps(manifest_text: str, rel_path: str) -> list[str]:
    data = tomllib.loads(manifest_text)
    errors: list[str] = []
    for section, table in _iter_dep_tables(data):
        for dep in sorted(FORBIDDEN_OCR_DEPS & set(table)):
            errors.append(
                f"{rel_path} [{section}] must not depend on out-of-process OCR crate {dep!r}"
            )
    return errors


def check_no_without_rowid_on_erasable_tables(schema_text: str) -> list[str]:
    errors: list[str] = []
    for match in re.finditer(
        r"CREATE\s+TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?(\w+)\s*\([^;]*?\)\s*WITHOUT\s+ROWID",
        schema_text,
        re.IGNORECASE | re.DOTALL,
    ):
        table = match.group(1).lower()
        if table in ERASABLE_TABLES:
            errors.append(
                f"crates/shelf-store/src/schema.rs: table {table!r} must not use WITHOUT ROWID "
                "(B-tree index leaf rebalances leak erased clip bytes)"
            )
    return errors


def check_no_search_text_token_stuffing(text: str, rel_path: str) -> list[str]:
    errors: list[str] = []
    for lineno, line in enumerate(text.splitlines(), start=1):
        if SEARCH_TEXT_STUFF_RE.search(line):
            errors.append(
                f"{rel_path}:{lineno}: do not stuff filter tokens into search_edit.text; "
                "use FilterState / FilterEvent instead"
            )
    return errors


def check_bounded_tokio_builders(text: str, rel_path: str) -> list[str]:
    errors: list[str] = []
    lines = text.splitlines()
    in_test = False
    test_depth = 0
    brace_depth = 0
    pending_test = False
    for idx, line in enumerate(lines):
        stripped = line.strip()
        if not in_test and CFG_TEST_RE.search(stripped):
            pending_test = True
        opens = line.count("{")
        closes = line.count("}")
        if pending_test and opens > 0:
            in_test = True
            test_depth = brace_depth
            pending_test = False
        brace_depth += opens - closes
        if in_test and brace_depth <= test_depth:
            in_test = False
            continue
        if in_test or stripped.startswith("//"):
            continue
        if BUILDER_RE.search(line):
            window = "\n".join(lines[idx : idx + 10])
            if "max_blocking_threads(" not in window:
                errors.append(
                    f"{rel_path}:{idx + 1}: tokio::runtime::Builder must set "
                    ".max_blocking_threads(...) to avoid default 512-thread pool spikes"
                )
    return errors


def check_caret_budget(context_text: str) -> list[str]:
    match = CARET_BUDGET_RE.search(context_text)
    if not match:
        return [
            "crates/shelf-platform/src/macos/context.rs: missing CARET_TOTAL_BUDGET constant "
            "(bounded AX IPC deadline for panel open)"
        ]
    ms = int(match.group(1))
    if ms == 0 or ms > 10:
        return [
            f"crates/shelf-platform/src/macos/context.rs: CARET_TOTAL_BUDGET is {ms} ms "
            "(must be 1..=10 ms so AX IPC never stalls open)"
        ]
    return []


def run_all(root: pathlib.Path) -> tuple[list[str], int]:
    errors: list[str] = []
    scanned = 0

    cli_toml = root / "crates/shelf-cli/Cargo.toml"
    cli_toml_text = cli_toml.read_text(encoding="utf-8")
    errors.extend(check_cli_no_gui_deps(cli_toml_text))
    errors.extend(check_no_ocr_deps(cli_toml_text, "crates/shelf-cli/Cargo.toml"))
    scanned += 1

    desktop_toml = root / "crates/shelf-desktop/Cargo.toml"
    errors.extend(
        check_no_ocr_deps(desktop_toml.read_text(encoding="utf-8"), "crates/shelf-desktop/Cargo.toml")
    )
    scanned += 1

    schema_rs = root / "crates/shelf-store/src/schema.rs"
    errors.extend(check_no_without_rowid_on_erasable_tables(schema_rs.read_text(encoding="utf-8")))
    scanned += 1

    for rel in ("crates/shelf-desktop/src/state.rs", "crates/shelf-desktop/src/ui.rs"):
        path = root / rel
        errors.extend(check_no_search_text_token_stuffing(path.read_text(encoding="utf-8"), rel))
        scanned += 1

    context_rs = root / "crates/shelf-platform/src/macos/context.rs"
    errors.extend(check_caret_budget(context_rs.read_text(encoding="utf-8")))
    scanned += 1

    for rs in sorted((root / "crates").rglob("*.rs")):
        rel = rs.relative_to(root).as_posix()
        if "/tests/" in rel or rel.endswith("/tests.rs") or rel.endswith("_tests.rs"):
            continue
        errors.extend(check_bounded_tokio_builders(rs.read_text(encoding="utf-8"), rel))
        scanned += 1

    return errors, scanned


def self_test() -> None:
    assert check_cli_no_gui_deps('[dependencies]\nshelf-core = { path = "../shelf-core" }\n') == []
    assert check_cli_no_gui_deps('[dependencies]\nrune = "0.1"\n') != []
    assert (
        check_no_ocr_deps(
            '[dependencies]\nshelf-core = { path = "../shelf-core" }\n',
            "crates/shelf-desktop/Cargo.toml",
        )
        == []
    )
    for bad in ("shelf-sense", "oar-ocr", "ort", "tokenizers", "ndarray"):
        assert (
            check_no_ocr_deps(
                f'[dependencies]\n{bad} = "0.1"\n',
                "crates/shelf-desktop/Cargo.toml",
            )
            != []
        )
        assert (
            check_no_ocr_deps(
                f'[target.\'cfg(target_os = "linux")\'.dependencies]\n{bad} = "0.1"\n',
                "crates/shelf-desktop/Cargo.toml",
            )
            != []
        )
        assert (
            check_no_ocr_deps(
                f'[target.\'cfg(target_os = "macos")\'.dev-dependencies]\n{bad} = "0.1"\n',
                "crates/shelf-cli/Cargo.toml",
            )
            != []
        )

    assert (
        check_no_without_rowid_on_erasable_tables(
            "CREATE TABLE item_ocr (item_seq INTEGER PRIMARY KEY, ocr_text TEXT);"
        )
        == []
    )
    assert (
        check_no_without_rowid_on_erasable_tables(
            "CREATE TABLE item_ocr (item_seq INTEGER PRIMARY KEY, ocr_text TEXT) WITHOUT ROWID;"
        )
        != []
    )
    assert (
        check_no_without_rowid_on_erasable_tables(
            "CREATE TABLE item_vectors (item_seq INTEGER PRIMARY KEY, vec BLOB);"
        )
        == []
    )
    assert (
        check_no_without_rowid_on_erasable_tables(
            "CREATE TABLE item_vectors (item_seq INTEGER PRIMARY KEY, vec BLOB) WITHOUT ROWID;"
        )
        != []
    )

    assert (
        check_no_without_rowid_on_erasable_tables(
            "CREATE TABLE inline_blobs (hash BLOB PRIMARY KEY, data BLOB);"
        )
        == []
    )
    assert (
        check_no_without_rowid_on_erasable_tables(
            "CREATE TABLE inline_blobs (hash BLOB PRIMARY KEY, data BLOB) WITHOUT ROWID;"
        )
        != []
    )

    assert check_no_search_text_token_stuffing('self.filters.apply(FilterEvent::ResetAll);', "state.rs") == []
    assert (
        check_no_search_text_token_stuffing(
            'self.search_edit.text.push_str(" is:web");', "state.rs"
        )
        != []
    )

    assert (
        check_bounded_tokio_builders(
            "tokio::runtime::Builder::new_current_thread().max_blocking_threads(4).enable_all().build()",
            "sync_bridge.rs",
        )
        == []
    )
    assert (
        check_bounded_tokio_builders(
            "tokio::runtime::Builder::new_current_thread().enable_all().build()",
            "sync_bridge.rs",
        )
        != []
    )

    assert check_caret_budget("const CARET_TOTAL_BUDGET: Duration = Duration::from_millis(3);") == []
    assert check_caret_budget("const CARET_TOTAL_BUDGET: Duration = Duration::from_millis(50);") != []
    assert check_caret_budget("fn focused_caret_bounds() {}") != []
    print("check-perf-guards: self-test ok")


def main() -> int:
    if "--self-test" in sys.argv[1:]:
        self_test()
        return 0
    errors, scanned = run_all(ROOT)
    if errors:
        for err in errors:
            print(f"check-perf-guards: {err}", file=sys.stderr)
        return 1
    print(f"check-perf-guards: ok ({scanned} files checked)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
