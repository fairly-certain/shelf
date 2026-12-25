#!/usr/bin/env python3
"""Runs install-macos.sh with made-up programs, in a temporary home folder.

Nothing here touches the installed app or its history: the programs, the home folder, the data
folder, the install folder and the bundle identifier are all this script's own. macOS only.
"""

import os
import re
import signal
import subprocess
import sys
import tempfile
import time
import traceback
from pathlib import Path

SCRIPT = Path(__file__).with_name("install-macos.sh")
APP = r"""
#import <Cocoa/Cocoa.h>
#include <fcntl.h>
static void note(const char *what) {
  FILE *log = fopen(getenv("DUMMY_LOG"), "a");
  fprintf(log, "%s " VERSION "\n", what);
  fclose(log);
}
@interface Delegate : NSObject <NSApplicationDelegate>
@end
@implementation Delegate
- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)app {
  note("asked");
  if (getenv("DUMMY_REFUSES")) return NSTerminateCancel;
  usleep(800000);  // Longer than the installer used to wait.
  note("quit");
  return NSTerminateNow;
}
@end
int main(void) {
  open(getenv("DUMMY_HISTORY"), O_RDWR);
  note("start");
  NSApplication *app = [NSApplication sharedApplication];
  app.activationPolicy = NSApplicationActivationPolicyProhibited;
  Delegate *delegate = [Delegate new];
  app.delegate = delegate;
  [app run];
}
"""
COMMAND = r"""
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
int main(int argc, char **argv) {
  puts(VERSION);
  if (argc > 1) { fflush(stdout); open(getenv("DUMMY_HISTORY"), O_RDWR); for (;;) pause(); }
}
"""
# Starts the app itself, so that Launch Services never hears of it.
OPEN = '#!/bin/sh\n"$2/Contents/MacOS/shelf-desktop" >/dev/null 2>&1 &\n'


class Home:
    def __init__(self, root: Path) -> None:
        self.root = root
        self.app = root / "Applications/Shelf.app"
        self.command = root / "home/.local/bin/shelf"
        self.log = root / "log"
        history = root / "data/history.sqlite"
        for folder in ("Applications", "home/.local/bin", "data", "bin"):
            (root / folder).mkdir(parents=True)
        for file in (history, self.log):
            file.touch()
        for name, text in (("cargo", "#!/bin/sh\n"), ("open", OPEN)):
            (root / "bin" / name).write_text(text)
            (root / "bin" / name).chmod(0o755)
        self.env = {
            "PATH": f"{root}/bin:/usr/bin:/bin:/usr/sbin:/sbin",
            "HOME": str(root / "home"),
            "SHELF_DATA_DIR": str(root / "data"),
            "BUNDLE_ID": "dev.fairlycertain.shelf-install-test",
            "CODESIGN_IDENTITY": "-",
            "DUMMY_HISTORY": str(history),
            "DUMMY_LOG": str(self.log),
        }
        for version in ("one", "two"):
            out = root / version / "release"
            out.mkdir(parents=True)
            for name, source, flags in (
                ("shelf-desktop", APP, ["-x", "objective-c", "-framework", "Cocoa"]),
                ("shelf", COMMAND, ["-x", "c"]),
            ):
                command = ["clang", *flags, f'-DVERSION="{version}"', "-", "-o", str(out / name)]
                subprocess.run(command, input=source, text=True, check=True)

    def start(self, version: str, *args: str) -> subprocess.Popen:
        env = self.env | {"CARGO_TARGET_DIR": str(self.root / version)}
        command = ["/bin/bash", str(SCRIPT), "--dir", str(self.app.parent), *args]
        pipes = {"stdout": subprocess.PIPE, "stderr": subprocess.STDOUT}
        return subprocess.Popen(command, env=env, text=True, start_new_session=True, **pipes)

    def install(self, version: str, *args: str) -> tuple[int, str]:
        process = self.start(version, *args)
        # A started app has the output of `open`, not this pipe, so this ends with the installer.
        out = process.communicate(timeout=60)[0]
        return process.returncode, out

    def running(self, folder: Path) -> list[int]:
        """The programs that run from `folder`."""
        lines = subprocess.check_output(["ps", "-axo", "pid=,comm="], text=True).splitlines()
        found = (line.split(None, 1) for line in lines)
        return [int(pid) for pid, path in found if path.startswith(f"{folder}/")]

    def apps(self) -> list[int]:
        return self.running(self.app)

    def wait_for_apps(self, count: int) -> list[int]:
        deadline = time.monotonic() + 5
        while len(self.apps()) != count and time.monotonic() < deadline:
            time.sleep(0.05)
        assert len(self.apps()) == count, self.apps()
        return self.apps()

    def version(self) -> str:
        """The one version that is installed, app and command alike."""
        subprocess.run(["codesign", "--verify", "--deep", "--strict", self.app], check=True)
        app = (self.app / "Contents/MacOS/shelf-desktop").read_bytes()
        version = "one" if b"%s one" in app else "two"
        command = subprocess.check_output([self.command], env=self.env, text=True).strip()
        assert command == version, f"the app is {version} and the command is {command}"
        return version

    def left_behind(self) -> list[str]:
        folders = (self.app.parent, self.command.parent)
        return [p.name for folder in folders for p in folder.iterdir() if p.name[0] == "."]


def replaces_everything_that_runs(home: Home) -> None:
    # As older installers left it: a copy of the command, not a link into the app.
    home.command.write_bytes((home.root / "one/release/shelf").read_bytes())
    home.command.chmod(0o755)
    code, out = home.install("one", "--open")
    assert code == 0, out
    old = home.wait_for_apps(1)
    assert home.version() == "one"

    watch = subprocess.Popen([home.command, "watch"], env=home.env, stdout=subprocess.DEVNULL)
    time.sleep(0.3)
    code, out = home.install("two")
    assert code == 0, out
    assert home.wait_for_apps(1) != old
    assert watch.wait(timeout=5) == -signal.SIGTERM
    assert re.search(r"Stopped these.*\n.*shelf watch", out), out
    assert home.version() == "two"
    # The old one quit by itself, and only then did the new one start.
    time.sleep(0.5)  # The new one is running. Give it time to say so.
    log = home.log.read_text().split("\n")
    assert log == ["start one", "asked one", "quit one", "start two", ""], log
    assert home.left_behind() == []


def replaces_nothing_when_the_app_will_not_quit(home: Home) -> None:
    home.env["DUMMY_REFUSES"] = "1"
    assert home.install("one", "--open")[0] == 0
    old = home.wait_for_apps(1)
    code, out = home.install("two")
    assert code != 0 and "Nothing was replaced" in out and str(old[0]) in out, out
    assert "asked to quit and has not" in out, out
    assert home.apps() == old
    assert home.version() == "one"
    assert home.left_behind() == []


def says_what_it_stopped_when_it_refuses(home: Home) -> None:
    assert home.install("one", "--open")[0] == 0
    home.wait_for_apps(1)
    # Not even being unable to clean up may keep the app from opening again.
    (home.root / "bin/rm").write_text("#!/bin/sh\nexit 1\n")
    (home.root / "bin/rm").chmod(0o755)
    # Starts again as soon as it is stopped, as whatever runs `shelf mcp serve` may do.
    again = f'while :; do "{home.command}" watch; done'
    quiet = {"stdout": subprocess.DEVNULL, "stderr": subprocess.DEVNULL}
    loop = subprocess.Popen(["/bin/sh", "-c", again], env=home.env, start_new_session=True, **quiet)
    try:
        time.sleep(0.3)
        code, out = home.install("two")
    finally:
        os.killpg(loop.pid, signal.SIGKILL)
        loop.wait()
    assert code != 0 and "Nothing was replaced" in out, out
    assert len(re.findall(r"Stopped these.*\n.*shelf watch\n", out)) == 1, out
    assert out.count("shelf watch") <= 2, out  # Stopped, and running again.
    home.wait_for_apps(1)
    assert home.version() == "one"


def opens_the_app_again_when_interrupted_while_it_quits(home: Home) -> None:
    assert home.install("one", "--open")[0] == 0
    old = home.wait_for_apps(1)
    process = home.start("two")
    deadline = time.monotonic() + 20
    # The app takes 0.8 s to quit, from this moment.
    while "asked one" not in home.log.read_text() and time.monotonic() < deadline:
        time.sleep(0.02)
    assert home.apps() == old
    os.killpg(process.pid, signal.SIGINT)
    out = process.communicate(timeout=20)[0]
    assert process.returncode != 0, out
    assert home.wait_for_apps(1) != old
    assert home.version() == "one"
    assert home.left_behind() == []


def is_whole_when_killed_at_any_moment(home: Home) -> None:
    assert home.install("one")[0] == 0
    started = time.monotonic()
    assert home.install("two")[0] == 0
    took = time.monotonic() - started
    seen = set()
    moments = 24
    for moment in range(moments):
        target = "one" if home.version() == "two" else "two"
        process = home.start(target)
        time.sleep(took * 1.1 * moment / moments)
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass  # It had already ended.
        process.communicate()
        seen.add(home.version() == target)
    assert seen == {True, False}, "every kill came too early or too late to say anything"
    assert home.install("two")[0] == 0
    assert home.version() == "two"


def main() -> int:
    if sys.platform != "darwin":
        print("test-install-macos.py only runs on macOS.", file=sys.stderr)
        return 1
    failed = 0
    for test in (
        replaces_everything_that_runs,
        replaces_nothing_when_the_app_will_not_quit,
        says_what_it_stopped_when_it_refuses,
        opens_the_app_again_when_interrupted_while_it_quits,
        is_whole_when_killed_at_any_moment,
    ):
        with tempfile.TemporaryDirectory(prefix="shelf-install-test-") as folder:
            home = Home(Path(folder).resolve())
            try:
                test(home)
                print(f"ok      {test.__name__}")
            except (AssertionError, subprocess.SubprocessError) as err:
                failed += 1
                print(f"FAILED  {test.__name__}: {err!r}")
                traceback.print_tb(err.__traceback__)
            finally:
                for pid in home.running(home.root):
                    os.kill(pid, signal.SIGKILL)
    return min(failed, 1)


if __name__ == "__main__":
    sys.exit(main())
