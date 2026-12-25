"""Opens and closes Shelf the way a person does, and records what every frame showed.

The keys go in through Mutter's own input interface, so they take the same way as real ones:
through a GNOME custom shortcut to `shelf toggle --spawn`. A small GNOME Shell extension writes down
every map, move, change of keyboard focus and painted frame of the private session (`private_gnome`
in `qa-linux-smoke.py`).

A case that fails prints its timeline. `SHELF_QA_ONLY='hold|tap'` runs the cases with either word in the name.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import signal
import statistics
import subprocess
import sys
import time
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any

APP_ID = "dev.fairlycertain.shelf"
PLAIN_APP_FLAG = "--gnome-plain-app"
SHELF_HEIGHT = 364

ESCAPE, ENTER, CTRL, SHIFT, ALT, SUPER, B, Z, F9, SPACE = (
    1, 28, 29, 42, 56, 125, 48, 44, 67, 57
)
F2 = 60
PLAIN = (CTRL, SHIFT, B)
TOSHY = (CTRL, ALT, SHIFT, F9)
MAC = (SUPER, SHIFT, B)
LEFT_BUTTON = 0x110

EXTENSION = """
import GLib from 'gi://GLib';
import Gio from 'gi://Gio';
import Clutter from 'gi://Clutter';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

export default class Timeline extends Extension {
    enable() {
        const out = Gio.File.new_for_path(GLib.getenv('SHELF_QA_TIMELINE')).append_to(0, null);
        const say = (what, more) => out.write(
            JSON.stringify({ms: GLib.get_monotonic_time() / 1000, what, ...more}) + '\\n', null);
        const name = w => w ? w.get_wm_class() || w.get_title() || '?' : null;
        const box = w => { const r = w.get_frame_rect(); return [r.x, r.y, r.width, r.height]; };
        const screen = () => {
            const m = Main.layoutManager.primaryMonitor;
            say('screen', {box: [m.x, m.y, m.width, m.height]});
        };
        Main.layoutManager.connect('monitors-changed', screen);
        screen();
        global.display.connect('notify::focus-window',
            () => say('focus', {window: name(global.display.focus_window)}));
        global.display.connect('window-created', (_, w) => {
            say('mapped', {window: name(w), box: box(w)});
            w.connect('position-changed', () => say('moved', {window: name(w), box: box(w)}));
            w.connect('unmanaged', () => say('unmapped', {window: name(w)}));
        });
        global.stage.connect('captured-event', (_, e) => {
            if (e.type() === Clutter.EventType.BUTTON_PRESS)
                say('clicked', {box: e.get_coords()});
            return Clutter.EVENT_PROPAGATE;
        });
        let last = '';
        global.stage.connect('after-paint', () => {
            const windows = global.get_window_actors().filter(a => a.visible).map(a => ({
                window: name(a.meta_window), box: box(a.meta_window),
                scale: Math.round(a.scale_x * 100) / 100, opacity: a.opacity}));
            const now = JSON.stringify(windows);
            if (now !== last)
                say('drew', {windows});
            last = now;
        });
    }

    disable() {}
}
"""

# What is on the owner's machine before Shelf is installed: his own shortcut for the keys Toshy sends,
# and the approval GNOME kept for a shortcut that Shelf used to register itself.
SETTINGS = """
enabled-extensions=['shelf-qa@fairlycertain.dev']
[org/gnome/settings-daemon/plugins/media-keys]
custom-keybindings=['/{group}toshy/']
[{group}toshy]
name='Shelf, as Toshy sends it'
binding='<Control><Alt><Shift>F9'
command='{home}/.local/bin/shelf toggle --spawn'
[org/gnome/settings-daemon/global-shortcuts]
applications=['{app_id}']
[org/gnome/settings-daemon/global-shortcuts/{app_id}]
shortcuts=[('toggle-shelf', {{'shortcuts': <['<Shift><Control>b']>, 'description': <'Toggle Shelf'>}})]
"""

# Stands in for systemd, which cannot run twice for one person: starts and stops the one unit.
SYSTEMCTL = """#!/bin/bash
echo "$@" >>"$SHELF_QA_DIR/systemctl.log"
[[ "$2" == restart ]] || exit 0
pid="$(cat "$SHELF_QA_DIR/unit.pid" 2>/dev/null)" && kill "$pid" && sleep 0.3
run="$(sed -n 's/^ExecStart=//p' "$XDG_CONFIG_HOME/systemd/user/$3")"
setsid $run >>"$SHELF_QA_DIR/shelf.log" 2>&1 </dev/null &
echo $! >"$SHELF_QA_DIR/unit.pid"
"""


def wait_until(ready: Callable[[], Any], seconds: float = 6.0) -> Any:
    deadline = time.monotonic() + seconds
    while not (value := ready()) and time.monotonic() < deadline:
        time.sleep(0.02)
    return value


def prepare(tmp: Path, env: dict[str, str], desktop_bin: Path, cli_bin: Path) -> None:
    """Makes the private machine like a real one that Shelf is not on yet, before GNOME starts."""
    extension = tmp / "data/gnome-shell/extensions/shelf-qa@fairlycertain.dev"
    extension.mkdir(parents=True)
    version = re.search(r"\d+", subprocess.check_output(["gnome-shell", "--version"], text=True))
    about = {"uuid": extension.name, "name": "Shelf QA", "description": "Writes a timeline."}
    (extension / "metadata.json").write_text(
        json.dumps(about | {"shell-version": [version[0] if version else "50"]})
    )
    (extension / "extension.js").write_text(EXTENSION)
    group = "org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/"
    with (tmp / "config/glib-2.0/settings/keyfile").open("a") as settings:
        settings.write(SETTINGS.format(group=group, home=env["HOME"], app_id=APP_ID))
    # The installer builds with cargo. Here that has been done.
    (tmp / "target/debug").mkdir(parents=True)
    shutil.copy2(desktop_bin, tmp / "target/debug/shelf-desktop")
    shutil.copy2(cli_bin, tmp / "target/debug/shelf")
    (tmp / "stand-ins").mkdir()
    for name, script in (("cargo", "#!/bin/sh\n"), ("systemctl", SYSTEMCTL)):
        (tmp / "stand-ins" / name).write_text(script)
        (tmp / "stand-ins" / name).chmod(0o755)
    env["PATH"] = f"{tmp}/stand-ins:{env['PATH']}"
    env["SHELF_QA_DIR"] = str(tmp)
    env["CARGO_TARGET_DIR"] = str(tmp / "target")
    env["SHELF_QA_TIMELINE"] = str(tmp / "timeline")
    env["SHELF_DEBUG_LIFECYCLE"] = "1"
    # As installed. The private XDG_DATA_HOME keeps the store apart from the owner's.
    del env["SHELF_DATA_DIR"]


def run_plain_app(app_id: str) -> None:
    """A native Wayland window that says when it has the keyboard and what was typed into it."""
    import gi

    gi.require_version("Gdk", "4.0")
    gi.require_version("Gtk", "4.0")
    from gi.repository import Gdk, GLib, Gtk

    # What X11 windows are called by.
    GLib.set_prgname(app_id)

    def activate(app: Any) -> None:
        window = Gtk.ApplicationWindow(application=app, default_width=700, default_height=400)
        keys = Gtk.EventControllerKey()
        keys.connect(
            "key-pressed", lambda _, key, *__: print("typed", Gdk.keyval_name(key), flush=True)
        )
        window.add_controller(keys)
        window.present()

    app = Gtk.Application(application_id=app_id)
    app.connect("activate", activate)
    app.run([])


class Failed(Exception):
    pass


class Desk:
    """The private desktop, its keyboard and its timeline."""

    def __init__(self, gnome: Any) -> None:
        self.gnome, self.env, self.tmp = gnome, gnome.env, gnome.tmp
        # The installed programs, not the ones that were built.
        self.program = f"{self.env['XDG_DATA_HOME']}/shelf/shelf-desktop"
        gnome.cli_bin = Path(self.env["HOME"]) / ".local/bin/shelf"
        self.pressed_at = 0.0
        self.case_from = 0

    # The services a real session has around Shelf.

    def start_services(self) -> None:
        self._bus_call("UpdateActivationEnvironment", "(a{ss})", (self.env,))
        log = (self.tmp / "settings-daemon.log").open("wb")
        # The first runs the shortcuts, the second tells X11 apps how large to draw.
        self.services = [
            subprocess.Popen([f"/usr/libexec/{name}"], env=self.env, stdout=log, stderr=log)
            for name in ("gsd-media-keys", "gsd-xsettings")
        ]
        time.sleep(1)

    def stop_services(self) -> None:
        for service in self.services:
            service.terminate()
            service.wait(5)

    def _bus_call(self, method: str, signature: str, args: tuple[Any, ...]) -> Any:
        return self.gnome._bus.call_sync(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            method,
            self.gnome._glib.Variant(signature, args),
            None,
            0,
            25_000,
            None,
        )

    def install(self) -> None:
        """Runs the real installer, which starts Shelf and says so only if all is in order."""
        script = Path(__file__).with_name("install-linux.sh")
        done = subprocess.run(
            ["bash", script, "--profile", "dev", "--no-deps", "--no-sense"],
            env=self.env, capture_output=True, text=True, timeout=60, check=False,
        )
        if done.returncode != 0:
            raise Failed(f"the installer failed: {done.stdout}{done.stderr}{self.shelf_log()}")
        time.sleep(1)

    def start_shelf(self) -> None:
        """Starts the installed program with nothing running yet, as at login."""
        # Just after a copy has gone, the bus may still take it for running.
        started = lambda: self._bus_call("StartServiceByName", "(su)", (APP_ID, 0)) and (
            wait_until(self.processes, 1)
        )
        if not wait_until(started, 20):
            raise Failed(f"Shelf did not start: {self.shelf_log()}")
        time.sleep(1)

    def status(self) -> dict[str, Any]:
        return self.gnome.cli("status", "--json").get("app") or {}

    def processes(self) -> dict[int, str]:
        """Every Shelf window process of this private session, with the program it runs."""
        found = {}
        mine = f"XDG_RUNTIME_DIR={self.env['XDG_RUNTIME_DIR']}".encode()
        for entry in Path("/proc").iterdir():
            try:
                program = os.readlink(entry / "exe") if entry.name.isdigit() else ""
                name = Path(program.removesuffix(" (deleted)")).name
                if name == "shelf-desktop" and mine in (entry / "environ").read_bytes().split(b"\0"):
                    found[int(entry.name)] = program
            except OSError:
                continue
        return found

    def stop_shelf(self) -> None:
        for pid in self.processes():
            os.kill(pid, signal.SIGTERM)
        if not wait_until(lambda: not self.processes(), 5):
            raise Failed("Shelf did not stop")
        # Its program is let go of just before its sockets are.
        time.sleep(0.3)

    def shelf_log(self) -> str:
        logs = [self.tmp / name for name in ("shelf.log", "bus.log")]
        lines = [line for log in logs if log.exists()
                 for line in log.read_text(errors="replace").splitlines() if "shelf-desktop" in line]
        return "\n".join(sorted(lines)[-12:])

    # Keys and the pointer.

    def key(self, code: int, down: bool) -> None:
        self._input("NotifyKeyboardKeycode", "(ub)", (code, down))

    def _input(self, method: str, signature: str, args: tuple[Any, ...]) -> None:
        session = "org.gnome.Mutter.RemoteDesktop.Session"
        args = self.gnome._glib.Variant(signature, args)
        self.gnome._call(self.gnome._session, session, method, args)

    def press(
        self,
        chord: tuple[int, ...],
        hold: float = 0.08,
        letter_last: bool = False,
        lingers: float = 0.015,
    ) -> None:
        """Presses the whole chord, holds it, and lets go of the letter first, or last, which is
        then `lingers` seconds after the modifiers."""
        for code in chord[:-1]:
            self.key(code, True)
        self.pressed_at = time.monotonic() * 1000
        self.key(chord[-1], True)
        time.sleep(hold)
        for code in chord if letter_last else reversed(chord):
            if code == chord[-1]:
                time.sleep(lingers)
            self.key(code, False)
            time.sleep(0.015)

    def type(self, code: int) -> None:
        self.press((code,), 0.03)

    def click(self, x: float, y: float) -> None:
        # By way of the bottom left corner, since the top left one opens GNOME's overview. GNOME
        # takes a click for a window only after the pointer has moved in it.
        down_to = self.dock()[1] + SHELF_HEIGHT - 1
        for by in ((0.0, 9999.0), (-9999.0, 0.0), (0.0, 9999.0), (x - 5, y - down_to), (5.0, 0.0)):
            self._input("NotifyPointerMotionRelative", "(dd)", by)
            time.sleep(0.05)
        for down in (True, False):
            self._input("NotifyPointerButton", "(ib)", (LEFT_BUTTON, down))
            time.sleep(0.05)

    # The monitors.

    def layout(self) -> list[dict[str, Any]]:
        """Each monitor in use: where it is, its scale, whether it is the main one, its connector
        and its mode with the scales that can have."""
        _, monitors, logical, _ = self._displays("GetCurrentState", None)
        # Once another has been the main one, Mutter lists both as that.
        main_at = self.screen()[:2]
        modes = {m[0][0]: next(o for o in m[1] if o[6].get("is-current")) for m in monitors if any(
            o[6].get("is-current") for o in m[1])}
        return [
            {"x": x, "y": y, "scale": scale, "main": [x, y] == main_at, "name": shown[0][0],
             "mode": modes[shown[0][0]][0], "scales": modes[shown[0][0]][5]}
            for x, y, scale, _, _, shown, _ in logical
        ]

    def arrange(self, layout: list[dict[str, Any]]) -> None:
        serial = self._displays("GetCurrentState", None)[0]
        before = len(self.events())
        self._displays("ApplyMonitorsConfig", self.gnome._glib.Variant(
            "(uua(iiduba(ssa{sv}))a{sv})",
            (serial, 1, [(m["x"], m["y"], m["scale"], 0, m["main"], [(m["name"], m["mode"], {})])
                         for m in layout], {})))
        if not wait_until(lambda: any(e["what"] == "screen" for e in self.events()[before:]), 5):
            raise Failed("the monitors did not change")
        time.sleep(1)

    def _displays(self, method: str, args: Any) -> Any:
        name = "org.gnome.Mutter.DisplayConfig"
        path = "/org/gnome/Mutter/DisplayConfig"
        return self.gnome._bus.call_sync(name, path, name, method, args, None, 0, 5000, None).unpack()

    @contextmanager
    def arranged(self, change: Callable[[list[dict[str, Any]]], list[dict[str, Any]]]) -> Iterator[None]:
        was = self.layout()
        self.arrange(change([dict(m) for m in was]))
        try:
            yield
        finally:
            self.arrange(was)

    # The timeline.

    def events(self) -> list[dict[str, Any]]:
        lines = (self.tmp / "timeline").read_text().splitlines()
        return [json.loads(line) for line in lines if line.endswith("}")]

    def mark(self) -> int:
        """From here on `check` looks only at what comes next."""
        self.since = len(self.events())
        return self.since

    def screen(self) -> list[int]:
        """The main monitor."""
        return [e["box"] for e in self.events() if e["what"] == "screen"][-1]

    def dock(self) -> list[int]:
        x, y, width, height = self.screen()
        return [x, y + height - SHELF_HEIGHT, width, SHELF_HEIGHT]

    def focus(self) -> str | None:
        return next((e["window"] for e in reversed(self.events()) if e["what"] == "focus"), None)

    def is_open(self) -> bool:
        maps = [e["what"] for e in self.events() if e.get("window") == APP_ID]
        return [w for w in maps if w in ("mapped", "unmapped")][-1:] == ["mapped"]

    def frames(self) -> list[tuple[float, dict[str, Any]]]:
        """Every painted frame with Shelf in it since the mark."""
        drew = [e for e in self.events()[self.since :] if e["what"] == "drew"]
        return [(e["ms"], w) for e in drew for w in e["windows"] if w["window"] == APP_ID]

    def check(self, opens: int = 0, closes: int = 0, is_open: bool | None = None) -> None:
        """What the window did since the mark: how often it opened and closed, and how it looked."""
        whats = [e["what"] for e in self.events()[self.since :] if e.get("window") == APP_ID]
        did = (whats.count("mapped"), whats.count("unmapped"))
        if did != (opens, closes):
            raise Failed(f"opened {did[0]}x and closed {did[1]}x, not {opens}x and {closes}x")
        whole = {"window": APP_ID, "box": self.dock(), "scale": 1, "opacity": 255}
        for ms, frame in self.frames():
            if frame != whole:
                raise Failed(
                    f"a frame {ms - self.pressed_at:.0f} ms after the last press shows it at "
                    f"{frame['box']}, scale {frame['scale']}, opacity {frame['opacity']}"
                )
        if opens and not self.frames():
            raise Failed("it was never drawn")
        if is_open is not None and self.is_open() != is_open:
            raise Failed(f"it ended {'open' if self.is_open() else 'closed'}")
        if self.is_open() and self.focus() != APP_ID:
            raise Failed(f"it is open and {self.focus()} has the keyboard")

    def opening_ms(self) -> float:
        """From the last press to the first frame that shows the shelf whole and in place."""
        return next((ms for ms, f in self.frames() if f["box"] == self.dock() and f["scale"] == 1
                     and f["opacity"] == 255), float("nan")) - self.pressed_at

    def tell(self) -> str:
        """The timeline of the case, in words, counted from the last press."""
        lines = []
        for e in self.events()[self.case_from :]:
            if e["what"] == "drew":
                shelf = [w for w in e["windows"] if w["window"] == APP_ID]
                more = (
                    f"Shelf at {shelf[0]['box']} scale {shelf[0]['scale']} "
                    f"opacity {shelf[0]['opacity']}" if shelf else "no Shelf"
                )
            else:
                more = " ".join(str(e[k]) for k in ("window", "box") if k in e)
            lines.append(f"  {e['ms'] - self.pressed_at:+8.0f} ms  {e['what']:<8} {more}")
        return "\n".join(lines)

    @contextmanager
    def app(self, app_id: str = "qa.before", backend: str = "wayland") -> Iterator[Path]:
        """A plain window with the keyboard. Yields its log."""
        log = self.tmp / f"{app_id}.log"
        with log.open("w") as out:
            app = subprocess.Popen(
                [sys.executable, __file__, PLAIN_APP_FLAG, app_id],
                env=self.env | {"GTK_A11Y": "none", "GDK_BACKEND": backend},
                stdout=out,
                stderr=subprocess.STDOUT,
            )
        try:
            if not wait_until(lambda: self.focus() == app_id):
                raise Failed(f"{app_id} never got the keyboard: {log.read_text()}")
            time.sleep(0.3)
            yield log
        finally:
            app.terminate()
            app.wait(5)
            time.sleep(0.2)


# The cases. Each starts with Shelf running and closed.

SETTLE = 0.6


def tap_opens_and_tap_closes(desk: Desk, chord: tuple[int, ...]) -> None:
    for opens in (True, False):
        desk.mark()
        desk.press(chord)
        time.sleep(SETTLE)
        desk.check(opens=int(opens), closes=int(not opens), is_open=opens)


def hold_is_one_toggle(desk: Desk, chord: tuple[int, ...]) -> None:
    for opens in (True, False):
        desk.mark()
        desk.press(chord, hold=1.5)
        time.sleep(SETTLE)
        desk.check(opens=int(opens), closes=int(not opens), is_open=opens)


def hold_let_go_as_it_starts_to_repeat(desk: Desk, chord: tuple[int, ...]) -> None:
    for hold in (0.505, 0.56):
        for opens in (True, False):
            desk.mark()
            desk.press(chord, hold=hold)
            time.sleep(SETTLE + 0.3)
            desk.check(opens=int(opens), closes=int(not opens), is_open=opens)


def two_taps_are_two_toggles(desk: Desk, chord: tuple[int, ...]) -> None:
    # 500 ms is exactly when a held key would repeat for the first time.
    for apart in (0.4, 0.5, 0.8):
        desk.mark()
        desk.press(chord)
        time.sleep(apart - 0.08)
        desk.press(chord)
        time.sleep(SETTLE)
        desk.check(opens=1, closes=1, is_open=False)


def taps_with_the_modifiers_down(desk: Desk, chord: tuple[int, ...]) -> None:
    is_open = False
    for taps, apart in ((2, 0.4), (3, 0.5), (2, 0.4), (3, 0.7)):
        desk.mark()
        for code in chord[:-1]:
            desk.key(code, True)
        for _ in range(taps):
            desk.press(chord[-1:])
            time.sleep(apart - 0.11)
        for code in chord[:-1]:
            desk.key(code, False)
        time.sleep(1.2)
        opens = (taps + (not is_open)) // 2
        is_open ^= taps % 2 == 1
        desk.check(opens=opens, closes=taps - opens, is_open=is_open)


def two_taps_reopen(desk: Desk, chord: tuple[int, ...]) -> None:
    for apart in (0.4, 0.8):
        desk.press(chord)
        time.sleep(1.2)
        desk.mark()
        desk.press(chord)
        time.sleep(apart - 0.08)
        desk.press(chord)
        time.sleep(1.2)
        desk.check(opens=1, closes=1, is_open=True)
        desk.type(ESCAPE)
        time.sleep(1)


def five_times_in_a_row(desk: Desk, chord: tuple[int, ...]) -> None:
    desk.mark()
    for _ in range(10):
        desk.press(chord)
        time.sleep(0.6)
    desk.check(opens=5, closes=5, is_open=False)


def a_press_closes_when_its_keys_come_up(desk: Desk) -> None:
    """Whichever key comes up first, and not only when the next one goes down."""
    for turn in range(16):
        desk.press(PLAIN)
        time.sleep(1)
        desk.mark()
        desk.press(PLAIN, letter_last=turn % 2 == 0)
        let_go = time.monotonic() * 1000
        time.sleep(SETTLE)
        desk.check(closes=1, is_open=False)
        closed = next(e["ms"] for e in desk.events()[desk.since :] if e["what"] == "unmapped")
        if closed - let_go > 250:
            raise Failed(f"close {turn} came {closed - let_go:.0f} ms after the keys came up")


def the_shortcut_types_nothing(desk: Desk, chord: tuple[int, ...]) -> None:
    """Its own letter must not run on in the search box, or in the app behind once Shelf closes."""
    for backend in ("wayland", "x11"):
        with desk.app(backend=backend) as log:
            # A finger often leaves the letter long after the modifiers.
            for hold, letter_last, lingers in (
                (0.08, False, 0), (0.08, True, 0), (1.2, False, 0), (0.08, True, 0.9)
            ):
                desk.mark()
                desk.press(chord, hold, letter_last, lingers)
                time.sleep(1.2)
                # The first Escape clears the search box, if anything is in it.
                desk.type(ESCAPE)
                time.sleep(SETTLE)
                desk.check(opens=1, closes=1, is_open=False)
            for letter_last, lingers in ((False, 0), (True, 0), (True, 0.9)):
                desk.press(chord)
                time.sleep(1)
                desk.press(chord, 0.08, letter_last, lingers)
                time.sleep(1.2)
            typed = {line.split()[1] for line in log.read_text().splitlines() if "typed" in line}
            if typed & {"b", "B", "F9"}:
                raise Failed(f"the {backend} app behind was typed into: {sorted(typed)}")


def toshy_held(desk: Desk) -> None:
    """Toshy taps its shortcut at once, and again and for good at the keyboard's own first repeat."""
    for opens in (True, False):
        desk.mark()
        desk.press(TOSHY, hold=0.01)
        time.sleep(0.25 - (time.monotonic() - desk.pressed_at / 1000))
        desk.press(TOSHY, hold=1.2)
        time.sleep(SETTLE)
        desk.check(opens=int(opens), closes=int(not opens), is_open=opens)


def stays_open_while_a_copy_lands(desk: Desk) -> None:
    desk.mark()
    desk.press(PLAIN)
    for text in (b"one", b"two", b"three"):
        subprocess.run(["xclip", "-selection", "clipboard"], input=text, env=desk.env, timeout=5,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
        time.sleep(0.15)
    time.sleep(5)
    desk.check(opens=1, closes=0, is_open=True)


def another_window_opens_at_the_same_time(desk: Desk) -> None:
    """Whoever has the keyboard at the end, Shelf opened once and is closed if it lost it."""
    desk.mark()
    desk.press(PLAIN)
    with desk.app("qa.other"):
        time.sleep(SETTLE)
        desk.check(opens=1, closes=int(desk.focus() != APP_ID), is_open=desk.focus() == APP_ID)


def typing_searches(desk: Desk) -> None:
    for text in ("zebra", "alpha"):
        subprocess.run([desk.gnome.cli_bin, "put", text], env=desk.env, check=True, timeout=10,
                       stdout=subprocess.DEVNULL)
    time.sleep(0.5)
    desk.mark()
    desk.press(PLAIN)
    time.sleep(SETTLE)
    desk.type(Z)
    time.sleep(SETTLE)
    desk.type(ENTER)
    # Only then: asking what is on the clipboard takes the keyboard, on GNOME.
    time.sleep(SETTLE)
    if (copied := desk.gnome.paste()) != b"zebra":
        raise Failed(f"Z and Return copied {copied!r}, not the clip with a z in it")
    desk.check(opens=1, closes=1, is_open=False)


def escape_gives_the_keyboard_back(desk: Desk) -> None:
    with desk.app() as log:
        for chord in (PLAIN, TOSHY):
            desk.mark()
            desk.press(chord)
            time.sleep(SETTLE)
            desk.type(ESCAPE)
            time.sleep(SETTLE)
            desk.check(opens=1, closes=1, is_open=False)
            before = log.read_text().count("typed z")
            desk.type(Z)
            if not wait_until(lambda: log.read_text().count("typed z") > before, 2):
                raise Failed("what is typed next does not reach the app from before")


def a_click_elsewhere_closes(desk: Desk) -> None:
    with desk.app():
        window = next(w for e in reversed(desk.events()) if e["what"] == "drew"
                      for w in e["windows"] if w["window"] == "qa.before")
        desk.mark()
        desk.press(PLAIN)
        time.sleep(SETTLE)
        desk.check(opens=1, is_open=True)
        desk.click(window["box"][0] + 40, window["box"][1] + 80)
        time.sleep(SETTLE)
        desk.check(opens=1, closes=1, is_open=False)
        if desk.focus() != "qa.before":
            raise Failed(f"{desk.focus()} has the keyboard after the click")


def a_preview_grows_upwards(desk: Desk) -> None:
    subprocess.run([desk.gnome.cli_bin, "put", "preview me"], env=desk.env, check=True, timeout=10,
                   stdout=subprocess.DEVNULL)
    time.sleep(0.5)
    desk.press(PLAIN)
    time.sleep(SETTLE)
    x, y, width, height = desk.dock()
    for taller in (True, False):
        desk.mark()
        desk.type(SPACE)
        time.sleep(SETTLE)
        at = desk.frames()[-1][1]["box"]
        if at[1] + at[3] != y + height or (at[3] > height) != taller or (at[0], at[2]) != (x, width):
            raise Failed(f"after Space the shelf is at {at}")


def docks_on_a_new_main_monitor(desk: Desk) -> None:
    with desk.arranged(lambda monitors: [m | {"main": not m["main"]} for m in monitors]):
        for _ in range(2):
            tap_opens_and_tap_closes(desk, PLAIN)


def fills_a_scaled_monitor(desk: Desk) -> None:
    """GNOME draws X11 windows at twice the size and shrinks them for a scale in between."""
    for want in (1.25, 2.0):

        def scale(monitors: list[dict[str, Any]], want: float = want) -> list[dict[str, Any]]:
            main = next(m for m in monitors if m["main"])
            near = min(main["scales"], key=lambda scale: abs(scale - want))
            if abs(near - want) > 0.05:
                raise Failed(f"the monitor cannot be scaled by {want}, only {main['scales']}")
            return [main | {"x": 0, "y": 0, "scale": near}]

        with desk.arranged(scale):
            for _ in range(2):
                tap_opens_and_tap_closes(desk, PLAIN)


def moves_when_its_monitor_goes(desk: Desk) -> None:
    desk.press(PLAIN)
    time.sleep(SETTLE)
    with desk.arranged(lambda monitors: [
        m | {"x": 0, "y": 0, "main": True} for m in monitors if not m["main"]
    ]):
        time.sleep(1)
        # GNOME may have taken the window off the screen for a moment.
        if not desk.is_open() or desk.focus() != APP_ID:
            raise Failed(f"open: {desk.is_open()}, {desk.focus()} has the keyboard")
        if (at := desk.frames()[-1][1]["box"]) != desk.dock():
            raise Failed(f"the shelf is at {at}, not {desk.dock()}")


def stays_open_while_a_tool_uses_the_clipboard(desk: Desk) -> None:
    """wl-copy and wl-paste take the keyboard for a moment. Scripts and editors run them."""
    desk.press(PLAIN)
    time.sleep(SETTLE)
    desk.mark()
    for command in ("wl-copy one", "wl-paste", "wl-copy two", "wl-paste", "wl-copy three"):
        subprocess.run(command.split(), env=desk.env, timeout=5, check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(0.5)
        desk.check(opens=0, closes=0, is_open=True)


def opens_from_the_overview(desk: Desk) -> None:
    with desk.app():
        desk.type(SUPER)
        time.sleep(1)
        desk.press(PLAIN)
        time.sleep(1.5)
        if not desk.is_open() or desk.focus() != APP_ID:
            raise Failed(f"open: {desk.is_open()}, {desk.focus()} has the keyboard")
        desk.type(ESCAPE)
        time.sleep(1)
        if desk.is_open() or desk.focus() != "qa.before":
            raise Failed(f"after Escape, open: {desk.is_open()}, {desk.focus()} has the keyboard")


def closes_where_it_cannot_have_the_keyboard(desk: Desk) -> None:
    """GNOME's Run dialog keeps it. A shelf without it could not be closed by any key."""
    desk.press((ALT, F2))
    time.sleep(1)
    toggle(desk)
    if not wait_until(desk.is_open, 3):
        raise Failed("it did not open")
    if not wait_until(lambda: not desk.is_open(), 5):
        raise Failed("it stays on top without the keyboard")
    desk.type(ESCAPE)
    time.sleep(1)
    tap_opens_and_tap_closes(desk, PLAIN)


def toggle(desk: Desk) -> None:
    said = json.loads(subprocess.check_output([desk.gnome.cli_bin, "toggle"], env=desk.env))
    if said != {"toggled": True}:
        raise Failed(f"shelf toggle said {said}")


def the_toggle_command_does_what_it_says(desk: Desk) -> None:
    """A person or a script means every one, however quickly they come."""
    is_open = False
    for toggles, apart in ((2, 0.5), (2, 0), (3, 0), (1, 0)):
        for _ in range(toggles):
            toggle(desk)
            time.sleep(apart)
        time.sleep(1)
        is_open ^= toggles % 2 == 1
        if desk.is_open() != is_open or (is_open and desk.focus() != APP_ID):
            raise Failed(f"{toggles} toggles, {apart} s apart: open: {desk.is_open()}")


def the_service_restarted(desk: Desk) -> None:
    desk.stop_shelf()
    desk.start_shelf()
    tap_opens_and_tap_closes(desk, PLAIN)
    tap_opens_and_tap_closes(desk, TOSHY)


def the_command_starts_it_once(desk: Desk) -> None:
    """Nothing is running and the key is held until long after Shelf is up."""
    desk.stop_shelf()
    desk.mark()
    desk.press(TOSHY, hold=2.5)
    wait_until(desk.is_open, 10)
    time.sleep(1)
    desk.check(opens=1, closes=0, is_open=True)
    if (running := desk.processes()) and list(running.values()) != [desk.program]:
        raise Failed(f"running: {running}")


@contextmanager
def slow_start(desk: Desk, seconds: float) -> Iterator[None]:
    """Shelf takes this much longer to come up, as after an update or on a busy machine."""
    service = Path(desk.env["XDG_DATA_HOME"]) / f"dbus-1/services/{APP_ID}.service"
    was = service.read_text()
    run = re.search(r"^Exec=(.*)$", was, re.MULTILINE)[1]
    slow = desk.tmp / "slow-start"
    slow.write_text(f"#!/bin/sh\nsleep {seconds}\nexec {run}\n")
    slow.chmod(0o755)
    try:
        service.write_text(was.replace(f"Exec={run}", f"Exec={slow}"))
        desk._bus_call("ReloadConfig", "()", ())
        yield
    finally:
        service.write_text(was)
        desk._bus_call("ReloadConfig", "()", ())


def held_while_it_starts_slowly(desk: Desk) -> None:
    """The held key runs dozens of commands before Shelf can hear the first of them."""
    with slow_start(desk, 1):
        for chord, hold in ((PLAIN, 2.5), (TOSHY, 2.5), (PLAIN, 1.0), (PLAIN, 0.08)):
            desk.stop_shelf()
            desk.mark()
            desk.press(chord, hold=hold)
            wait_until(desk.is_open, 10)
            time.sleep(1.5)
            desk.check(opens=1, closes=0, is_open=True)
            time.sleep(1)


def another_build_leaves_the_installed_one(desk: Desk) -> None:
    """Such as `cargo run`. The installed Shelf goes on, and no copy is lost."""
    other = desk.tmp / "other/shelf-desktop"
    other.parent.mkdir(exist_ok=True)
    shutil.copy2(desk.program, other)
    installed = desk.processes()
    quiet = {"stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}

    def is_undisturbed(when: str) -> None:
        if not installed.items() <= desk.processes().items():
            raise Failed(f"{when}: running {desk.processes()}, before {installed}")
        before = len(desk.gnome.clips())
        subprocess.run(["wl-copy", when], env=desk.env, timeout=5, check=True, **quiet)
        if not wait_until(lambda: len(desk.gnome.clips()) > before, 3):
            raise Failed(f"{when}: a copy was lost")

    with_own_store = desk.env | {"SHELF_DATA_DIR": str(other.parent / "store")}
    own = subprocess.Popen([other, "--hidden"], env=with_own_store, **quiet)
    try:
        time.sleep(2)
        if own.poll() is not None:
            raise Failed("a build with a store of its own did not start")
        is_undisturbed("beside a build with its own store")
    finally:
        own.terminate()
        own.wait(5)
    is_undisturbed("after that build ended")
    # With the same store there is one Shelf, and this only opens it.
    desk.mark()
    if subprocess.run([other], env=desk.env, timeout=20, check=False, **quiet).returncode != 0:
        raise Failed("a build with the same store did not hand over")
    time.sleep(1)
    desk.check(opens=1, closes=0, is_open=True)
    is_undisturbed("after a build with the same store")


def an_old_copy_gives_way_to_the_installed_one(desk: Desk) -> None:
    """A copy whose program is gone still runs and answers, as an orphan did on 24 December."""
    desk.stop_shelf()
    old = desk.tmp / "old/shelf-desktop"
    old.parent.mkdir(exist_ok=True)
    shutil.copy2(desk.program, old)
    quiet = {"stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
    # An older version starts whether or not Shelf is installed. This one does as the service.
    stray = subprocess.Popen([old, "--hidden", "--service"], env=desk.env, **quiet)
    try:
        if not wait_until(lambda: desk.status().get("pid") == stray.pid, 10):
            raise Failed("the old copy did not start")
        time.sleep(1)
        old.unlink()
        if not desk.status()["outdated"]:
            raise Failed("status does not say that an older version is running")
        desk.install()
        if stray.poll() is None or list(desk.processes().values()) != [desk.program]:
            raise Failed(f"running: {desk.processes()}")
        tap_opens_and_tap_closes(desk, PLAIN)
        tap_opens_and_tap_closes(desk, TOSHY)
    finally:
        stray.kill()
        stray.wait()


def installing_again_replaces_the_running_one(desk: Desk) -> None:
    """The key a person gave a shortcut in GNOME Settings stays, and nothing is set up twice."""
    keys = "org.gnome.settings-daemon.plugins.media-keys"
    own = f"{keys}.custom-keybinding:/{keys.replace('.', '/')}/custom-keybindings/shelf-super/"
    before = set(desk.processes())
    subprocess.run(["gsettings", "set", own, "binding", "<Super>y"], env=desk.env, check=True)
    # Something else had Ctrl+Shift+B when GNOME last asked for it, and has let go of it since.
    plain = own.replace("shelf-super", "shelf")
    for entry, key in ((plain, ""), (own, "<Control><Shift>b"), (plain, "<Control><Shift>b"),
                       (own, "<Super>y")):
        subprocess.run(["gsettings", "set", entry, "binding", key], env=desk.env, check=True)
        time.sleep(0.3)
    command = Path(desk.env["HOME"]) / ".local/bin/shelf"
    server = subprocess.Popen([command, "mcp", "serve"], env=desk.env, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE)
    ask = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
           "params": {"name": "shelf_list", "arguments": {}}}
    server.stdin.write(json.dumps(ask).encode() + b"\n")
    server.stdin.flush()
    if not server.stdout.readline() or server.poll() is not None:
        raise Failed("`shelf mcp serve` did not start")
    desk.install()
    if server.poll() is None:
        server.kill()
        raise Failed("an old `shelf mcp serve` was left on the new history")
    listed = desk.status()["shortcuts"]
    subprocess.run(["gsettings", "set", own, "binding", "<Shift><Super>b"], env=desk.env, check=True)
    time.sleep(1)
    if listed != ["Ctrl+Alt+Shift+F9", "Ctrl+Shift+B", "Super+Y"]:
        raise Failed(f"the installer left these shortcuts: {listed}")
    if set(desk.processes()) & before or list(desk.processes().values()) != [desk.program]:
        raise Failed(f"running: {desk.processes()}, before: {before}")
    tap_opens_and_tap_closes(desk, PLAIN)


def the_app_grid_starts_and_opens_it(desk: Desk) -> None:
    desk.stop_shelf()
    entry = Path(desk.env["XDG_DATA_HOME"]) / f"applications/{APP_ID}.desktop"
    desk.mark()
    desk.pressed_at = time.monotonic() * 1000
    subprocess.run(["gio", "launch", entry], env=desk.env, check=True, timeout=20,
                   stdout=subprocess.DEVNULL)
    wait_until(desk.is_open, 10)
    time.sleep(1)
    desk.check(opens=1, closes=0, is_open=True)
    if list(desk.processes().values()) != [desk.program]:
        raise Failed(f"running: {desk.processes()}")


def status_says_what_is_registered(desk: Desk) -> None:
    app = desk.status()
    said = json.dumps(app)
    if len(desk.processes()) != 1 or app.get("pid") not in desk.processes():
        raise Failed(f"status names the wrong process: {said}")
    if app.get("shortcuts") != ["Ctrl+Alt+Shift+F9", "Ctrl+Shift+B", "Super+Shift+B"]:
        raise Failed(f"status does not list the shortcuts: {said}")
    if app.get("other_copies") != []:
        raise Failed(f"status sees another copy: {said}")


CASES: tuple[tuple[str, Callable[[Desk], None]], ...] = (
    *(
        (f"{name}_{path}", lambda desk, case=case, chord=chord: case(desk, chord))
        for path, chord in (("plain", PLAIN), ("toshy", TOSHY), ("mac", MAC))
        for name, case in (
            ("tap", tap_opens_and_tap_closes),
            ("hold", hold_is_one_toggle),
            ("short_hold", hold_let_go_as_it_starts_to_repeat),
            ("two_taps", two_taps_are_two_toggles),
            ("taps_modifiers_down", taps_with_the_modifiers_down),
            ("two_taps_reopen", two_taps_reopen),
            ("five_in_a_row", five_times_in_a_row),
            ("types_nothing", the_shortcut_types_nothing),
        )
    ),
    ("hold_through_toshy", toshy_held),
    ("a_press_closes_when_its_keys_come_up", a_press_closes_when_its_keys_come_up),
    ("open_while_a_copy_lands", stays_open_while_a_copy_lands),
    ("open_while_another_window_opens", another_window_opens_at_the_same_time),
    ("typing_searches", typing_searches),
    ("escape_gives_the_keyboard_back", escape_gives_the_keyboard_back),
    ("a_click_elsewhere_closes", a_click_elsewhere_closes),
    ("status_says_what_is_registered", status_says_what_is_registered),
    ("a_preview_grows_upwards", a_preview_grows_upwards),
    ("docks_on_a_new_main_monitor", docks_on_a_new_main_monitor),
    ("fills_a_scaled_monitor", fills_a_scaled_monitor),
    ("moves_when_its_monitor_goes", moves_when_its_monitor_goes),
    ("open_while_a_tool_uses_the_clipboard", stays_open_while_a_tool_uses_the_clipboard),
    ("opens_from_the_overview", opens_from_the_overview),
    ("closes_where_it_cannot_have_the_keyboard", closes_where_it_cannot_have_the_keyboard),
    ("the_toggle_command", the_toggle_command_does_what_it_says),
    ("the_service_restarted", the_service_restarted),
    ("installing_again_replaces_the_running_one", installing_again_replaces_the_running_one),
    ("the_app_grid_starts_and_opens_it", the_app_grid_starts_and_opens_it),
    ("the_command_starts_it_once", the_command_starts_it_once),
    ("held_while_it_starts_slowly", held_while_it_starts_slowly),
    ("another_build_leaves_the_installed_one", another_build_leaves_the_installed_one),
    ("an_old_copy_gives_way", an_old_copy_gives_way_to_the_installed_one),
)


def close_again(desk: Desk) -> None:
    """Whatever the last case left behind, the next one starts with Shelf running and closed."""
    for code in (ESCAPE, ESCAPE, ESCAPE):
        if desk.is_open():
            desk.type(code)
            time.sleep(0.3)
    if desk.is_open() or not desk.processes():
        desk.stop_shelf()
        desk.start_shelf()
    # Longer than any wait for a held key to repeat, so the cases do not touch each other.
    time.sleep(1.2)


def run_cases(gnome: Any) -> dict[str, Any]:
    desk = Desk(gnome)
    desk.start_services()
    only = os.environ.get("SHELF_QA_ONLY", "")
    checks: dict[str, bool] = {}
    problems: dict[str, str] = {}
    try:
        desk.install()
        for name, case in CASES:
            if not re.search(only, name):
                continue
            try:
                close_again(desk)
                desk.case_from = desk.mark()
                case(desk)
                checks[name] = True
            except Exception as error:  # noqa: BLE001 - one broken case must not hide the others
                checks[name] = False
                problems[name] = str(error)
                print(f"\nFAILED {name}: {error}\n{desk.tell()}\n{desk.shelf_log()}", file=sys.stderr)
        speed = {} if only else measure(desk)
    finally:
        desk.stop_services()
    return {"passed": all(checks.values()), "checks": checks, "problems": problems, "speed": speed}


def measure(desk: Desk, times: int = 15) -> dict[str, str]:
    """Key press to the first frame that shows the whole shelf in its place."""
    speed = {}
    for path, chord in (("plain", PLAIN), ("toshy", TOSHY), ("mac", MAC)):
        close_again(desk)
        took = []
        for _ in range(times):
            desk.mark()
            desk.press(chord)
            time.sleep(0.9)
            took.append(desk.opening_ms())
            desk.press(chord)
            time.sleep(0.9)
        speed[path] = f"median {statistics.median(took):.0f} ms, worst {max(took):.0f} ms"
    return speed


if __name__ == "__main__" and sys.argv[1:2] == [PLAIN_APP_FLAG]:
    run_plain_app(sys.argv[2])
