#!/usr/bin/env python3
"""Checks what real browsers say about the page something was copied from, and what Shelf makes of it.

Starts the private headless GNOME of `qa-linux-smoke.py`, opens each browser there with an empty
profile on a page served by this script, and copies with real key presses. Nothing reaches the
internet, the desktop in use, or anyone's own browser profile.

    python3 scripts/qa-linux-browsers.py --desktop-bin target/debug/shelf-desktop \
        --cli-bin target/debug/shelf --chrome /usr/bin/google-chrome --firefox ~/firefox/firefox
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Iterator
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

SPEC = importlib.util.spec_from_file_location("smoke", Path(__file__).with_name("qa-linux-smoke.py"))
assert SPEC and SPEC.loader
smoke = importlib.util.module_from_spec(SPEC)
sys.modules["smoke"] = smoke
SPEC.loader.exec_module(smoke)

KEY_CTRL, KEY_A, KEY_C = 29, 30, 46
HOST = "docs.shelf-qa.example"
# Every visit reads differently, because copying the same words again is not a new clip.
# The words to find again are far enough down that a page opened at the top does not show them.
HTML = """<!doctype html><title>loading</title><body style="margin:0">
<p id=words>Fish &amp; chips, well-known since 1860. Order VISIT</p><div style="height:9000px"></div>
<p>The last paragraph is about vinegar</p>
<script>
addEventListener("load", () => document.title = "ready");
addEventListener("focus", () => document.title = "ready focused");
addEventListener("scroll", () => fetch("/scrolled?" + Math.round(scrollY)));
</script>"""


class Site(BaseHTTPRequestHandler):
    heard: list[str] = []

    def do_GET(self) -> None:
        self.heard.append(self.path)
        self.send_response(200)
        self.send_header("content-type", "text/html; charset=utf-8")
        self.end_headers()
        self.wfile.write(HTML.replace("VISIT", str(len(self.heard))).encode())

    def log_message(self, *_: Any) -> None:
        pass


def chord(gnome: Any, *keys: int) -> None:
    for down, order in ((True, keys), (False, reversed(keys))):
        for key in order:
            gnome._call(
                gnome._session,
                "org.gnome.Mutter.RemoteDesktop.Session",
                "NotifyKeyboardKeycode",
                gnome._glib.Variant("(ub)", (key, down)),
            )
            time.sleep(0.03)


@contextmanager
def browser(gnome: Any, command: list[str], env: dict[str, str]) -> Iterator[None]:
    before = len(Site.heard)
    with (gnome.tmp / "browser.log").open("ab") as log:
        app = subprocess.Popen(command, env=gnome.env | env, stdout=log, stderr=log)
    try:
        if not smoke.wait_until(lambda: len(Site.heard) > before, 40):
            raise RuntimeError(f"{command[0]} opened no page: {(gnome.tmp / 'browser.log').read_text()[-3000:]}")
        time.sleep(4)
        yield
    finally:
        app.terminate()
        try:
            app.wait(8)
        except subprocess.TimeoutExpired:
            app.kill()


def copied(gnome: Any) -> dict[str, Any]:
    """Selects everything on the page and copies it, then says what was offered and stored."""
    before = len(gnome.clips())
    chord(gnome, KEY_CTRL, KEY_A)
    time.sleep(0.3)
    chord(gnome, KEY_CTRL, KEY_C)
    time.sleep(1.5)
    clip = gnome.clips()[0] if len(gnome.clips()) > before else None
    about = gnome.cli("get", clip["id"], "--meta", "--json") if clip else {}
    return {
        "offered": gnome.offered(),
        "stored": clip is not None,
        "kind": about.get("kind"),
        "app": about.get("source_app"),
        "site": about.get("site"),
        "source_url": about.get("source_url"),
    }


def chrome(binary: str, profile: Path, url: str, *more: str) -> list[str]:
    return [
        binary,
        f"--user-data-dir={profile}",
        # Every name leads back here, so the page loads and nothing gets out.
        "--host-resolver-rules=MAP * 127.0.0.1",
        "--no-first-run",
        "--no-default-browser-check",
        "--password-store=basic",
        "--disable-gpu",
        "--disable-background-networking",
        "--disable-component-update",
        "--start-maximized",
        *more,
        url,
    ]


def firefox(binary: str, profile: Path, url: str, *more: str) -> list[str]:
    profile.mkdir()
    prefs = {
        "network.dns.localDomains": HOST,
        "network.proxy.type": 0,
        "browser.aboutwelcome.enabled": False,
        "browser.shell.checkDefaultBrowser": False,
        "datareporting.policy.dataSubmissionEnabled": False,
        "termsofuse.bypassNotification": True,
        "app.update.enabled": False,
        "app.normandy.enabled": False,
        "browser.safebrowsing.malware.enabled": False,
        "browser.safebrowsing.phishing.enabled": False,
        "network.connectivity-service.enabled": False,
        "network.captive-portal-service.enabled": False,
    }
    lines = [f'user_pref("{name}", {json.dumps(value)});' for name, value in prefs.items()]
    (profile / "user.js").write_text("\n".join(lines))
    return [binary, "--no-remote", "--profile", str(profile), *more, url]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--desktop-bin", required=True, type=Path)
    parser.add_argument("--cli-bin", required=True, type=Path)
    parser.add_argument("--chrome")
    parser.add_argument("--firefox")
    args = parser.parse_args()

    server = ThreadingHTTPServer(("127.0.0.1", 0), Site)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    origin = f"http://{HOST}:{server.server_port}"
    page = f"{origin}/guide/fish?token=hunter2"
    private_page = f"{origin}/secret-place"
    wayland, x11 = {"MOZ_ENABLE_WAYLAND": "1"}, {"MOZ_ENABLE_WAYLAND": "0"}
    results: dict[str, Any] = {}
    checks: dict[str, bool] = {}
    with (
        tempfile.TemporaryDirectory(prefix="shelf-browsers-", ignore_cleanup_errors=True) as name,
        smoke.private_gnome(args.desktop_bin, args.cli_bin) as gnome,
    ):
        profiles = Path(name)
        runs: list[tuple[str, list[str], dict[str, str]]] = []
        if args.chrome:
            for label, more in {
                "chrome_wayland": ["--ozone-platform=wayland"],
                "chrome_x11": ["--ozone-platform=x11"],
                "chrome_incognito": ["--ozone-platform=wayland", "--incognito"],
            }.items():
                url = private_page if "--incognito" in more else page
                runs.append((label, chrome(args.chrome, profiles / label, url, *more), {}))
        if args.firefox:
            for label, more, env in (
                ("firefox_wayland", [], wayland),
                ("firefox_x11", [], x11),
                ("firefox_private", ["--private-window"], wayland),
            ):
                url = private_page if more else page
                runs.append((label, firefox(args.firefox, profiles / label, url, *more), env))
        for label, command, env in runs:
            with browser(gnome, command, env):
                got = results[label] = copied(gnome)
            if label.endswith(("incognito", "private")):
                checks[label] = not got["stored"] and not gnome.stores("secret-place")
            else:
                expected = page if label.startswith("chrome") else origin
                checks[label] = (
                    got["kind"] == "text"
                    and got["source_url"] == expected
                    and got["site"] == f"{HOST}:{server.server_port}"
                )
        found = gnome.cli("search", f"site:{HOST}", "--json")["items"]
        checks["found_by_site"] = len(found) == sum(got["stored"] for got in results.values())

        # The way back: does the browser scroll to the words Shelf would send it to?
        if args.chrome:
            link = f"{page}#:~:text=The%20last%20paragraph%20is%20about%20vinegar"
            with browser(gnome, chrome(args.chrome, profiles / "back", link), {}):
                scrolls = [int(p.split("?")[1]) for p in Site.heard if p.startswith("/scrolled?")]
            results["scrolled_to"] = max(scrolls, default=0)
            checks["the_way_back_scrolls_to_the_words"] = max(scrolls, default=0) > 7000
        log = (gnome.tmp / "shelf.log").read_text(errors="replace")
        checks["no_address_in_the_log"] = "hunter2" not in log and HOST not in log
    print(json.dumps({"passed": all(checks.values()), "checks": checks, "results": results}, indent=2))
    return 0 if all(checks.values()) else 1


if __name__ == "__main__":
    sys.exit(main())
