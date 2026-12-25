#!/usr/bin/env python3
"""Measure one area of Shelf, compare builds, and keep the log.

    climb.py run AREA [--old DIR] [--new DIR] [--set tuning|held-out] [--rounds N]
    climb.py desktop AREA [--timings FILE] [--pid N]
    climb.py log AREA kept|thrown "why"     add the last run to perf/climb.jsonl
    climb.py keep AREA "why"                log it as kept and make it the new baseline

A build is a folder holding `shelf-climb` and `shelf`. Given two, or when the build behind the
baseline is still here (`target/climb/baseline`), rounds of old and new alternate, so whatever else
the machine is doing falls on both. Otherwise the saved numbers stand in, which is weaker, and it
says so.

Every round is a new process on a history that build made itself, and fails on a wrong answer.
"""

from __future__ import annotations

import argparse
import datetime
import hashlib
import json
import os
import pathlib
import platform
import random
import shutil
import statistics
import subprocess
import sys
import time

ROOT = pathlib.Path(__file__).resolve().parent.parent
WORK = ROOT / "target" / "climb"
BASELINE_BUILD = WORK / "baseline"
LOG = ROOT / "perf" / "climb.jsonl"
SECONDS = 50.0
"""A run stops starting rounds here, so all of it stays under a minute."""
DESKTOP_AIMS = {
    # The app stamps these itself: crates/shelf-desktop/src/timings.rs.
    "open": 20.0,
    "step": 10.0,
    "search-box": 10.0,
    "paste": 10.0,
    "capture-in-app": 10.0,
    "scroll": None,
    # These are read from outside, from the running process.
    "idle": 5.0,
    "footprint": 45.0,
}
STAMPED_AS = {"search-box": "search", "capture-in-app": "capture"}


# --- numbers -----------------------------------------------------------------------------------


def at_percent(samples: list[float], percent: float) -> float:
    """The smallest sample that at least `percent` of them do not exceed."""
    ordered = sorted(samples)
    rank = max(1, -(-len(ordered) * percent // 100))
    return ordered[int(rank) - 1]


def summary(rounds: list[list[float]], higher_is_better: bool) -> dict:
    samples = [x for one in rounds for x in one]
    medians = [statistics.median(one) for one in rounds]
    # For a speed, the slow end is the low end.
    slow = at_percent(samples, 1 if higher_is_better else 99)
    return {
        "min": min(samples),
        "median": statistics.median(samples),
        "p99": slow,
        "n": len(samples),
        "rounds": medians,
        "slow_rounds": [at_percent(one, 1 if higher_is_better else 99) for one in rounds],
    }


def noise(medians: list[float]) -> float:
    """How far rounds of one build stray from each other: half the middle spread, as a share."""
    if len(medians) < 3:
        return 0.0
    low, _, high = statistics.quantiles(medians, n=4)
    middle = statistics.median(medians)
    return (high - low) / 2 / middle if middle else 0.0


def interval(old: list[float], new: list[float]) -> tuple[float, float, float]:
    """new/old and its 99% interval, from resampling pairs of neighbouring rounds. A run makes ten or
    more of these judgements, so at 95% one of them would often be wrong by chance."""
    pairs = [n / o for o, n in zip(old, new) if o > 0]
    if not pairs:
        return 1.0, 1.0, 1.0
    dice = random.Random(0)
    draws = sorted(
        statistics.median(dice.choices(pairs, k=len(pairs))) for _ in range(2_000)
    )
    return statistics.median(pairs), draws[9], draws[1989]


def verdict(old: dict, new: dict, higher_is_better: bool, paired: bool) -> dict:
    """How the usual one changed, and how the slow ones did, which is what the plan's aims are about."""
    slow = [m | {"rounds": m["slow_rounds"], "median": m["p99"]} for m in (old, new)]
    return judge(old, new, higher_is_better, paired) | {
        f"slow_{k}": v for k, v in judge(*slow, higher_is_better, paired).items()
    }


def judge(old: dict, new: dict, higher_is_better: bool, paired: bool) -> dict:
    """Better or worse only when the change is outside what the builds do on their own."""
    band = max(noise(old["rounds"]), noise(new["rounds"]), 0.02)
    if paired:
        ratio, low, high = interval(old["rounds"], new["rounds"])
        moved = high < 1 or low > 1
    else:
        ratio = new["median"] / old["median"] if old["median"] else 1.0
        # Another day, another load: ask for more than twice the band.
        band = max(2 * band, 0.10)
        moved = True
    if len(new["rounds"]) == 1 and new["n"] == 1:
        # A size, not a time: exact, so any change is real.
        band, moved = 0.0, ratio != 1
    if not moved or abs(ratio - 1) <= band:
        word = "same"
    else:
        word = "better" if (ratio > 1) == higher_is_better else "WORSE"
    return {"change": ratio - 1, "band": band, "verdict": word}


# --- running -----------------------------------------------------------------------------------


def machine() -> str:
    """Names the kind of machine, never the machine."""
    chip = platform.machine()
    if sys.platform == "darwin":
        chip = subprocess.run(
            ["sysctl", "-n", "machdep.cpu.brand_string"], capture_output=True, text=True
        ).stdout.strip()
    else:
        for line in pathlib.Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                chip = " ".join(line.split(":", 1)[1].split("w/")[0].split()[:5])
                break
    return f"{sys.platform} {chip}"


def baseline_file() -> pathlib.Path:
    return ROOT / "perf" / f"baseline-{sys.platform}.json"


def read_json(path: pathlib.Path) -> dict:
    return json.loads(path.read_text()) if path.exists() else {}


def commit() -> str:
    if named := os.environ.get("CLIMB_COMMIT"):
        return named
    git = lambda *words: subprocess.run(  # noqa: E731
        ["git", "-C", str(ROOT), *words], capture_output=True, text=True
    ).stdout.strip()
    dirty = git("status", "--porcelain", "--", "crates", "Cargo.toml", "Cargo.lock")
    return (git("rev-parse", "--short=10", "HEAD") or "unknown") + ("+edits" if dirty else "")


def call(*words: object) -> str:
    done = subprocess.run([str(w) for w in words], capture_output=True, text=True)
    if done.returncode:
        raise SystemExit(done.stderr.strip() or f"{words[0]} failed")
    return done.stdout


def history(build: pathlib.Path, which: str) -> pathlib.Path:
    """The made-up history as this very build stores it. Made once for each build."""
    tool = build / "shelf-climb"
    stamp = hashlib.blake2b(tool.read_bytes(), digest_size=8).hexdigest()
    place = WORK / "history" / f"{which}-{stamp}"
    if not (place / "ready").exists():
        shutil.rmtree(place, ignore_errors=True)
        others = sorted(
            (WORK / "history").glob(f"{which}-*"), key=lambda p: p.stat().st_mtime
        )
        for stale in others[:-2]:
            shutil.rmtree(stale, ignore_errors=True)
        place.mkdir(parents=True)
        call(tool, "build", place, which)
        (place / "ready").touch()
    return place


def one_round(build: pathlib.Path, area: str, which: str) -> dict:
    scratch = WORK / f"scratch-{os.getpid()}"
    shutil.rmtree(scratch, ignore_errors=True)
    scratch.mkdir(parents=True)
    try:
        return json.loads(
            call(build / "shelf-climb", "sample", area, history(build, which), which, scratch)
        )
    finally:
        shutil.rmtree(scratch, ignore_errors=True)


def measure(area: str, builds: list[pathlib.Path], which: str, most: int) -> tuple[list, list]:
    """Rounds for each build, taking turns: old new, new old, old new."""
    for build in builds:
        history(build, which)
    rounds: list[list[dict]] = [[] for _ in builds]
    loads = [os.getloadavg()[0]]
    started = time.monotonic()
    while len(rounds[0]) < most:
        turn = list(range(len(builds)))
        if len(rounds[0]) % 2:
            turn.reverse()
        for which_build in turn:
            rounds[which_build].append(one_round(builds[which_build], area, which))
        loads.append(os.getloadavg()[0])
        spent = time.monotonic() - started
        if spent + spent / len(rounds[0]) > SECONDS or area == "size":
            break
    return rounds, loads


def collect(rounds: list[dict]) -> dict:
    out = {}
    for name, first in rounds[0]["metrics"].items():
        out[name] = {
            "unit": first["unit"],
            "aim": first["aim"],
            "higher_is_better": first["higher_is_better"],
            **summary(
                [one["metrics"][name]["samples"] for one in rounds], first["higher_is_better"]
            ),
        }
    return out


def show(result: dict) -> None:
    old_from = result["compared_with"]
    print(
        f"{result['area']} on {result['machine']}, {result['set']}, "
        f"{result['rounds']} rounds, load {result['load'][0]:.1f} to {result['load'][1]:.1f}, "
        f"{result['answers_checked']} answers checked"
    )
    print(f"compared with {old_from}" if old_from else "nothing to compare with yet")
    head = f"{'':28}{'min':>10}{'median':>10}{'p99':>10}{'aim':>8}  {'n':>5}"
    print(head + ("  change (noise): usual | slow ones" if old_from else ""))
    for name, new in result["metrics"].items():
        aim = "" if new["aim"] is None else f"{new['aim']:g}"
        missed = new["aim"] is not None and new["p99"] > new["aim"]
        line = (
            f"{name:28}{new['min']:10.3f}{new['median']:10.3f}{new['p99']:10.3f}"
            f"{aim + ('!' if missed else ' '):>8}  {new['n']:5} {new['unit']}"
        )
        if "verdict" in new:
            for at in ("", "slow_"):
                change, band, word = (new[at + k] for k in ("change", "band", "verdict"))
                line += f"  {'| ' if at else ''}{change:+.0%} (±{band:.0%}) {word}"
        print(line)
    if result["load"][1] > (os.cpu_count() or 1) / 4:
        print("The machine was busy: trust an alternating comparison, not these times.")
    if any("WORSE" in (m.get("verdict"), m.get("slow_verdict")) for m in result["metrics"].values()):
        print("Something got worse: see WORSE above.")


def wakeups(pid: int) -> int:
    """Times the process has woken since it started."""
    if sys.platform == "darwin":
        # Each wake is a context switch. `idlew` counts only those that woke a whole core.
        for _ in range(10):
            out = call("top", "-l", "1", "-pid", pid, "-stats", "pid,csw")
            for row in (line.split() for line in out.splitlines()):
                if row[:1] == [str(pid)]:
                    return int(row[1].rstrip("+-"))
            # A busy Mac's `top` sometimes leaves out the only row it was asked for.
        raise SystemExit(f"no process {pid}")
    total = 0
    for task in pathlib.Path(f"/proc/{pid}/task").iterdir():
        for line in (task / "status").read_text().splitlines():
            if line.startswith("voluntary_ctxt_switches"):
                total += int(line.split()[1])
    return total


def footprint(pid: int) -> float:
    if sys.platform == "darwin":
        out = call("/usr/bin/footprint", "-f", "bytes", pid)
        return float(out.split("Footprint: ")[1].split()[0]) / 1024 / 1024
    rollup = pathlib.Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines()
    return sum(int(x.split()[1]) for x in rollup if x.startswith(("Anonymous:", "Swap:"))) / 1024


def desktop(args: argparse.Namespace) -> None:
    """An app area: what the running app stamped, or what the system says about its process."""
    loads = [os.getloadavg()[0]]
    if args.area in ("idle", "footprint"):
        if not args.pid:
            raise SystemExit("give --pid of a Shelf that has been hidden for a while")
        samples = []
        for _ in range(5):
            if args.area == "footprint":
                samples.append(footprint(args.pid))
                time.sleep(1)
            else:
                before, start = wakeups(args.pid), time.monotonic()
                time.sleep(6)
                gone = time.monotonic() - start
                samples.append((wakeups(args.pid) - before) / gone)
        unit = "MB" if args.area == "footprint" else "a second"
    else:
        if not args.timings:
            raise SystemExit("give --timings, the app's timings.json")
        samples = read_json(pathlib.Path(args.timings)).get(STAMPED_AS.get(args.area, args.area))
        if not samples:
            raise SystemExit(f"the app has stamped no {args.area} yet")
        unit = "ms"
    loads.append(os.getloadavg()[0])
    # Neighbouring stamps share whatever was going on, so tens of them make a round.
    size = max(1, len(samples) // 10)
    rounds = [samples[i : i + size] for i in range(0, len(samples) - size + 1, size)]
    metric = {
        "unit": unit,
        "aim": DESKTOP_AIMS[args.area],
        "higher_is_better": False,
        **summary(rounds, False),
    }
    saved = read_json(baseline_file()).get(args.area)
    if saved:
        metric |= verdict(saved["metrics"][args.area], metric, False, False)
    finish(args.area, "real use", {args.area: metric}, loads, len(rounds), 0,
           f"saved numbers from {saved['date']}" if saved else None)  # fmt: skip


def finish(area, which, metrics, loads, rounds, checked, compared_with) -> None:
    result = {
        "date": datetime.date.today().isoformat(),
        "commit": commit(),
        "machine": machine(),
        "area": area,
        "set": which,
        "rounds": rounds,
        "load": [round(min(loads), 1), round(max(loads), 1)],
        "answers_checked": checked,
        "compared_with": compared_with,
        "metrics": metrics,
    }
    save_last(result)
    show(result)


def run(args: argparse.Namespace) -> None:
    new_build = pathlib.Path(args.new).resolve()
    old_build = pathlib.Path(args.old).resolve() if args.old else None
    saved = read_json(baseline_file()).get(args.area)
    if old_build is None and (BASELINE_BUILD / args.area / "shelf-climb").exists():
        old_build = BASELINE_BUILD / args.area
    builds = [old_build, new_build] if old_build else [new_build]
    rounds, loads = measure(args.area, builds, args.set, args.rounds)
    new = collect(rounds[-1])
    old, compared_with = {}, None
    if old_build:
        old, compared_with = collect(rounds[0]), f"{old_build.name}, alternating"
    elif saved and args.set == "tuning":
        old = saved["metrics"]
        compared_with = (
            f"saved numbers from {saved['date']} at load {saved['load'][0]:.1f}: "
            "a weak comparison, so only large changes count"
        )
    for name, metric in new.items():
        if name in old:
            metric |= verdict(old[name], metric, metric["higher_is_better"], bool(old_build))
            metric["old_median"], metric["old_p99"] = old[name]["median"], old[name]["p99"]
    checked = sum(one["answers_checked"] for side in rounds for one in side)
    finish(args.area, args.set, new, loads, len(rounds[-1]), checked, compared_with)


def last_file(area: str) -> pathlib.Path:
    return WORK / f"last-{area}.json"


def save_last(result: dict) -> None:
    WORK.mkdir(parents=True, exist_ok=True)
    last_file(result["area"]).write_text(json.dumps(result))


# --- the log ----------------------------------------------------------------------------------


def rounded(value: object) -> object:
    if isinstance(value, float):
        return float(f"{value:.4g}")
    if isinstance(value, dict):
        return {k: rounded(v) for k, v in value.items() if k not in ("rounds", "slow_rounds", "aim")}
    return [rounded(v) for v in value] if isinstance(value, list) else value


def write_log(area: str, kept: bool, why: str) -> dict:
    last = read_json(last_file(area))
    if not last:
        raise SystemExit(f"nothing to log: run `make climb AREA={area}` first")
    if not why.strip() or "\n" in why:
        raise SystemExit('say why in one line: WHY="..."')
    entry = {
        k: last[k] for k in ("date", "commit", "machine", "area", "set", "load", "compared_with")
    }
    entry |= {"kept": kept, "why": why.strip()}
    entry["numbers"] = {name: rounded(metric) for name, metric in last["metrics"].items()}
    for metric in entry["numbers"].values():
        metric.pop("higher_is_better", None)
    with LOG.open("a") as log:
        log.write(json.dumps(entry, ensure_ascii=False) + "\n")
    print(f"logged as {'kept' if kept else 'thrown away'} in {LOG.relative_to(ROOT)}")
    return last


def keep(area: str, why: str, new: str) -> None:
    last = read_json(last_file(area))
    if last.get("set") == "held-out":
        raise SystemExit("the last run used the held-out history: run the tuning one, then keep")
    worse = [
        n
        for n, m in last.get("metrics", {}).items()
        if "WORSE" in (m.get("verdict"), m.get("slow_verdict"))
    ]
    if worse:
        print(f"note: keeping this although these got worse: {', '.join(worse)}")
    last = write_log(area, True, why)
    all_areas = read_json(baseline_file())
    kept = ("unit", "aim", "higher_is_better", "min", "median", "p99", "n", "rounds", "slow_rounds")
    all_areas[area] = {
        "date": last["date"],
        "commit": last["commit"],
        "machine": last["machine"],
        "load": last["load"],
        "metrics": {
            name: {k: rounded(metric[k]) for k in kept}
            for name, metric in last["metrics"].items()
        },
    }
    baseline_file().write_text(json.dumps(all_areas, indent=1, sort_keys=True) + "\n")
    build = pathlib.Path(new)
    if area not in DESKTOP_AIMS and (build / "shelf-climb").exists():
        place = BASELINE_BUILD / area
        place.mkdir(parents=True, exist_ok=True)
        for name in ("shelf-climb", "shelf"):
            shutil.copy2(build / name, place / name)
    print(f"baseline moved: {baseline_file().relative_to(ROOT)}")


# --- itself -----------------------------------------------------------------------------------


def self_test() -> None:
    dice = random.Random(1)
    # One slow afternoon falls on both builds, as alternating rounds make it.
    weather = [1 + 0.3 * (i % 3) for i in range(8)]
    rounds = lambda speed: [  # noqa: E731
        [w * speed * dice.uniform(0.97, 1.03) for _ in range(20)] for w in weather
    ]
    same = verdict(summary(rounds(5), False), summary(rounds(5), False), False, True)
    assert same["verdict"] == "same", same
    faster = verdict(summary(rounds(5), False), summary(rounds(2), False), False, True)
    assert faster["verdict"] == "better" and -0.65 < faster["change"] < -0.55, faster
    slower = verdict(summary(rounds(5), True), summary(rounds(2), True), True, True)
    assert slower["verdict"] == "WORSE", slower
    spiky = [one[:-1] + [one[-1] * 9] for one in rounds(5)]
    calmer = verdict(summary(spiky, False), summary(rounds(5), False), False, True)
    assert (calmer["verdict"], calmer["slow_verdict"]) == ("same", "better"), calmer
    small = verdict(summary(rounds(5), False), summary(rounds(4.95), False), False, True)
    assert small["verdict"] == "same", small
    exact = verdict(summary([[10.0]], False), summary([[10.1]], False), False, False)
    assert exact["verdict"] == "WORSE", exact
    assert at_percent([float(n) for n in range(1, 101)], 99) == 99.0
    assert at_percent([3.0, 1.0, 2.0], 99) == 3.0
    print("climb: self-test ok")


def main() -> None:
    if sys.argv[1:] == ["--self-test"]:
        return self_test()
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    does = parser.add_subparsers(dest="do", required=True)
    release = str(ROOT / "target" / "release")
    one = does.add_parser("run")
    one.add_argument("area")
    one.add_argument("--old")
    one.add_argument("--new", default=release)
    one.add_argument("--set", default="tuning", choices=["tuning", "held-out"])
    one.add_argument("--rounds", type=int, default=20)
    one = does.add_parser("desktop")
    one.add_argument("area", choices=list(DESKTOP_AIMS))
    one.add_argument("--timings")
    one.add_argument("--pid", type=int)
    for name in ("log", "keep"):
        one = does.add_parser(name)
        one.add_argument("area")
        if name == "log":
            one.add_argument("outcome", choices=["kept", "thrown"])
        else:
            one.add_argument("--new", default=release)
        one.add_argument("why")
    args = parser.parse_args()
    if args.do == "run":
        run(args)
    elif args.do == "desktop":
        desktop(args)
    elif args.do == "log":
        write_log(args.area, args.outcome == "kept", args.why)
    else:
        keep(args.area, args.why, args.new)


if __name__ == "__main__":
    main()
