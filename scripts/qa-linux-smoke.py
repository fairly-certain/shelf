#!/usr/bin/env python3
"""Automated Linux smoke QA for Shelf (`shelf-desktop` Rune headless scenes + `shelf` CLI/MCP).

Run directly on a Linux machine (or inside a Somewhere Boat sandbox):
    python3 scripts/qa-linux-smoke.py \
        --desktop-bin target/debug/shelf-desktop \
        --cli-bin target/debug/shelf \
        --out /tmp/shelf-linux-qa
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

SCENES: tuple[tuple[str, str, str], ...] = (
    ("default", "dark", "shelf-default-dark.png"),
    ("default", "light", "shelf-default-light.png"),
    ("files", "dark", "shelf-files-dark.png"),
    ("preview", "dark", "shelf-preview-dark.png"),
    ("preview-image", "dark", "shelf-preview-image-dark.png"),
    ("settings", "dark", "shelf-settings-dark.png"),
    ("empty", "dark", "shelf-empty-dark.png"),
)

PNG_MAGIC = b"\x89PNG\r\n\x1a\n"


def run_scene(desktop_bin: Path, out_dir: Path, scene: str, theme: str, filename: str) -> dict[str, Any]:
    out_png = out_dir / filename
    cmd = [
        str(desktop_bin),
        "--snap",
        str(out_png),
        "--scene",
        scene,
        "--theme",
        theme,
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=60, check=False)
    exists = out_png.is_file()
    size = out_png.stat().st_size if exists else 0
    valid_png = exists and out_png.read_bytes()[:8] == PNG_MAGIC
    a11y_warn = "RUNE_A11Y_WARN" in (proc.stderr + proc.stdout)
    passed = proc.returncode == 0 and valid_png and size > 1_000 and not a11y_warn
    return {
        "scene": scene,
        "theme": theme,
        "file": str(out_png),
        "rc": proc.returncode,
        "bytes": size,
        "valid_png": valid_png,
        "a11y_warn": a11y_warn,
        "passed": passed,
        "stderr_tail": proc.stderr.strip().splitlines()[-4:] if proc.stderr.strip() else [],
    }


def run_cli_and_mcp_smoke(cli_bin: Path) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="shelf-linux-qa-") as tmp:
        data_dir = Path(tmp) / "data"
        base = [str(cli_bin), "--data-dir", str(data_dir), "--fake-platform", "--agent", "linux-qa"]

        # 1. Put a Rust snippet and copy to fake clipboard.
        put = subprocess.run(
            [*base, "put", "--copy", "--save", "--title", "Linux QA Snippet", "--json"],
            input="pub fn linux_ok() -> bool { true }\n",
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        put_ok = put.returncode == 0
        put_json = json.loads(put.stdout) if put_ok and put.stdout.strip() else {}
        put_item = put_json.get("item") if isinstance(put_json.get("item"), dict) else put_json
        put_kind = put_item.get("kind") if isinstance(put_item, dict) else None

        # 2. Search FTS5 for the inserted clip.
        search = subprocess.run(
            [*base, "search", "linux_ok", "--json"],
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        search_ok = search.returncode == 0
        search_json = json.loads(search.stdout) if search_ok and search.stdout.strip() else {}
        found_count = len(search_json.get("items") or [])

        # 3. Run stdio MCP initialize + tools/list + shelf_status.
        mcp_requests = "\n".join(
            [
                json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
                json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "tools/call",
                        "params": {"name": "shelf_status", "arguments": {}},
                    }
                ),
            ]
        ) + "\n"
        mcp = subprocess.run(
            [*base, "mcp", "serve"],
            input=mcp_requests,
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        mcp_lines = [line for line in mcp.stdout.splitlines() if line.strip()]
        mcp_responses = [json.loads(line) for line in mcp_lines] if mcp.returncode == 0 else []
        tool_count = 0
        if len(mcp_responses) >= 2:
            tool_count = len(((mcp_responses[1].get("result") or {}).get("tools")) or [])

        # 4. Run 1-tick headless watch smoke test.
        watch = subprocess.run(
            [*base, "watch", "--interval-ms", "20", "--max-ticks", "2"],
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )

        # 5. Live X11/Wayland clipboard round-trip (uses an isolated ephemeral Xvfb when headless
        #    so we never touch a developer's desktop clipboard).
        live_clip: dict[str, Any] = {"skipped": True, "reason": "no display server or xvfb-run"}
        has_x11 = bool(os.environ.get("DISPLAY")) and shutil.which("xclip") is not None
        has_wayland = (
            bool(os.environ.get("WAYLAND_DISPLAY"))
            and shutil.which("wl-copy") is not None
            and shutil.which("wl-paste") is not None
        )
        can_xvfb = shutil.which("xvfb-run") is not None and shutil.which("xclip") is not None
        if can_xvfb:
            live_dir = Path(tmp) / "live-clip-xvfb"
            marker = "shelf-linux-xvfb-roundtrip-ok"
            script = (
                f"printf %s {marker!r} | {str(cli_bin)!r} --data-dir {str(live_dir)!r} "
                f"--agent linux-xvfb put --copy >/dev/null && "
                f"OUT=$(xclip -selection clipboard -o -t text/plain) && "
                f"test \"$OUT\" = {marker!r} && "
                f"printf %s 'external-x11-clip' | xclip -selection clipboard -i -t text/plain && "
                f"{str(cli_bin)!r} --data-dir {str(live_dir)!r} --agent linux-xvfb capture >/dev/null && "
                f"{str(cli_bin)!r} --data-dir {str(live_dir)!r} --agent linux-xvfb latest --json"
            )
            xvfb = subprocess.run(
                ["xvfb-run", "-a", "bash", "-c", script],
                capture_output=True,
                text=True,
                timeout=20,
                check=False,
            )
            captured_ok = False
            if xvfb.returncode == 0 and xvfb.stdout.strip():
                latest = json.loads(xvfb.stdout)
                captured_ok = latest.get("preview_text") == "external-x11-clip"
            live_clip = {
                "skipped": False,
                "backend": "xvfb+xclip",
                "rc": xvfb.returncode,
                "captured_external": captured_ok,
                "passed": xvfb.returncode == 0 and captured_ok,
            }
        elif has_x11 or has_wayland:
            live_dir = Path(tmp) / "live-clip"
            live_base = [str(cli_bin), "--data-dir", str(live_dir), "--agent", "linux-live"]
            p_status = subprocess.run(
                [*live_base, "status"],
                capture_output=True,
                text=True,
                timeout=15,
                check=False,
            )
            live_clip = {
                "skipped": False,
                "backend": "wayland" if has_wayland else "x11",
                "status_rc": p_status.returncode,
                "passed": p_status.returncode == 0,
            }

        passed = (
            put_ok
            and put_kind == "code"
            and search_ok
            and found_count == 1
            and mcp.returncode == 0
            and tool_count == 9
            and watch.returncode == 0
            and (live_clip.get("skipped") or live_clip.get("passed"))
        )
        return {
            "passed": passed,
            "put_kind": put_kind,
            "search_hits": found_count,
            "mcp_tools": tool_count,
            "watch_rc": watch.returncode,
            "live_clipboard": live_clip,
        }


def main() -> int:
    parser = argparse.ArgumentParser(description="Shelf Linux headless UI + CLI/MCP smoke QA.")
    parser.add_argument("--desktop-bin", required=True, type=Path)
    parser.add_argument("--cli-bin", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path)
    args = parser.parse_args()

    args.out.mkdir(parents=True, exist_ok=True)
    scene_results = [
        run_scene(args.desktop_bin, args.out, scene, theme, filename)
        for scene, theme, filename in SCENES
    ]
    cli_result = run_cli_and_mcp_smoke(args.cli_bin)

    all_passed = all(r["passed"] for r in scene_results) and bool(cli_result["passed"])
    summary = {
        "passed": all_passed,
        "scenes_passed": sum(1 for r in scene_results if r["passed"]),
        "scenes_total": len(scene_results),
        "scenes": scene_results,
        "cli_mcp": cli_result,
    }
    summary_path = args.out / "summary.json"
    summary_path.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(summary, indent=2))
    return 0 if all_passed else 1


if __name__ == "__main__":
    sys.exit(main())
