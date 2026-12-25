#!/usr/bin/env -S uv run --quiet --script
# /// script
# requires-python = ">=3.12"
# dependencies = ["pillow>=11"]
# ///
"""Look at every scene Shelf can draw, at every size, and fail on what a machine can see is wrong.

    polish.py --bin target/release/shelf-desktop --out target/polish [--scene NAME ...]
    polish.py --self-test

Scenes come from the binary (`--list-scenes`). Each is drawn by Rune with no window, at 900, 1440
and 3440 wide, light and dark, with text at 100, 150 and 200%, and once more with Increase Contrast.
Rune's inspector (`--inspect-socket stdin`) gives the element tree, the accessibility tree and its
own `a11y.audit`. This adds only what Rune does not judge.

Writes `sheet.png`, everything on one page with failures marked, and `findings.json`.
"""

from __future__ import annotations

import argparse
import collections
import concurrent.futures
import copy
import json
import pathlib
import re
import subprocess
import sys

WIDTHS = (900, 1440, 3440)
THEMES = ("light", "dark")
SCALES = (1.0, 1.5, 2.0)
TEXT_CONTRAST = 4.5
LARGE_CONTRAST = 3.0
FAILING = {
    "contrast": "text too faint for what is behind it",
    "cut": "text clipped, or its last line cut through",
    "too-wide": "content runs out of its box (Rune's own warning)",
    "off-screen": "a control past the edge of the window",
    "overlap": "two controls, or two texts, on top of each other",
    "text-size": "larger text setting changes nothing",
    "more-contrast": "Increase Contrast changes nothing",
    "selection": "clips are listed and none is announced as selected",
    "unlabelled": "a control with no name",
}
NOTED = {
    "small-target": "hit area under 24 points",
    "focus-role-mismatch": "can be clicked but not reached from the keyboard",
    "unnamed-image": "a picture with no name",
    "label-in-name-mismatch": "its spoken name leaves out the words on it",
    "duplicate-sibling-name": "neighbours with the same name",
    "dangling-controls": "says it controls something that is not there",
}
"""From Rune's audit. Shown, not failed on."""


# --- rules: a state in, findings out ------------------------------------------------------------


def rgba(text: str) -> tuple[float, float, float, float]:
    """Display values, which is what both Rune and the system blend. Measured from its pixels."""
    return tuple(int(text[i : i + 2], 16) / 255 for i in (1, 3, 5, 7))


def over(top, under):
    """Lays a colour over a layer whose own colour is already multiplied by its strength."""
    a = top[3]
    return (*(t * a + u * (1 - a) for t, u in zip(top[:3], under[:3])), a + under[3] * (1 - a))


def on_desktop(window, desktop: float):
    """What the window shows over a plain desktop of brightness `desktop`."""
    return [c + (1 - window[3]) * desktop for c in window[:3]]


def light(shown):
    """The light those display values give off."""
    return [c / 12.92 if c <= 0.04045 else ((c + 0.055) / 1.055) ** 2.4 for c in shown]


def contrast(one, two) -> float:
    lum = [0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2] for c in (light(one), light(two))]
    return (max(lum) + 0.05) / (min(lum) + 0.05)


def ancestors(path: str) -> list[str]:
    """Outermost first, without the element itself."""
    parts = path.split("/")
    return ["/".join(parts[:n]) for n in range(1, len(parts))]


def meet(a, b):
    """The rectangle two rectangles share, `[x, y, w, h]`, or None."""
    x, y = max(a[0], b[0]), max(a[1], b[1])
    w, h = min(a[0] + a[2], b[0] + b[2]) - x, min(a[1] + a[3], b[1] + b[3]) - y
    return [x, y, w, h] if w > 0 and h > 0 else None


class State:
    """One scene at one size, as Rune describes it."""

    def __init__(self, tree: dict, picture=None):
        self.picture = picture
        self.width, self.height = tree["viewport"]
        self.window = [0, 0, self.width, self.height]
        self.elements = {e["path"]: e for e in tree["elements"]}
        self.warnings = tree.get("warnings", [])
        # A sheet drawn over the whole window dims what was drawn before it, which is not then read.
        self.sheets = [
            at
            for at, e in enumerate(tree["elements"])
            if e["rect"][2] >= self.width - 1
            and e["rect"][3] >= self.height - 1
            and int(e["fill"][7:9], 16) > 40
            and e["path"].count("/") > 0
        ]
        # What is drawn over the rest without dimming it. Its letters are not those of the text below.
        self.menus = [
            (e["path"], e["rect"]) for e in tree["elements"] if e.get("role") == "menu"
        ]
        self.nodes: list[tuple[dict, list[dict]]] = []
        self._walk(tree["accessibility"], [])
        self.scrolling = {
            n.get("key"): n for n, _ in self.nodes if self.scrolls(n) and n.get("key")
        }

    def _walk(self, node: dict, above: list[dict]) -> None:
        self.nodes.append((node, above))
        for child in node.get("children", []):
            self._walk(child, [*above, node])

    @staticmethod
    def scrolls(node: dict) -> bool:
        return "set-scroll-offset" in (node.get("actions") or [])

    @staticmethod
    def clickable(node: dict) -> bool:
        return "click" in (node.get("actions") or [])

    def ink_of(self, element: dict, x: float, y: float, w: float, h: float) -> bool:
        """Whether this element's letters reach this sliver, going by the parts no menu covers."""
        for path, menu in self.menus:
            hidden = None if element["path"].startswith(path + "/") else meet([x, y, w, h], menu)
            if hidden:
                left, top, wide, high = hidden
                parts = (
                    [x, y, w, top - y],
                    [x, top + high, w, y + h - top - high],
                    [x, y, left - x, h],
                    [left + wide, y, x + w - left - wide, h],
                )
                return any(self.ink_at(*part) for part in parts if part[2] > 0 and part[3] > 0)
        return self.ink_at(x, y, w, h)

    def ink_at(self, x: float, y: float, w: float, h: float) -> bool:
        """Whether letters reach this sliver. Text that fades out before the edge, or loses only the
        gap under its last line, is not cut. Letters step sharply from one pixel to the next, which
        neither a flat colour nor a fade does."""
        if self.picture is None:
            return True
        box = (max(0, round(x)), max(0, round(y)), round(x + w), round(y + h))
        box = (*box[:2], min(box[2], self.picture.width), min(box[3], self.picture.height))
        if box[0] >= box[2] or box[1] >= box[3]:
            return False
        sliver = self.picture.crop(box)
        if box[3] - box[1] > box[2] - box[0]:
            sliver = sliver.transpose(2)  # a tall one is read down, not across
        wide, pixels = sliver.width, sliver.tobytes()
        rows = [pixels[at : at + wide] for at in range(0, len(pixels), wide)]
        return any(abs(a - b) > 40 for row in rows for a, b in zip(row, row[1:]))

    def opacity(self, element: dict) -> float:
        chain = [self.elements[p] for p in ancestors(element["path"]) if p in self.elements]
        amount = 1.0
        for e in [*chain, element]:
            amount *= e["opacity"] * e.get("layerOpacity", 1.0)
        return amount

    def texts(self):
        """Every piece of text a person can see any of, with the part of it that shows."""
        for at, e in enumerate(self.elements.values()):
            if not (e.get("text") or "").strip() or e.get("role") == "textbox":
                continue
            if any(at < sheet_at for sheet_at in self.sheets):
                continue
            if self.opacity(e) < 0.02 or e.get("inert"):
                continue
            seen, scrolled = e.get("inkBounds") or e["rect"], False
            for path in ancestors(e["path"]):
                box = self.elements.get(path)
                if seen and box and box.get("clips"):
                    seen = meet(seen, box["rect"])
                    scrolled |= box.get("key") in self.scrolling
            seen = seen and meet(seen, self.window)
            if seen:
                yield e, seen, scrolled


def short(e: dict) -> str:
    words = " ".join((e.get("text") or e.get("name") or e.get("key") or "").split())
    return repr(words[:32] + ("…" if len(words) > 32 else ""))


def check_contrast(state: State):
    for e, _, _ in state.texts():
        behind = [e2 for p in ancestors(e["path"]) if (e2 := state.elements.get(p))]
        style = e["textStyle"]
        words = any(c.isalnum() for c in e["text"])
        large = style["size"] >= 18 or (style["size"] >= 14 and style["weight"] >= 700)
        needed = TEXT_CONTRAST if words and not large else LARGE_CONTRAST
        ground = (0.0, 0.0, 0.0, 0.0)
        for box in behind:
            fill = rgba(box["fill"])
            ground = over((*fill[:3], fill[3] * box["opacity"]), ground)
        ink = rgba(e["color"])
        ink = over((*ink[:3], ink[3] * state.opacity(e)), ground)
        # The panel lets some of the desktop through. What is there may be white or black.
        worst = min(
            (contrast(on_desktop(ink, shade), on_desktop(ground, shade)), name)
            for shade, name in ((1.0, "white"), (0.0, "black"))
        )
        if worst[0] < needed - 0.005:
            yield "contrast", f"{short(e)} {worst[0]:.2f}:1 over a {worst[1]} desktop, needs {needed}:1"


def check_cut(state: State):
    for e, seen, _ in state.texts():
        x, y, w, h = e.get("inkBounds") or e["rect"]
        # Where something other than a scroll view stops this text. What a scroll view hides can be
        # scrolled to, but only the way it scrolls: a strip that moves sideways may not cut at its foot.
        edges, scrolled = [state.window], False
        across = down = False
        for path in ancestors(e["path"]):
            box = state.elements.get(path)
            if not (box and box.get("clips")):
                continue
            node = state.scrolling.get(box.get("key"))
            if node:
                scrolled = True
                if not tall(node):
                    edges.append([-1e6, box["rect"][1], 2e6, box["rect"][3]])
            else:
                edges.append(box["rect"])
        for left, top, wide, high in edges[1:] if scrolled else edges:
            right, bottom = left + wide, top + high
            if x < left - 1:
                across |= state.ink_of(e, left, seen[1], 2, seen[3])
            if x + w > right + 1:
                across |= state.ink_of(e, right - 2, seen[1], 2, seen[3])
            if y < top - 1:
                down |= state.ink_of(e, seen[0], top, seen[2], 2)
            if y + h > bottom + 1:
                down |= state.ink_of(e, seen[0], bottom - 2, seen[2], 2)
        if across or down:
            yield "cut", f"{short(e)} {'cut at the side' if across else 'cut through a line'}"


def tall(node: dict) -> bool:
    """Whether what a scroll view holds is taller than the view."""
    bottom = node["bounds"][1] + node["bounds"][3]
    return any(c["bounds"][1] + c["bounds"][3] > bottom + 1 for c in node.get("children", []))


def check_controls(state: State):
    controls = []
    for node, above in state.nodes:
        if not state.clickable(node):
            continue
        name = (node.get("name") or "").strip()
        if not name:
            yield "unlabelled", f"{node['role']} {node.get('key') or 'without a key'}"
        x, y, w, h = node["bounds"]
        scrolled = any(state.scrolls(a) for a in above)
        if not scrolled and (
            x < -1 or y < -1 or x + w > state.width + 1 or y + h > state.height + 1
        ):
            yield "off-screen", f"{short(node)} ends at {x + w:.0f}, {y + h:.0f}"
        seen = [x, y, w, h]
        for box in above:
            if state.scrolls(box):
                seen = seen and meet(seen, box["bounds"])
        if seen:
            controls.append((node, above, seen))
    for i, (one, above_one, a) in enumerate(controls):
        for two, above_two, b in controls[i + 1 :]:
            if any(n is one for n in above_two) or any(n is two for n in above_one):
                continue
            # A sheet to click away from covers everything on purpose, and what it covers.
            if any(c[2] >= state.width - 1 and c[3] >= state.height - 1 for c in (a, b)):
                continue
            if above_one[:3][-1] is not above_two[:3][-1]:
                continue
            shared = meet(a, b)
            if shared and shared[2] > 1.5 and shared[3] > 1.5:
                yield "overlap", f"{short(one)} and {short(two)}"


def check_text_overlap(state: State):
    families = collections.defaultdict(list)
    for e, seen, _ in state.texts():
        families["/".join(e["path"].split("/")[:-1])].append((e, seen))
    for family in families.values():
        for i, (one, a) in enumerate(family):
            for two, b in family[i + 1 :]:
                shared = meet(a, b)
                if shared and shared[2] > 2 and shared[3] > 3:
                    yield "overlap", f"{short(one)} and {short(two)}"


def check_selection(state: State):
    lists = [n for n, _ in state.nodes if state.scrolls(n)]
    for box in lists:
        inside = [n for n, above in state.nodes if any(a is box for a in above)]
        clips = [n for n in inside if re.fullmatch(r"[0-9a-f-]{36}", n.get("key") or "")]
        if clips and not any("selected" in (n.get("states") or []) for n in inside):
            yield "selection", f"{len(clips)} clips in {box.get('key') or box['role']}"


def check_state(tree: dict, audit: list[dict], picture=None) -> list[tuple[str, str]]:
    state = State(tree, picture)
    found = []
    for rule in (
        check_contrast,
        check_cut,
        check_controls,
        check_text_overlap,
        check_selection,
    ):
        found.extend(rule(state))
    found.extend(("too-wide", w.removeprefix("overflow: ")) for w in state.warnings)
    nameless = " ".join(detail for rule, detail in found if rule == "unlabelled")
    for issue in audit:
        rule = "unlabelled" if issue["rule"] == "unnamed-control" else issue["rule"]
        if rule == "unlabelled" and issue["key"] and issue["key"] in nameless:
            continue
        if rule in NOTED or rule in FAILING:
            found.append((rule, f"{issue['role']} {issue['key'] or ''} {issue['detail']}".strip()))
    return list(dict.fromkeys(found))


def looks(tree: dict, *fields: str) -> list:
    """What a setting is expected to change, for every element in order."""
    return [
        (e["path"], *(e.get(f) for f in fields), (e.get("textStyle") or {}).get("size"))
        for e in tree["elements"]
    ]


def check_settings(trees: dict) -> list[tuple[str, str]]:
    """`trees` maps a name to a tree: `normal`, `larger`, `largest` and `contrast`."""
    found = []
    has_text = any((e.get("text") or "").strip() for e in trees["normal"]["elements"])
    if not has_text:
        return found
    sizes = [
        {e["path"]: e["textStyle"]["size"] for e in trees[name]["elements"] if e.get("textStyle")}
        for name in ("normal", "larger", "largest")
    ]
    # Fewer clips fit when text is larger, so only what is in all three is compared.
    shared = sizes[0].keys() & sizes[1].keys() & sizes[2].keys()
    if not all(sizes[0][p] < sizes[1][p] < sizes[2][p] for p in shared):
        found.append(("text-size", "some or all text is the same size at 100, 150 and 200%"))
    colours = ("fill", "borderColor", "color")
    if looks(trees["normal"], *colours) == looks(trees["contrast"], *colours):
        found.append(("more-contrast", "every colour stays the same"))
    return found


# --- drawing ------------------------------------------------------------------------------------


class Drawn:
    """One scene in one process, resized and restyled through Rune's inspector."""

    def __init__(self, binary: pathlib.Path, scene: str, out: pathlib.Path):
        self.child = subprocess.Popen(
            [binary, "--inspect-socket", "stdin", "--realtime", "--scene", scene, "--scale", "1"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            # Rune only writes pictures under the folder it runs in.
            cwd=out,
        )
        self.asked = 0

    def ask(self, method: str, **params) -> dict:
        self.asked += 1
        question = {"jsonrpc": "2.0", "id": self.asked, "method": method, "params": params}
        self.child.stdin.write(json.dumps(question) + "\n")
        self.child.stdin.flush()
        while line := self.child.stdout.readline():
            if not line.startswith("{"):
                continue
            answer = json.loads(line)
            if answer.get("id") == self.asked:
                if "error" in answer:
                    raise RuntimeError(f"{method}: {answer['error']['message']}")
                return answer["result"]
        raise RuntimeError(f"{method}: the app stopped")

    def tree(self) -> dict:
        answer = self.ask("tree")
        return answer.get("tree", answer)

    def close(self) -> None:
        self.child.kill()
        self.child.wait()


def grey(png: pathlib.Path):
    from PIL import Image

    with Image.open(png) as picture:
        return picture.convert("L")


def draw_scene(binary: pathlib.Path, scene: str, out: pathlib.Path) -> list[dict]:
    """Every size and theme of one scene: `{scene, width, theme, scale, png, found}`."""
    states = []
    drawn = Drawn(binary, scene, out)
    try:
        viewport = drawn.tree()["viewport"]
        initial_width, height = int(round(viewport[0])), viewport[1]
        widths = (initial_width,) if initial_width < min(WIDTHS) else WIDTHS
        for theme in THEMES:
            for width in widths:
                trees = {}
                for scale, name in zip(SCALES, ("normal", "larger", "largest")):
                    drawn.ask("window.resize", width=width, height=height)
                    drawn.ask(
                        "window.appearance",
                        scheme=theme,
                        textScale=scale,
                        increaseContrast=False,
                    )
                    drawn.ask("wait", idle=True, timeout=5)
                    tree = trees[name] = drawn.tree()
                    audit = drawn.ask("a11y.audit")["issues"]
                    png = out / f"{scene}-{width}-{theme}-{int(scale * 100)}.png"
                    drawn.ask("snap", path=str(png))
                    states.append(
                        {
                            "scene": scene,
                            "width": width,
                            "theme": theme,
                            "scale": scale,
                            "png": png,
                            "found": check_state(tree, audit, grey(png)),
                        }
                    )
                drawn.ask("window.appearance", textScale=1.0, increaseContrast=True)
                drawn.ask("wait", idle=True, timeout=5)
                trees["contrast"] = drawn.tree()
                states[-len(SCALES)]["found"] += check_settings(trees)
    finally:
        drawn.close()
    return states


def sheet(states: list[dict], path: pathlib.Path) -> None:
    """All of it on one page. A red edge means something on it failed."""
    from PIL import Image, ImageDraw, ImageFont

    zoom, gap, head = 0.3, 10, 20
    font, small = ImageFont.load_default(15), ImageFont.load_default(11)
    scenes = list(dict.fromkeys(s["scene"] for s in states))
    tallest = 0
    small_pictures = {}
    for s in states:
        with Image.open(s["png"]) as picture:
            size = (round(picture.width * zoom), round(picture.height * zoom))
            small_pictures[id(s)] = picture.convert("RGB").resize(size, Image.Resampling.LANCZOS)
            tallest = max(tallest, size[1])
    lefts = [gap]
    for width in WIDTHS:
        lefts.append(lefts[-1] + round(width * zoom) + gap)
    row = tallest + 14 + gap
    block = head + row * len(THEMES) * len(SCALES) + gap
    across = 2 if len(scenes) > 4 else 1
    down = -(-len(scenes) // across)
    page = Image.new("RGB", (lefts[-1] * across, block * down + gap), "#808080")
    pen = ImageDraw.Draw(page)
    for at, scene in enumerate(scenes):
        x0, y0 = lefts[-1] * (at % across), gap + block * (at // across)
        pen.text((x0 + gap, y0), scene, "white", font)
        for s in (s for s in states if s["scene"] == scene):
            line = THEMES.index(s["theme"]) * len(SCALES) + SCALES.index(s["scale"])
            col = WIDTHS.index(s["width"]) if s["width"] in WIDTHS else 0
            x, y = x0 + lefts[col], y0 + head + row * line
            failed = sorted({rule for rule, _ in s["found"] if rule in FAILING})
            label = f"{s['width']} {s['theme']} {int(s['scale'] * 100)}%  {', '.join(failed)}"
            picture = small_pictures[id(s)]
            while len(label) > 2 and small.getlength(label) > picture.width:
                label = label[:-2].rstrip(", …") + "…"
            pen.text((x, y - 1), label, "#ffd0d0" if failed else "#d0ffd0", small)
            if failed:
                pen.rectangle((x - 2, y + 12, x + picture.width + 1, y + 15 + picture.height), "red")
            page.paste(picture, (x, y + 14))
    page.save(path)


def report(states: list[dict]) -> int:
    """Prints each finding once, with how many of the drawings show it. Returns how many fail."""
    where = collections.defaultdict(list)
    for s in states:
        for rule, detail in s["found"]:
            # Numbers move with size. The same words in the same scene are one finding.
            key = (rule, s["scene"], re.sub(r" [\d.]+:1.*| ends at .*|[\d.]+pt.*| of .*|^\d+ clips ", "", detail))
            where[key].append((s, detail))
    failing = 0
    for rule, meaning in (FAILING | NOTED).items():
        mine = {k: v for k, v in where.items() if k[0] == rule}
        if not mine:
            continue
        kind = "FAIL" if rule in FAILING else "note"
        print(f"\n{kind} {rule}: {meaning}")
        failing += len(mine) if rule in FAILING else 0
        for (_, scene, _), seen in sorted(mine.items(), key=lambda kv: -len(kv[1]))[:12]:
            first, detail = seen[0]
            print(
                f"  {scene:14} {detail}  [{len(seen)} drawings, first {first['width']} "
                f"{first['theme']} {int(first['scale'] * 100)}%]"
            )
        if len(mine) > 12:
            print(f"  and {len(mine) - 12} more in findings.json")
    return failing


# --- itself -------------------------------------------------------------------------------------


def good_tree() -> dict:
    """A small, correct panel: a scrolling strip of two clips, one selected, and a button."""
    a, b = "019b50ba-99c8-7101-8101-010101010101", "019b50b8-6360-7202-8202-020202020202"

    def box(path, rect, **more):
        return {
            "path": path, "rect": rect, "opacity": 1.0, "layerOpacity": 1.0, "fill": "#00000000",
            "key": path.split("/")[-1], "role": "group", **more,
        }  # fmt: skip

    def words(path, rect, text, **more):
        style = {"size": 13.0, "weight": 400.0, "lineHeight": 18.0}
        return box(path, rect, text=text, color="#111111ff", textStyle=style, inkBounds=rect, **more)

    def node(role, bounds, *children, **more):
        return {"role": role, "bounds": bounds, "children": list(children), **more}

    press = ["click"]
    return {
        "viewport": [900.0, 364.0],
        "warnings": [],
        "elements": [
            box("root", [0, 0, 900, 364], fill="#ffffffff"),
            box("root/strip", [16, 56, 868, 248], clips=True),
            box(f"root/strip/{a}", [16, 56, 252, 244], clips=True),
            words(f"root/strip/{a}/#0", [26, 66, 200, 36], "two lines\nof text"),
            words(f"root/strip/{a}/#1", [26, 110, 60, 18], "Notes"),
            box(f"root/strip/{b}", [800, 56, 252, 244], clips=True),
            words(f"root/strip/{b}/#0", [810, 66, 200, 18], "peeks past the edge"),
            words("root/button/#0", [20, 12, 60, 18], "Settings"),
        ],
        "accessibility": node(
            "window", [0, 0, 900, 364],
            node(
                "group", [0, 0, 900, 364],
                node("button", [16, 8, 70, 28], name="Settings", key="button", actions=press),
                node("button", [96, 8, 70, 28], name="Help", key="help", actions=press),
                node(
                    "scroll-view", [16, 56, 868, 248],
                    node("button", [16, 56, 252, 244], name="Notes", key=a, actions=press, states=["selected"]),
                    node("button", [800, 56, 252, 244], name="Zed", key=b, actions=press),
                    key="strip", actions=["set-scroll-offset"], scroll=[0.0, 0.0, 0.0],
                ),
            ),
        ),
    }  # fmt: skip


def self_test() -> None:
    good = good_tree()
    assert check_state(good, []) == [], check_state(good, [])

    def planted(rule: str, plant) -> None:
        tree = copy.deepcopy(good)
        audit = plant(tree)
        rules = {r for r, _ in check_state(tree, audit or [])}
        assert rules == {rule}, f"planted {rule}, found {rules or 'nothing'}"

    controls = lambda t: t["accessibility"]["children"][0]["children"]  # noqa: E731
    planted("contrast", lambda t: t["elements"][3].update(color="#999999ff"))
    planted("contrast", lambda t: t["elements"][0].update(fill="#ffffff30"))
    planted("contrast", lambda t: t["elements"][7].update(opacity=0.5))
    planted("cut", lambda t: t["elements"][2].update(rect=[16, 56, 252, 36]))
    planted("cut", lambda t: t["elements"][3].update(inkBounds=[26, 66, 400, 36]))
    planted("cut", lambda t: t["elements"][7].update(inkBounds=[20, 354, 60, 18]))
    planted("off-screen", lambda t: controls(t)[0].update(bounds=[874, 8, 67, 28]))
    planted("overlap", lambda t: controls(t)[0].update(bounds=[90, 8, 70, 28]))
    planted("overlap", lambda t: t["elements"][4].update(inkBounds=[26, 90, 60, 18]))
    planted("selection", lambda t: controls(t)[2]["children"][0].update(states=[]))
    planted("unlabelled", lambda t: controls(t)[1].update(name=" "))
    planted("too-wide", lambda t: t["warnings"].append("overflow: root/button 58.0pt past"))
    planted(
        "unlabelled",
        lambda t: [{"rule": "unnamed-control", "role": "button", "key": "x", "detail": ""}],
    )
    planted(
        "small-target",
        lambda t: [{"rule": "small-target", "role": "button", "key": "x", "detail": ""}],
    )

    class Blank:
        """A picture with nothing drawn at any edge, as when text fades out before it."""

        width, height = 900, 364
        crop = lambda self, box: self  # noqa: E731
        transpose = lambda self, how: self  # noqa: E731
        tobytes = lambda self: bytes(at // 8 for at in range(900))  # noqa: E731

    faded = copy.deepcopy(good)
    faded["elements"][2].update(rect=[16, 56, 252, 36])
    assert check_state(faded, [], Blank()) == []

    # Text cut under a menu is the menu's business, and text cut beside it is not.
    for menu, expected in (([10, 80, 300, 60], set()), ([100, 80, 300, 60], {"cut"})):
        covered = copy.deepcopy(good)
        covered["elements"][2].update(rect=[16, 56, 252, 36])
        above = {**covered["elements"][0], "path": "root/menu", "rect": menu, "role": "menu"}
        covered["elements"].append(above)
        assert {r for r, _ in check_state(covered, [])} == expected

    larger, largest, more = (copy.deepcopy(good) for _ in range(3))
    for tree, by in ((larger, 1.5), (largest, 2)):
        for e in tree["elements"]:
            if "textStyle" in e:
                e["textStyle"]["size"] *= by
    more["elements"][3]["color"] = "#000000ff"
    right = {"normal": good, "larger": larger, "largest": largest, "contrast": more}
    assert check_settings(right) == []
    assert [r for r, _ in check_settings(right | {"largest": larger})] == ["text-size"]
    assert [r for r, _ in check_settings(right | {"contrast": good})] == ["more-contrast"]
    print("polish: self-test ok, every planted fault found and nothing else")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--bin", type=pathlib.Path)
    parser.add_argument("--out", type=pathlib.Path, default=pathlib.Path("target/polish"))
    parser.add_argument("--scene", action="append")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return 0
    if not args.bin:
        parser.error("give --bin, a shelf-desktop with Rune's tooling")
    binary, out = args.bin.resolve(), args.out.resolve()
    listed = subprocess.run([binary, "--list-scenes"], capture_output=True, text=True, check=True)
    scenes = args.scene or listed.stdout.split()
    out.mkdir(parents=True, exist_ok=True)
    for old in out.glob("*.png"):
        old.unlink()
    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        states = [s for each in pool.map(lambda n: draw_scene(binary, n, out), scenes) for s in each]
    sheet(states, out / "sheet.png")
    for s in states:
        s["png"] = s["png"].name
    (out / "findings.json").write_text(json.dumps(states, indent=1, ensure_ascii=False))
    failing = report(states)
    print(f"\n{len(scenes)} scenes, {len(states)} drawings, {failing} failures. See {out}/sheet.png")
    return 1 if failing else 0


if __name__ == "__main__":
    sys.exit(main())
