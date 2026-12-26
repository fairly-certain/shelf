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
6. `mirror.rs` never references `hard_link` in non-test code (catches `std::fs::hard_link`,
   `fs::hard_link`, and aliased `use std::fs::hard_link as ...;`, keeping `latest.*` on
   independent inodes).
7. `handful.rs` `render_handful_plain_text` never reads `.preview` or binds `preview` from
   `HandfulPlainSummary` (prevents erased or out-of-window member previews from leaking into
   SQLite/FTS5).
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
CARET_BUDGET_RE = re.compile(
    r"const\s+CARET_TOTAL_BUDGET\s*:\s*Duration\s*=\s*Duration::from_millis\((\d+)\)"
)
HARD_LINK_IDENT_RE = re.compile(r"\bhard_link\b")
RENDER_HANDFUL_FN_RE = re.compile(r"\bfn\s+render_handful_plain_text\b")
PREVIEW_IDENT_RE = re.compile(r"\bpreview\b")


def _is_ident_char(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def _match_raw_string_prefix(text: str, pos: int) -> tuple[int, int] | None:
    """If a raw string (`r`, `br`, `cr`) starts at `pos`, return `(quote_idx, hash_count)`."""
    n = len(text)
    if pos > 0 and _is_ident_char(text[pos - 1]):
        return None
    if text[pos] == "r":
        j = pos + 1
    elif text[pos : pos + 2] in ("br", "cr"):
        j = pos + 2
    else:
        return None
    hashes = 0
    while j < n and text[j] == "#":
        hashes += 1
        j += 1
    if j < n and text[j] == '"':
        return (j, hashes)
    return None


def _match_char_literal_end(text: str, pos: int) -> int | None:
    """If a Rust char literal starts at `pos` (opening `'`), return index after closing `'`."""
    n = len(text)
    if pos >= n or text[pos] != "'":
        return None
    j = pos + 1
    if j >= n:
        return None
    if text[j] == "\\":
        j += 1
        if j >= n:
            return None
        esc = text[j]
        if esc == "x":
            j += 3
        elif esc == "u" and j + 1 < n and text[j + 1] == "{":
            close = text.find("}", j + 2)
            if close == -1:
                return None
            j = close + 1
        else:
            j += 1
    else:
        # Avoid matching lifetime tokens like `'a` or `'static`.
        if text[j] == "\n":
            return None
        j += 1
    if j < n and text[j] == "'":
        return j + 1
    return None


def strip_rust_comments_and_strings(text: str) -> str:
    """Blank out Rust comments, string literals, and char literals while preserving newlines."""
    out: list[str] = []
    i = 0
    n = len(text)

    while i < n:
        ch = text[i]
        nxt = text[i + 1] if i + 1 < n else ""

        # Line comment: // ...
        if ch == "/" and nxt == "/":
            out.append("  ")
            i += 2
            while i < n and text[i] != "\n":
                out.append(" ")
                i += 1
            continue

        # Nested block comment: /* ... */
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

        # Raw string: r"...", r#"..."#, br#"..."#, cr#"..."#
        raw_match = _match_raw_string_prefix(text, i)
        if raw_match is not None:
            quote_idx, hashes = raw_match
            closing = '"' + ("#" * hashes)
            end_start = text.find(closing, quote_idx + 1)
            end = n if end_start == -1 else end_start + len(closing)
            for k in range(i, end):
                out.append("\n" if text[k] == "\n" else " ")
            i = end
            continue

        # Byte / C string prefix: b"...", c"..."
        if (
            ch in ("b", "c")
            and nxt == '"'
            and (i == 0 or not _is_ident_char(text[i - 1]))
        ):
            out.append("  ")
            i += 2
            while i < n:
                c = text[i]
                if c == "\\" and i + 1 < n:
                    out.append("\n" if c == "\n" else " ")
                    out.append("\n" if text[i + 1] == "\n" else " ")
                    i += 2
                elif c == '"':
                    out.append(" ")
                    i += 1
                    break
                else:
                    out.append("\n" if c == "\n" else " ")
                    i += 1
            continue

        # Normal string literal: "..."
        if ch == '"':
            out.append(" ")
            i += 1
            while i < n:
                c = text[i]
                if c == "\\" and i + 1 < n:
                    out.append("\n" if c == "\n" else " ")
                    out.append("\n" if text[i + 1] == "\n" else " ")
                    i += 2
                elif c == '"':
                    out.append(" ")
                    i += 1
                    break
                else:
                    out.append("\n" if c == "\n" else " ")
                    i += 1
            continue

        # Byte char literal: b'...'
        if ch == "b" and nxt == "'" and (i == 0 or not _is_ident_char(text[i - 1])):
            char_end = _match_char_literal_end(text, i + 1)
            if char_end is not None:
                out.append(" " * (char_end - i))
                i = char_end
                continue

        # Char literal: '...' (does not swallow lifetimes like `'a`)
        if ch == "'":
            char_end = _match_char_literal_end(text, i)
            if char_end is not None:
                out.append(" " * (char_end - i))
                i = char_end
                continue

        out.append(ch)
        i += 1

    return "".join(out)


def mask_cfg_test_items(code: str) -> str:
    """Blank out items annotated with `#[cfg(test)]` on comment/string-stripped Rust code.

    Handles both braced items (`mod tests { ... }`, `fn t() { ... }`) and semicolon-terminated
    items (`use foo::bar;`, `const X: i32 = 1;`, `mod tests;`) so a `#[cfg(test)]` attribute on a
    `use` statement never hides subsequent production code. Preserves all newlines.
    """
    n = len(code)
    out = list(code)
    cfg_positions = {m.start(): m.end() for m in CFG_TEST_RE.finditer(code)}

    brace_depth = 0
    paren_depth = 0
    bracket_depth = 0
    pending_test = False
    in_test = False
    test_depth = 0
    i = 0

    while i < n:
        ch = code[i]

        if not in_test and not pending_test and i in cfg_positions:
            pending_test = True
            end = cfg_positions[i]
            for k in range(i, end):
                if out[k] != "\n":
                    out[k] = " "
            i = end
            continue

        if ch == "(":
            paren_depth += 1
        elif ch == ")" and paren_depth > 0:
            paren_depth -= 1
        elif ch == "[":
            bracket_depth += 1
        elif ch == "]" and bracket_depth > 0:
            bracket_depth -= 1
        elif ch == "{":
            if pending_test and paren_depth == 0 and bracket_depth == 0:
                in_test = True
                test_depth = brace_depth
                pending_test = False
            brace_depth += 1
        elif ch == "}":
            if brace_depth > 0:
                brace_depth -= 1
            if in_test:
                if ch != "\n":
                    out[i] = " "
                if brace_depth == test_depth:
                    in_test = False
                i += 1
                continue
        elif ch == ";" and pending_test and paren_depth == 0 and bracket_depth == 0:
            out[i] = " "
            pending_test = False
            i += 1
            continue

        if (in_test or pending_test) and ch != "\n":
            out[i] = " "
        i += 1

    return "".join(out)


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
    non_test = mask_cfg_test_items(strip_rust_comments_and_strings(text))
    lines = non_test.splitlines()
    for idx, line in enumerate(lines):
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


def check_mirror_no_hard_link(
    mirror_text: str, rel_path: str = "crates/shelf-store/src/mirror.rs"
) -> list[str]:
    errors: list[str] = []
    non_test = mask_cfg_test_items(strip_rust_comments_and_strings(mirror_text))
    for idx, line in enumerate(non_test.splitlines()):
        if HARD_LINK_IDENT_RE.search(line):
            errors.append(
                f"{rel_path}:{idx + 1}: mirror.rs must not reference hard_link "
                "(no calls or aliased imports); use an independent inode copy "
                "(ioctl_ficlone / io::copy) so CAS blobs stay isolated"
            )
    return errors


def check_handful_no_preview_leak(
    handful_text: str, rel_path: str = "crates/shelf-protocol/src/handful.rs"
) -> list[str]:
    stripped = strip_rust_comments_and_strings(handful_text)
    fn_match = RENDER_HANDFUL_FN_RE.search(stripped)
    if fn_match is None:
        return [f"{rel_path}: missing render_handful_plain_text function"]

    open_brace = stripped.find("{", fn_match.end())
    if open_brace == -1:
        return [f"{rel_path}: render_handful_plain_text is missing a function body"]

    depth = 0
    close_brace = len(stripped)
    for idx in range(open_brace, len(stripped)):
        if stripped[idx] == "{":
            depth += 1
        elif stripped[idx] == "}":
            depth -= 1
            if depth == 0:
                close_brace = idx
                break

    body = stripped[open_brace + 1 : close_brace]
    errors: list[str] = []
    for match in PREVIEW_IDENT_RE.finditer(body):
        lineno = stripped.count("\n", 0, open_brace + 1 + match.start()) + 1
        errors.append(
            f"{rel_path}:{lineno}: render_handful_plain_text must not read or destructure "
            "preview (prevents erased/out-of-window member content from leaking into SQLite/FTS5)"
        )
    return errors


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

    state_ui_files: list[pathlib.Path] = []
    state_dir = root / "crates/shelf-desktop/src/state"
    if state_dir.is_dir():
        state_ui_files.extend(sorted(state_dir.rglob("*.rs")))
    elif (root / "crates/shelf-desktop/src/state.rs").is_file():
        state_ui_files.append(root / "crates/shelf-desktop/src/state.rs")
    ui_dir = root / "crates/shelf-desktop/src/ui"
    if ui_dir.is_dir():
        state_ui_files.extend(sorted(ui_dir.rglob("*.rs")))
    ui_rs = root / "crates/shelf-desktop/src/ui.rs"
    if ui_rs.is_file():
        state_ui_files.append(ui_rs)
    if not state_ui_files:
        errors.append("crates/shelf-desktop/src/state(.rs|/): missing state/ui source files")
    for path in state_ui_files:
        rel = path.relative_to(root).as_posix()
        errors.extend(check_no_search_text_token_stuffing(path.read_text(encoding="utf-8"), rel))
        scanned += 1

    context_rs = root / "crates/shelf-platform/src/macos/context.rs"
    errors.extend(check_caret_budget(context_rs.read_text(encoding="utf-8")))
    scanned += 1

    mirror_rs = root / "crates/shelf-store/src/mirror.rs"
    errors.extend(check_mirror_no_hard_link(mirror_rs.read_text(encoding="utf-8")))
    scanned += 1

    handful_rs = root / "crates/shelf-protocol/src/handful.rs"
    errors.extend(check_handful_no_preview_leak(handful_rs.read_text(encoding="utf-8")))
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

    assert (
        check_no_search_text_token_stuffing("self.filters.apply(FilterEvent::ResetAll);", "state.rs")
        == []
    )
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
    assert (
        check_bounded_tokio_builders(
            "#[cfg(test)]\nuse std::io;\n"
            "fn prod() { tokio::runtime::Builder::new_current_thread().enable_all().build(); }\n",
            "sync_bridge.rs",
        )
        != []
    )

    assert check_caret_budget("const CARET_TOTAL_BUDGET: Duration = Duration::from_millis(3);") == []
    assert check_caret_budget("const CARET_TOTAL_BUDGET: Duration = Duration::from_millis(50);") != []
    assert check_caret_budget("fn focused_caret_bounds() {}") != []

    # mirror.rs hard_link checks (comments, nested block comments, aliases, pending_test reset)
    assert (
        check_mirror_no_hard_link(
            "// never call hard_link(src, dst)\n"
            "/* outer /* inner */ still comment hard_link(src, dst) */\n"
            'let msg = "hard_link";\n'
            "fn copy() { std::io::copy(&mut s, &mut d); }\n"
        )
        == []
    )
    assert check_mirror_no_hard_link("fn copy() { std::fs::hard_link(src, dst); }\n") != []
    assert check_mirror_no_hard_link("use std::fs::hard_link as hl;\n") != []
    assert (
        check_mirror_no_hard_link(
            "#[cfg(test)]\nuse std::fs::hard_link;\n"
            "fn bad() { std::fs::hard_link(a, b); }\n"
        )
        != []
    )
    assert (
        check_mirror_no_hard_link(
            "fn ok() {}\n#[cfg(test)]\nmod tests { fn t() { std::fs::hard_link(a, b); } }\n"
        )
        == []
    )

    # handful.rs preview checks (raw strings, char literals, literal ".preview", destructuring)
    assert (
        check_handful_no_preview_leak(
            "/// Never includes member .preview\n"
            "pub fn render_handful_plain_text(m: &[Summary]) -> String {\n"
            '    let note = ".preview";\n'
            '    let raw = r#"}"#;\n'
            "    format!(\"{} {} {} {}\", m[0].kind, m[0].short_id, note, raw)\n"
            "}\n"
        )
        == []
    )
    assert (
        check_handful_no_preview_leak(
            "pub fn render_handful_plain_text(m: &[Summary]) -> String {\n"
            '    let _brace = r#"}"#;\n'
            "    format!(\"{}\", m[0].preview)\n"
            "}\n"
        )
        != []
    )
    assert (
        check_handful_no_preview_leak(
            "pub fn render_handful_plain_text(m: &[HandfulPlainSummary<'_>]) -> String {\n"
            "    let HandfulPlainSummary { preview, short_id, .. } = m[0];\n"
            "    format!(\"{} {}\", short_id, preview)\n"
            "}\n"
        )
        != []
    )
    assert (
        check_handful_no_preview_leak(
            "pub fn render_handful_plain_text(m: &[Summary]) -> String {\n"
            "    let _c = '}';\n"
            "    format!(\"{}\", m[0].preview)\n"
            "}\n"
        )
        != []
    )
    assert check_handful_no_preview_leak("pub fn other() {}\n") != []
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
