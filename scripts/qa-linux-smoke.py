#!/usr/bin/env python3
"""Automated Linux smoke QA for Shelf (`shelf-desktop` Rune headless scenes + `shelf` CLI/MCP).

Where GNOME Shell is installed it also starts a private headless one, with its own buses, runtime
folder, home and Shelf data, and checks what only a real Mutter can show: that a hidden Shelf hears
copies made in native Wayland apps, and that pressing its shortcuts opens and closes it properly
(`qa_shortcut.py`). It never touches the desktop you are using.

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
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import zlib
from collections.abc import Callable, Iterator
from contextlib import ExitStack, contextmanager
from pathlib import Path
from typing import Any

import qa_shortcut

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

        # 1. Put a Rust snippet via --stdin and copy to fake clipboard.
        put = subprocess.run(
            [*base, "put", "--stdin", "--copy", "--save", "--title", "Linux QA Snippet", "--json"],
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
        put_id = put_item.get("id") if isinstance(put_item, dict) else None

        # 2. Find and fetch the inserted clip via the Wave 2 surface.
        search = subprocess.run(
            [*base, "find", "linux_ok", "--json"],
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        search_ok = search.returncode == 0
        search_json = json.loads(search.stdout) if search_ok and search.stdout.strip() else {}
        found_count = len(search_json.get("items") or [])
        get_ok = False
        if put_id:
            got = subprocess.run(
                [*base, "get", str(put_id), "--json"],
                capture_output=True,
                text=True,
                timeout=15,
                check=False,
            )
            get_ok = got.returncode == 0 and "linux_ok" in got.stdout

        # 3. Run stdio MCP initialize + tools/list + shelf_find (5-tool Wave 2 surface).
        mcp_requests = "\n".join(
            [
                json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
                json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "tools/call",
                        "params": {"name": "shelf_find", "arguments": {"query": "linux_ok"}},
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
        tool_names: list[str] = []
        if len(mcp_responses) >= 2:
            tools = ((mcp_responses[1].get("result") or {}).get("tools")) or []
            tool_names = [t.get("name") for t in tools if isinstance(t, dict)]
        expected_tools = ["shelf_find", "shelf_get", "shelf_put", "shelf_wait", "shelf_copy"]
        tool_count = len(tool_names)
        mcp_find_result = mcp_responses[2].get("result") or {} if len(mcp_responses) >= 3 else {}
        mcp_find_ok = (
            len(mcp_responses) >= 3
            and mcp_find_result.get("isError") is False
            and (mcp_find_result.get("structuredContent") or {}).get("count") == 1
        )

        # 4. Run 1-tick headless watch smoke test.
        watch = subprocess.run(
            [*base, "watch", "--interval-ms", "25", "--max-ticks", "2"],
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
                f"--agent linux-xvfb put --stdin --copy >/dev/null && "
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
            and get_ok
            and mcp.returncode == 0
            and tool_names == expected_tools
            and mcp_find_ok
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


BUS_CONFIG = """<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={path}</listen>
  <servicedir>{services}</servicedir>
  <servicedir>{installed}</servicedir>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/><allow own="*"/>
  </policy>
</busconfig>
"""
KEY_ESCAPE, KEY_ENTER, KEY_C = 1, 28, 46
SECRET = "qa-secret-never-stored"
COPY_APP_FLAG = "--gnome-copy-app"
X11_APP_FLAG = "--gnome-x11-app"


def wait_until(ready: Callable[[], Any], seconds: float = 6.0) -> Any:
    """Returns the first truthy `ready()`, or its last value once time is up."""
    deadline = time.monotonic() + seconds
    while not (value := ready()) and time.monotonic() < deadline:
        time.sleep(0.05)
    return value


def run_copy_app(spec: str) -> None:
    """A native Wayland GTK app that offers `spec` (`[[mime, file], ...]`) when a key is pressed."""
    import gi

    gi.require_version("Gdk", "4.0")
    gi.require_version("Gtk", "4.0")
    from gi.repository import Gdk, GLib, Gtk

    formats = [(mime, Path(file).read_bytes()) for mime, file in json.loads(spec)]

    def activate(app: Any) -> None:
        window = Gtk.ApplicationWindow(application=app, default_width=400, default_height=300)

        def copy(*_: Any) -> None:
            providers = [
                Gdk.ContentProvider.new_for_bytes(mime, GLib.Bytes.new(data))
                for mime, data in formats
            ]
            window.get_clipboard().set_content(Gdk.ContentProvider.new_union(providers))
            print("copied", flush=True)

        keys = Gtk.EventControllerKey()
        keys.connect("key-pressed", copy)
        window.add_controller(keys)
        window.connect(
            "notify::is-active",
            lambda w, _: print("focused" if w.is_active() else "blurred", flush=True),
        )
        window.present()

    app = Gtk.Application()
    app.connect("activate", activate)
    app.run([])


def run_x11_app(spec: str) -> None:
    """An X11 app that copies `text` at once, and again after `again` seconds. It hands it over as
    slowly or selectively as `spec` says: `delay` seconds late, and with `only_gnome` to nobody but
    GNOME itself. Anyone may have the `html`."""
    from Xlib import X, display
    from Xlib.protocol import event

    options = json.loads(spec)
    server = display.Display()
    window = server.screen().root.create_window(0, 0, 1, 1, 0, server.screen().root_depth)
    clipboard, targets = server.intern_atom("CLIPBOARD"), server.intern_atom("TARGETS")
    offered = ["text/plain;charset=utf-8", "UTF8_STRING", *options.get("markers", [])]
    html = server.intern_atom("text/html")
    offered = [server.intern_atom(name) for name in offered] + [html] * ("html" in options)
    # GNOME's own windows share every bit outside this mask with the one holding the last copy.
    mask = server.display.info.resource_id_mask
    gnome = server.get_selection_owner(clipboard).id | mask
    window.set_selection_owner(clipboard, X.CurrentTime)
    server.flush()
    print("copied", flush=True)

    waiting: list[tuple[float, Any]] = []
    again = time.monotonic() + options.get("again", float("inf"))
    while True:
        if time.monotonic() >= again:
            again = float("inf")
            window.set_selection_owner(clipboard, X.CurrentTime)
            server.flush()
        while server.pending_events():
            if (request := server.next_event()).type == X.SelectionRequest:
                late = 0 if request.target == targets else options.get("delay", 0)
                waiting.append((time.monotonic() + late, request))
        for due, request in [w for w in waiting if w[0] <= time.monotonic()]:
            waiting.remove((due, request))
            answer = request.property
            if request.target == targets:
                request.requestor.change_property(answer, server.intern_atom("ATOM"), 32, offered)
            elif request.target == html:
                request.requestor.change_property(answer, html, 8, options["html"].encode())
            elif options.get("only_gnome") and request.requestor.id | mask != gnome:
                answer = X.NONE
            else:
                body = options["text"].encode()
                request.requestor.change_property(answer, request.target, 8, body)
            request.requestor.send_event(
                event.SelectionNotify(
                    time=request.time,
                    requestor=request.requestor,
                    selection=request.selection,
                    target=request.target,
                    property=answer,
                )
            )
            server.flush()
        time.sleep(0.002)


class Gnome:
    """A private headless GNOME Shell with a virtual keyboard, and Shelf running hidden in it."""

    def __init__(self, tmp: Path, env: dict[str, str], desktop_bin: Path, cli_bin: Path) -> None:
        from gi.repository import Gio, GLib

        self.tmp, self.env = tmp, env
        self.desktop_bin, self.cli_bin = desktop_bin.resolve(), cli_bin.resolve()
        self.data_dir = Path(env.get("SHELF_DATA_DIR", f"{env['XDG_DATA_HOME']}/shelf"))
        self._glib = GLib
        self._bus = Gio.DBusConnection.new_for_address_sync(
            env["DBUS_SESSION_BUS_ADDRESS"],
            Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
            | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION,
            None,
            None,
        )
        root = "/org/gnome/Mutter/RemoteDesktop"
        self._session = self._call(root, "org.gnome.Mutter.RemoteDesktop", "CreateSession")[0]
        self._call(self._session, "org.gnome.Mutter.RemoteDesktop.Session", "Start")
        # GNOME starts in its overview, which keeps the keyboard until Escape.
        self.press(KEY_ESCAPE)
        time.sleep(1)

    def _call(self, path: str, interface: str, method: str, args: Any = None) -> Any:
        return self._bus.call_sync(
            "org.gnome.Mutter.RemoteDesktop", path, interface, method, args, None, 0, 5000, None
        ).unpack()

    def press(self, key: int) -> None:
        for down in (True, False):
            self._call(
                self._session,
                "org.gnome.Mutter.RemoteDesktop.Session",
                "NotifyKeyboardKeycode",
                self._glib.Variant("(ub)", (key, down)),
            )

    def cli(self, *args: str) -> Any:
        out = subprocess.run(
            [self.cli_bin, *args],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=20,
            check=False,
        )
        # 3 is "nothing found", which is still an answer.
        if out.returncode not in (0, 3):
            raise RuntimeError(f"shelf {args[0]}: {out.stderr.strip()}")
        return json.loads(out.stdout) if "--json" in args else None

    def clips(self) -> list[dict[str, Any]]:
        return self.cli("list", "--json")["items"]

    def new_clip(self, before: int) -> dict[str, Any] | None:
        """The newest clip once there are more than `before`."""
        clips = wait_until(lambda: c if len(c := self.clips()) > before else None)
        return clips[0] if clips else None

    def offered(self) -> list[str]:
        return self.paste("--list-types").decode().splitlines()

    def paste(self, *args: str) -> bytes:
        """What a native Wayland app would get from the clipboard."""
        return subprocess.run(
            ["wl-paste", "--no-newline", *args], env=self.env, capture_output=True, timeout=20, check=False
        ).stdout

    def stores(self, text: str) -> bool:
        """Whether `text` is anywhere in Shelf's data."""
        return any(text.encode() in f.read_bytes() for f in self.data_dir.rglob("*") if f.is_file())

    @contextmanager
    def x11_app(self, **options: Any) -> Iterator[None]:
        """Copies in an app that answers as `options` say, then closes it."""
        app = subprocess.Popen(
            [sys.executable, __file__, X11_APP_FLAG, json.dumps(options)],
            env=self.env,
            stdout=subprocess.PIPE,
        )
        try:
            if not app.stdout or app.stdout.readline() != b"copied\n":
                raise RuntimeError("the X11 app did not copy")
            yield
        finally:
            app.terminate()
            app.wait(5)

    @contextmanager
    def copy_app(self, **formats: tuple[str, bytes]) -> Iterator[list[str]]:
        """Copies `formats` in a native app, yields its log, then closes it."""
        with self.focused_app(**formats) as copy:
            copy()
            time.sleep(0.5)
            events: list[str] = []
            yield events
            events += (self.tmp / "copy-app.log").read_text().split()
        time.sleep(0.5)

    @contextmanager
    def focused_app(self, **formats: tuple[str, bytes]) -> Iterator[Callable[[], None]]:
        """Opens a native app and yields a call that makes it copy `formats`, then closes it."""
        spec = []
        for name, (mime, data) in formats.items():
            (self.tmp / name).write_bytes(data)
            spec.append([mime, str(self.tmp / name)])
        log = self.tmp / "copy-app.log"
        with log.open("w") as out:
            app = subprocess.Popen(
                [sys.executable, __file__, COPY_APP_FLAG, json.dumps(spec)],
                env=self.env | {"GTK_A11Y": "none"},
                stdout=out,
                stderr=subprocess.STDOUT,
            )
        try:
            if not wait_until(lambda: "focused" in log.read_text()):
                raise RuntimeError(f"copy app never got focus: {log.read_text()}")

            def copy() -> None:
                self.press(KEY_C)
                if not wait_until(lambda: "copied" in log.read_text()):
                    raise RuntimeError(f"copy app did not copy: {log.read_text()}")

            yield copy
        finally:
            app.terminate()
            app.wait(5)

    def end_clipboard_holder(self) -> None:
        """Ends the process that keeps what `shelf copy` wrote. Only the one of this private GNOME."""
        ours = f"SHELF_DATA_DIR={self.data_dir}".encode()
        for process in Path("/proc").glob("[0-9]*"):
            try:
                holds = b"--hold-clipboard" in (process / "cmdline").read_bytes().split(b"\0")
                if holds and ours in (process / "environ").read_bytes().split(b"\0"):
                    os.kill(int(process.name), signal.SIGKILL)
            except OSError:
                pass  # Someone else's, or gone already.

    def start_shelf(self, *args: str) -> subprocess.Popen[bytes]:
        with (self.tmp / "shelf.log").open("ab") as log:
            return subprocess.Popen(
                [self.desktop_bin, *args], env=self.env, stdout=log, stderr=log
            )


def end_everything_in(run_dir: Path) -> None:
    """Ends what the private session's bus started. Those are not our children."""
    mine = f"XDG_RUNTIME_DIR={run_dir}".encode()
    for entry in Path("/proc").iterdir():
        try:
            if entry.name.isdigit() and mine in (entry / "environ").read_bytes().split(b"\0"):
                os.kill(int(entry.name), signal.SIGKILL)
        except OSError:
            continue


@contextmanager
def private_gnome(
    desktop_bin: Path,
    cli_bin: Path,
    *monitors: str,
    prepare: Callable[[Path, dict[str, str], Path, Path], None] | None = None,
) -> Iterator[Gnome]:
    """With `prepare`, the caller sets the machine up first and starts Shelf itself."""
    with tempfile.TemporaryDirectory(prefix="shelf-gnome-", ignore_cleanup_errors=True) as name:
        tmp = Path(name)
        for folder in ("run", "home", "config/glib-2.0/settings", "data", "cache"):
            (tmp / folder).mkdir(parents=True, mode=0o700)
        (tmp / "config/glib-2.0/settings/keyfile").write_text(
            "[org/gnome/shell]\nwelcome-dialog-last-shown-version='999'\n"
        )
        # Of the real session's services only GNOME's notifications are let in.
        (tmp / "services").mkdir()
        notifications = Path("/usr/share/dbus-1/services/org.gnome.Shell.Notifications.service")
        shutil.copy(notifications, tmp / "services")
        (tmp / "bus.conf").write_text(
            BUS_CONFIG.format(
                path=tmp / "run/bus",
                services=tmp / "services",
                installed=tmp / "data/dbus-1/services",
            )
        )
        (tmp / "data/dbus-1/services").mkdir(parents=True)
        keep = ("PATH", "LANG", "USER", "LOGNAME", "LD_LIBRARY_PATH")
        env = {k: v for k, v in os.environ.items() if k in keep} | {
            "HOME": str(tmp / "home"),
            "XDG_RUNTIME_DIR": str(tmp / "run"),
            "XDG_CONFIG_HOME": str(tmp / "config"),
            "XDG_DATA_HOME": str(tmp / "data"),
            "XDG_CACHE_HOME": str(tmp / "cache"),
            "XDG_CURRENT_DESKTOP": "GNOME",
            "XDG_SESSION_TYPE": "wayland",
            "GSETTINGS_BACKEND": "keyfile",
            "SHELF_DATA_DIR": str(tmp / "shelf"),
            # One private bus stands in for both, so nothing reaches logind, GDM or the real session.
            "DBUS_SESSION_BUS_ADDRESS": f"unix:path={tmp}/run/bus",
            "DBUS_SYSTEM_BUS_ADDRESS": f"unix:path={tmp}/run/bus",
        }
        if prepare:
            prepare(tmp, env, desktop_bin, cli_bin)
        log = tmp / "gnome-shell.log"
        started: list[subprocess.Popen[bytes]] = []
        try:
            with (tmp / "bus.log").open("wb") as out:
                started.append(
                    subprocess.Popen(
                        ["dbus-daemon", "--nofork", "--config-file", str(tmp / "bus.conf")],
                        env=env,
                        stdout=out,
                        stderr=out,
                    )
                )
            wait_until((tmp / "run/bus").exists)
            with log.open("wb") as out:
                started.append(
                    subprocess.Popen(
                        ["gnome-shell", "--headless", "--wayland"]
                        + ["--wayland-display=shelf-qa"]
                        + [f"--virtual-monitor={size}" for size in monitors or ("1600x900",)],
                        env=env,
                        stdout=out,
                        stderr=out,
                    )
                )
            if not wait_until(lambda: "GNOME Shell started" in log.read_text(errors="replace"), 30):
                raise RuntimeError(f"GNOME Shell did not start: {log.read_text()[-2000:]}")
            display = re.search(r"public X11 display (:\d+)", log.read_text(errors="replace"))
            if not display:
                raise RuntimeError("GNOME Shell started without Xwayland")
            env["WAYLAND_DISPLAY"] = "shelf-qa"
            env["DISPLAY"] = display[1]
            env["XAUTHORITY"] = str(next((tmp / "run").glob(".mutter-Xwaylandauth.*")))
            gnome = Gnome(tmp, env, desktop_bin, cli_bin)
            gnome.shell = started[-1]
            if not prepare:
                started.append(gnome.start_shelf("--hidden"))
                if not wait_until((tmp / "shelf/shelf.sock").exists, 20):
                    raise RuntimeError(f"Shelf did not start: {(tmp / 'shelf.log').read_text()}")
                time.sleep(1.5)
            yield gnome
        finally:
            for process in reversed(started):
                process.terminate()
                try:
                    process.wait(5)
                except subprocess.TimeoutExpired:
                    process.kill()
            end_everything_in(tmp / "run")


def noise_png(side: int) -> bytes:
    """A picture that does not compress, so it crosses X11 in many pieces."""

    def chunk(kind: bytes, body: bytes) -> bytes:
        crc = zlib.crc32(kind + body).to_bytes(4, "big")
        return len(body).to_bytes(4, "big") + kind + body + crc

    size = side.to_bytes(4, "big")
    rows = b"".join(b"\0" + os.urandom(side * 3) for _ in range(side))
    header = size + size + bytes((8, 2, 0, 0, 0))
    data = chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(rows, 0)) + chunk(b"IEND", b"")
    return PNG_MAGIC + data


def run_gnome_checks(desktop_bin: Path, cli_bin: Path) -> dict[str, Any]:
    if shutil.which("gnome-shell") is None:
        return {"skipped": True, "reason": "gnome-shell is not installed", "passed": True}
    checks: dict[str, bool] = {}
    text = "text/plain;charset=utf-8"
    with private_gnome(desktop_bin, cli_bin) as gnome:
        quiet = {"stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL, "env": gnome.env}
        subprocess.run(["wl-copy", "from a wayland app"], check=True, timeout=20, **quiet)
        clip = gnome.new_clip(0)
        checks["hears_wayland_copy_while_hidden"] = (
            clip is not None and clip["preview_text"] == "from a wayland app"
        )

        before = len(gnome.clips())
        subprocess.run(
            ["xclip", "-selection", "clipboard"], input=b"from an x11 app", timeout=20, **quiet
        )
        clip = gnome.new_clip(before)
        checks["hears_x11_copy_while_hidden"] = (
            clip is not None and clip["preview_text"] == "from an x11 app"
        )

        before = len(gnome.clips())
        rich = {"html": ("text/html", b"<b>rich</b>"), "text": (text, b"rich")}
        with gnome.copy_app(**rich) as events:
            clip = gnome.new_clip(before)
        checks["never_takes_focus_to_read"] = events.count("blurred") == 0
        checks["closing_the_app_adds_no_second_clip"] = len(gnome.clips()) == before + 1

        if clip:
            gnome.cli("copy", clip["id"])
        checks["cli_copy_offers_every_format"] = (
            {"text/html", text} <= set(gnome.offered())
            and gnome.paste("--type", "text/html") == b"<b>rich</b>"
        )
        checks["own_copies_are_not_recorded"] = len(gnome.clips()) == before + 1

        before = len(gnome.clips())
        hint = ("x-kde-passwordManagerHint", b"secret")
        with gnome.copy_app(text=(text, SECRET.encode()), hint=hint):
            pass
        checks["passwords_are_never_stored"] = len(gnome.clips()) == before and not gnome.stores(
            SECRET
        )

        # Shelf is still waiting for a slow app when a password is copied and its app closed. All
        # that is left to read is GNOME's copy of the password, which has no marker.
        password_app = gnome.focused_app(text=(text, b"qa-hidden-by-a-read"), hint=hint)
        with ExitStack() as slow_app:
            with password_app as copy_password:
                slow_app.enter_context(gnome.x11_app(text="from a slow app", delay=1.2))
                time.sleep(0.2)
                copy_password()
                time.sleep(0.1)
            time.sleep(3)
        checks["a_password_copied_during_a_read_is_never_stored"] = (
            gnome.paste() == b"qa-hidden-by-a-read" and not gnome.stores("qa-hidden-by-a-read")
        )

        with gnome.x11_app(text="qa-unreadable", only_gnome=True, markers=[hint[0]]):
            time.sleep(0.5)
        time.sleep(1.5)
        checks["a_password_shelf_could_not_read_is_never_stored"] = (
            gnome.paste() == b"qa-unreadable" and not gnome.stores("qa-unreadable")
        )

        partly = {"text": "qa-partly", "only_gnome": True, "html": "<b>x</b>"}
        with gnome.x11_app(**partly, markers=[hint[0]]):
            time.sleep(0.5)
        time.sleep(1.5)
        checks["a_password_shelf_could_read_only_part_of_is_never_stored"] = (
            gnome.paste() == b"qa-partly" and not gnome.stores("qa-partly")
        )

        # GNOME gives its answer to the first copy when the app closes during the second.
        with gnome.x11_app(text="from another slow app", delay=1.2):
            time.sleep(0.2)
            with gnome.x11_app(text="qa-twice", again=0.05, markers=[hint[0]]):
                time.sleep(0.052)
            time.sleep(3)
        checks["a_password_copied_twice_in_a_row_is_never_stored"] = not gnome.stores("qa-twice")

        with gnome.x11_app(text="from a third slow app", delay=1.5):
            time.sleep(0.2)
            with gnome.x11_app(text="qa-before-a-note", markers=[hint[0]]):
                time.sleep(0.2)
                with gnome.x11_app(text="a note after a password"):
                    kept = wait_until(lambda: gnome.stores("a note after a password"))
        checks["a_copy_during_the_same_read_as_a_password_is_kept"] = kept and not gnome.stores(
            "qa-before-a-note"
        )

        with gnome.x11_app(text="qa-asked-later", markers=[hint[0]]):
            time.sleep(0.5)
        time.sleep(0.5)
        gnome.cli("latest", "--live", "--json")
        checks["a_command_run_later_does_not_store_a_password"] = (
            gnome.paste() == b"qa-asked-later" and not gnome.stores("qa-asked-later")
        )

        # Too large for X11 to pass in one piece.
        before = len(gnome.clips())
        with gnome.copy_app(picture=("image/png", noise_png(800)), hint=hint):
            pass
        time.sleep(1)
        checks["a_marked_picture_is_never_stored"] = (
            gnome.offered() == ["image/png"] and len(gnome.clips()) == before
        )

        # One format and nothing else, which is also how GNOME keeps a closed app's copy.
        with gnome.copy_app(text=(text, b"the next ordinary copy")):
            kept = wait_until(lambda: gnome.stores("the next ordinary copy"))
        checks["the_copy_after_a_password_is_kept"] = kept

        before = len(gnome.clips())
        files = b"file:///tmp/a%20b\r\nfile:///tmp/c\r\nfile:///tmp/d\r\n"
        with gnome.copy_app(files=("text/uri-list", files)):
            clip = gnome.new_clip(before)
        if clip:
            gnome.cli("copy", clip["id"])
        checks["three_files_in_three_files_out"] = (
            gnome.paste("--type", "text/uri-list") == files
            and gnome.paste("--type", "x-special/gnome-copied-files")
            == b"copy\nfile:///tmp/a%20b\nfile:///tmp/c\nfile:///tmp/d"
        )

        before = len(gnome.clips())
        picture = noise_png(2600)
        with gnome.copy_app(picture=("image/png", picture)):
            clip = gnome.new_clip(before)
        out = gnome.tmp / "picture-out.png"
        if clip:
            gnome.cli("get", clip["id"], "--out", str(out))
        checks["a_20_mb_picture_arrives_whole"] = out.is_file() and out.read_bytes() == picture

        # GNOME puts back what it kept of a closed app. That is no new copy.
        plain = {"text": (text, b"qa-deleted"), "other": ("text/plain", b"qa-deleted")}
        for kind, app in (
            ("x11", gnome.x11_app(text="qa-deleted")),
            ("wayland", gnome.copy_app(**plain)),
        ):
            before = len(gnome.clips())
            with app:
                if clip := gnome.new_clip(before):
                    gnome.cli("delete", clip["id"])
            time.sleep(1.5)
            checks[f"a_deleted_clip_stays_deleted_when_its_{kind}_app_closes"] = (
                clip is not None
                and clip["preview_text"] == "qa-deleted"
                and gnome.paste() == b"qa-deleted"
                and len(gnome.clips()) == before
            )

        before = len(gnome.clips())
        with gnome.x11_app(text="qa-stalled", html="<b>qa-stalled</b>"):
            gnome.new_clip(before)
            gnome.shell.send_signal(signal.SIGSTOP)
        time.sleep(2)
        gnome.shell.send_signal(signal.SIGCONT)
        time.sleep(1.5)
        checks["what_a_stalled_gnome_puts_back_late_is_not_a_clip"] = (
            gnome.paste() == b"qa-stalled" and len(gnome.clips()) == before + 1
        )

        before = len(gnome.clips())
        long = b"0123456789abcdef" * 300_000
        with gnome.copy_app(html=("text/html", b"<b>long</b>"), text=(text, long)):
            clip = gnome.new_clip(before)
            time.sleep(1)
        time.sleep(1.5)
        checks["the_part_gnome_keeps_of_a_long_text_is_not_a_clip"] = (
            gnome.paste() == long[: 4 << 20] and len(gnome.clips()) == before + 1
        )
        if clip:
            gnome.cli("copy", clip["id"])
            gnome.cli("delete", clip["id"])
        time.sleep(1)
        gnome.end_clipboard_holder()
        time.sleep(1.5)
        checks["what_is_left_of_shelfs_own_copy_is_not_a_clip"] = (
            gnome.paste() == long[: 4 << 20] and len(gnome.clips()) == before
        )

        # Return in the shelf puts the newest clip on the clipboard, served by the app itself.
        subprocess.run(["wl-copy", "something else"], check=True, timeout=20, **quiet)
        gnome.new_clip(before + 1)
        if clips := gnome.clips():
            gnome.cli("copy", clips[-1]["id"])
        gnome.cli("toggle")
        time.sleep(1.5)
        heard = gnome.tmp / "notifications.log"
        with heard.open("wb") as out:
            address = gnome.env["DBUS_SESSION_BUS_ADDRESS"]
            monitor = subprocess.Popen(
                ["stdbuf", "-oL", "dbus-monitor", "--address", address, "member='Notify'"],
                env=gnome.env,
                stdout=out,
            )
        time.sleep(0.5)
        gnome.press(KEY_ENTER)
        checks["says_to_press_ctrl_v"] = bool(
            wait_until(lambda: "Press Ctrl+V to paste." in heard.read_text())
        )
        monitor.terminate()
        monitor.wait(5)
        checks["return_in_the_shelf_copies"] = (
            gnome.paste() == b"something else"
            and "application/x-shelf-internal" in gnome.offered()
        )

        second = gnome.start_shelf("--hidden")
        checks["a_second_launch_hands_over_and_exits"] = (
            wait_until(lambda: second.poll() is not None, 10) and second.returncode == 0
        )
        if second.poll() is None:
            second.kill()
        log = (gnome.tmp / "shelf.log").read_text(errors="replace")
    return {
        "skipped": False,
        "passed": all(checks.values()),
        "checks": checks,
        "shelf_log_tail": log.splitlines()[-8:],
    }


def run_shortcut_checks(desktop_bin: Path, cli_bin: Path) -> dict[str, Any]:
    if shutil.which("gnome-shell") is None:
        return {"skipped": True, "reason": "gnome-shell is not installed", "passed": True}
    with private_gnome(
        desktop_bin, cli_bin, "1920x1080", "1280x720", prepare=qa_shortcut.prepare
    ) as gnome:
        return qa_shortcut.run_cases(gnome)


def main() -> int:
    if sys.argv[1:2] == [COPY_APP_FLAG]:
        run_copy_app(sys.argv[2])
        return 0
    if sys.argv[1:2] == [X11_APP_FLAG]:
        run_x11_app(sys.argv[2])
        return 0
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
    gnome_result = run_gnome_checks(args.desktop_bin, args.cli_bin)
    shortcut_result = run_shortcut_checks(args.desktop_bin, args.cli_bin)

    all_passed = (
        all(r["passed"] for r in scene_results)
        and bool(cli_result["passed"])
        and bool(gnome_result["passed"])
        and bool(shortcut_result["passed"])
    )
    summary = {
        "passed": all_passed,
        "scenes_passed": sum(1 for r in scene_results if r["passed"]),
        "scenes_total": len(scene_results),
        "scenes": scene_results,
        "cli_mcp": cli_result,
        "gnome": gnome_result,
        "shortcut": shortcut_result,
    }
    summary_path = args.out / "summary.json"
    summary_path.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(summary, indent=2))
    return 0 if all_passed else 1


if __name__ == "__main__":
    sys.exit(main())
