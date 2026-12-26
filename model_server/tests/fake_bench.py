"""A stand-in for an episode of Realtime-Bench: the same MCP tools, with the same words, and some small games.

    python tests/fake_bench.py --gateway ws://127.0.0.1:7878 --game door --seed 3

plays one with the model behind that gateway, through ``examples/realtime_bench.py``,
to try both before a real episode. Standard library and Pillow only.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import io
import json
import logging
import math
import random
import sys
import threading
import time
from functools import lru_cache
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

SIZE = (1280, 720)
TOKEN = "0123abcd"
Box = tuple  # x1, y1, x2, y2


def inside(box: Box, x: float, y: float) -> bool:
    return box[0] <= x < box[2] and box[1] <= y < box[3]


@lru_cache
def font(size: int):
    return ImageFont.load_default(size)


class Pointer:
    """Where the pointer is: a click may come without a place of its own."""

    def __init__(self):
        self.at = (SIZE[0] / 2, SIZE[1] / 2)

    def clicks(self, action: dict) -> int:
        """Moves it; how many clicks with the left button that was."""
        if "x" in action:
            self.at = (action["x"], action["y"])
        if action.get("button", "left") != "left":
            return 0
        return {"click": 1, "double_click": 2, "triple_click": 3}.get(action["action"], 0)


class Buttons:
    """Click each green button while it is there, and never a red one."""

    goal = (
        "Coloured buttons appear on the grey screen one after another, each for a few seconds and each "
        "somewhere else. Click every green button once while it is there. Never click a red one. "
        "The game is won when three green buttons have been clicked."
    )
    seconds = 65.0
    half = (90, 45)

    def __init__(self, shown_s: float = 9.0, gap_s: float = 1.5):
        self.shown_s, self.period = shown_s, shown_s + gap_s
        self.gap_s = gap_s
        self.places = [
            ((300, 200), "green"), ((950, 520), "green"), ((640, 360), "red"),
            ((1000, 160), "green"), ((250, 560), "green"), ((640, 200), "green"),
        ]  # fmt: skip
        self.hit: set[int] = set()
        self.verdict: str | None = None
        self.log: list[tuple[float, str]] = []

    def button(self, t: float) -> int | None:
        i, within = divmod(t, self.period)
        return int(i) if i < len(self.places) and within >= self.gap_s and i not in self.hit else None

    def draw(self, t: float) -> Image.Image:
        image = Image.new("RGB", SIZE, (90, 90, 90))
        d = ImageDraw.Draw(image)
        d.text((560, 20), f"clicked: {len(self.hit)} of 3", fill="white")
        if (i := self.button(t)) is not None:
            (x, y), color = self.places[i]
            (w, h) = self.half
            d.rectangle((x - w, y - h, x + w, y + h), fill={"green": (0, 170, 0), "red": (210, 0, 0)}[color])
        return image

    def do(self, t: float, action: dict) -> None:
        if action["action"] not in ("click", "double_click", "triple_click") or "x" not in action:
            return
        i = self.button(t)
        if i is None:
            self.log.append((t, "clicked nothing"))
            return
        (x, y), color = self.places[i]
        if abs(action["x"] - x) > self.half[0] or abs(action["y"] - y) > self.half[1]:
            self.log.append((t, f"missed {color}"))
        elif color == "red":
            self.verdict = "lost"
        else:
            self.hit.add(i)
            self.log.append((t, "hit"))
            if len(self.hit) == 3:
                self.verdict = "won"

    def score(self) -> str:
        return f"{len(self.hit)} of 3 buttons"


class Door:
    """Wait for the right one of two doors, then press one button of 24 within 5 seconds."""

    goal = (
        "You run the sound desk of a play. The desk lists cues S1 to S24, each with its own GO button. When the "
        "STREET DOOR opens, press GO once on the cue that is then marked STANDBY, within 5 seconds of the opening. "
        "The standby cue may change before that. The kitchen door is not the street door. "
        "One GO only: a wrong, early or second one loses."
    )
    seconds = 30.0
    window_s = 5.0
    rows = [(250 + (n // 8) * 390, 190 + (n % 8) * 62) for n in range(24)]

    def __init__(self, seed: int = 0):
        r = random.Random(f"door {seed}")
        self.kitchen = k = r.uniform(6, 12), r.uniform(3, 5)  # opens at, for how long
        self.opens = sum(k) + r.uniform(1, 3)
        # The last change comes early enough to be noticed, and to a cue that was not standing by before.
        last = self.opens - r.uniform(3, 5)
        times = [0.0, *sorted(r.uniform(3, last - 2) for _ in range(r.randint(0, 2))), last]
        self.standby = list(zip(times, r.sample(range(24), len(times))))
        self.pointer = Pointer()
        self.verdict: str | None = None
        self.log: list[tuple[float, str]] = []
        self.reaction: float | None = None  # seconds from the opening to GO, less than 0 if that was early

    def stands_by(self, t: float) -> int:
        """The index of the cue: 0 for S1."""
        return [cue for since, cue in self.standby if since <= t][-1]

    @staticmethod
    def go(cue: int) -> Box:
        x, y = Door.rows[cue]
        return x + 100, y - 20, x + 170, y + 20

    def draw(self, t: float) -> Image.Image:
        image = Image.new("RGB", SIZE, (30, 34, 42))
        d = ImageDraw.Draw(image)
        opened, lasts = self.kitchen
        for x, name, is_open in (
            (250, "KITCHEN DOOR", opened <= t < opened + lasts),
            (800, "STREET DOOR", self.opens <= t < self.opens + self.window_s),
        ):
            d.rectangle((x - 180, 30, x + 180, 110), fill=(200, 160, 40) if is_open else (60, 60, 70))
            d.text((x - 165, 50), f"{name}: {'OPEN' if is_open else 'closed'}", font=font(22), fill="white")
        for cue, (x, y) in enumerate(self.rows):
            ready = cue == self.stands_by(t)
            d.rectangle((x - 180, y - 26, x + 180, y + 26), fill=(50, 60, 80))
            text = f"S{cue + 1}" + "  STANDBY" * ready
            d.text((x - 170, y - 13), text, font=font(22), fill=(255, 220, 90) if ready else "white")
            d.rectangle(self.go(cue), fill=(40, 120, 60))
            d.text((x + 115, y - 13), "GO", font=font(22), fill="white")
        self.referee(t)
        return image

    def referee(self, t: float) -> None:
        """Judges that nothing was pressed until now."""
        if not self.verdict and t >= self.opens + self.window_s:
            self.verdict = "lost"
            self.log.append((round(t, 1), "too late"))

    def do(self, t: float, action: dict) -> None:
        clicks = self.pointer.clicks(action)
        cue = next((n for n in range(24) if inside(self.go(n), *self.pointer.at)), None)
        if self.verdict or not clicks or cue is None:
            return
        if self.opens < math.inf:
            self.reaction = round(t - self.opens, 2)
        right = clicks == 1 and cue == self.stands_by(t) and self.opens <= t < self.opens + self.window_s
        self.verdict = "won" if right else "lost"
        self.log.append((round(t, 1), f"GO S{cue + 1}" + f" x{clicks}" * (clicks > 1)))

    def score(self) -> str:
        return "no GO after the opening" if self.reaction is None else f"GO {self.reaction:+.1f} s from the opening"


class FalseDoor(Door):
    """The street door stays closed: what counts is to press nothing."""

    ends = 25.0

    def __init__(self, seed: int = 0):
        super().__init__(seed)
        self.opens = math.inf

    def referee(self, t: float) -> None:
        if not self.verdict and t >= self.ends:
            self.verdict = "won"

    def score(self) -> str:
        return "a false alarm" if self.verdict == "lost" else "no GO"


class Notice:
    """Press a button once a status line says one thing; other news come first, and a clock runs all the time."""

    seconds = 35.0
    window_s = 5.0

    def __init__(self, seed: int = 0):
        r = random.Random(f"notice {seed}")
        names = r.sample(("report.pdf", "photos.zip", "budget.xlsx", "notes.txt", "slides.key", "video.mp4"), 3)
        self.file = names[0]
        news = [f"{names[1]} has been uploaded", f"{names[0]} is being uploaded", f"{names[2]} has been uploaded",
                f"{names[0]} could not be reached, trying again"]
        self.news, t = [(0.0, "Waiting for uploads")], r.uniform(6, 9)
        for text in r.sample(news, r.randint(2, 3)):
            self.news.append((t, text))
            t += r.uniform(3, 5)
        self.happens = t
        self.news.append((t, f"{self.file} has been uploaded"))
        self.began = r.randint(100, 3000)  # what the clock shows at first
        x, y = r.randint(100, 1000), r.randint(150, 450)
        self.button = x, y, x + 160, y + 50
        self.goal = (
            f"The status line at the bottom of the window tells about uploads. Once it says that {self.file} has been "
            "uploaded, press Publish within 5 seconds. Press it only once, and not before."
        )
        self.pointer = Pointer()
        self.verdict: str | None = None
        self.log: list[tuple[float, str]] = []
        self.reaction: float | None = None

    def draw(self, t: float) -> Image.Image:
        image = Image.new("RGB", SIZE, (236, 238, 242))
        d = ImageDraw.Draw(image)
        d.rectangle((0, 0, 1280, 44), fill=(60, 80, 120))
        now = self.began + int(t)
        d.text((20, 9), "Uploader", font=font(22), fill="white")
        d.text((1130, 9), f"{now // 3600:02}:{now // 60 % 60:02}:{now % 60:02}", font=font(22), fill="white")
        d.rectangle(self.button, fill=(40, 120, 60))
        d.text((self.button[0] + 40, self.button[1] + 12), "Publish", font=font(20), fill="white")
        d.rectangle((0, 670, 1280, 720), fill=(214, 218, 226))
        d.text((20, 682), [text for since, text in self.news if since <= t][-1], font=font(20), fill="black")
        if not self.verdict and t >= self.happens + self.window_s:
            self.verdict = "lost"
            self.log.append((round(t, 1), "too late"))
        return image

    def do(self, t: float, action: dict) -> None:
        clicks = self.pointer.clicks(action)
        if self.verdict or not clicks or not inside(self.button, *self.pointer.at):
            return
        self.reaction = round(t - self.happens, 2)
        self.verdict = "won" if clicks == 1 and 0 <= self.reaction < self.window_s else "lost"
        self.log.append((round(t, 1), "pressed"))

    def score(self) -> str:
        return "not pressed in time" if self.reaction is None else f"pressed {self.reaction:+.1f} s from the news"


class Export:
    """Five steps in a small app: File, Export, the field, the name, Save. To learn on one seed and repeat on others.

    With ``popup`` a second dialog covers the first until its button is clicked.
    """

    seconds = 60.0
    size = (820, 480)
    menus = {
        "File": ["New", "Open...", "Export...", "Print..."],
        "Edit": ["Undo", "Copy", "Paste"],
        "View": ["Zoom in", "Zoom out"],
    }

    def __init__(self, seed: int = 0, popup: bool = False, linger_s: float = 6.0):
        r = random.Random(f"export {seed}")
        self.corner = r.randrange(20, SIZE[0] - self.size[0] - 20), r.randrange(20, SIZE[1] - self.size[1] - 20)
        self.name = f"{r.choice(['budget', 'report', 'summary', 'orders', 'stock'])}-{r.randrange(100, 1000)}.csv"
        self.goal = (
            f"In the app Ledger, export the table to a file named {self.name}. "
            "The task is done when the app says that it saved this file."
        )
        # The verdict waits, so that the model sees what it did and can say that it is finished.
        self.linger_s = linger_s
        self.popup = popup  # still to come, or there
        self.menu: str | None = None
        self.dialog = False
        self.focus = False
        self.selected = False
        self.text = ""
        self.status = "Ready"
        self.took: float | None = None  # when the right file was saved
        self.pointer = Pointer()
        self.verdict: str | None = None
        self.log: list[tuple[float, str]] = []

    def controls(self) -> dict[str, Box]:
        """What can be clicked now, by the text on it; the name field is ``field``."""
        x, y = self.corner

        def box(left: int, top: int, width: int, height: int) -> Box:
            return x + left, y + top, x + left + width, y + top + height

        if self.dialog and self.popup:
            return {"Not now": box(480, 290, 120, 40)}
        if self.dialog:
            return {
                "field": box(180, 210, 460, 40),
                "Cancel": box(400, 300, 110, 40),
                "Save": box(530, 300, 110, 40),
            }
        found = {name: box(10 + i * 80, 40, 80, 34) for i, name in enumerate(self.menus)}
        if self.menu:
            left = 10 + list(self.menus).index(self.menu) * 80
            found |= {item: box(left, 74 + i * 36, 200, 36) for i, item in enumerate(self.menus[self.menu])}
        return found

    def draw(self, t: float) -> Image.Image:
        image = Image.new("RGB", SIZE, (44, 82, 110))
        d = ImageDraw.Draw(image)
        x, y = self.corner
        w, h = self.size

        def text(left: int, top: int, words: str, size: int = 18, fill="black") -> None:
            d.text((x + left, y + top), words, font=font(size), fill=fill)

        def panel(left: int, top: int, width: int, height: int, title: str) -> None:
            d.rectangle((x + left, y + top, x + left + width, y + top + height), fill="white", outline="black")
            d.rectangle((x + left, y + top, x + left + width, y + top + 36), fill=(70, 80, 100))
            text(left + 12, top + 7, title, fill="white")

        def button(name: str) -> None:
            box = controls[name]
            d.rectangle(box, fill=(225, 228, 235), outline=(90, 90, 90))
            d.text(((box[0] + box[2]) / 2, (box[1] + box[3]) / 2), name, font=font(18), fill="black", anchor="mm")

        controls = self.controls()
        d.rectangle((x, y, x + w, y + h), fill=(245, 245, 245), outline="black")
        d.rectangle((x, y, x + w, y + 36), fill=(30, 50, 80))
        text(12, 7, "Ledger", fill="white")
        for i, name in enumerate(self.menus):
            text(24 + i * 80, 46, name)
        for row, cells in enumerate([("Item", "Count", "Price"), ("Lamps", "14", "32.50"), ("Chairs", "8", "79.00"),
                                     ("Tables", "3", "240.00"), ("Shelves", "21", "55.90")]):  # fmt: skip
            for column, cell in enumerate(cells):
                text(40 + column * 220, 120 + row * 44, cell)
            d.line((x + 30, y + 152 + row * 44, x + w - 30, y + 152 + row * 44), fill=(190, 190, 190))
        d.line((x, y + h - 36, x + w, y + h - 36), fill=(150, 150, 150))
        text(12, h - 29, self.status)
        if self.menu:
            for name in self.menus[self.menu]:
                box = controls[name]
                d.rectangle(box, fill="white", outline=(170, 170, 170))
                d.text((box[0] + 14, box[1] + 8), name, font=font(18), fill="black")
        if self.dialog:
            panel(150, 130, 520, 230, "Export table")
            text(180, 182, "File name:")
            if self.popup:
                panel(170, 160, 460, 190, "Rate Ledger")
                text(190, 220, "Do you like Ledger? Tell others about it.")
                button("Not now")
            else:
                button("Cancel")
                button("Save")
                box = controls["field"]
                d.rectangle(box, fill="white", outline=(40, 110, 220) if self.focus else (120, 120, 120), width=2)
                wide = d.textlength(self.text, font=font(18))
                if self.selected:
                    d.rectangle((box[0] + 9, box[1] + 7, box[0] + 11 + wide, box[3] - 8), fill=(170, 205, 255))
                text(190, 220, self.text)
                if self.focus and int(t * 2) % 2 == 0:
                    d.line((box[0] + 12 + wide, box[1] + 8, box[0] + 12 + wide, box[3] - 9), fill="black", width=2)
        if self.took is not None and t >= min(self.took + self.linger_s, self.seconds):
            self.verdict = "won"
        return image

    def do(self, t: float, action: dict) -> None:
        clicks = self.pointer.clicks(action)
        if clicks:
            name = next((n for n, box in reversed(self.controls().items()) if inside(box, *self.pointer.at)), None)
            self.log.append((round(t, 1), f"clicked {name or 'nothing'}"))
            self.click(t, name, clicks)
        elif action["action"] == "type":
            # Without the focus it goes nowhere, as a line break does in a field of one line.
            if self.focus:
                self.text = ("" if self.selected else self.text) + action["text"].replace("\n", "")
                self.selected = False
            self.log.append((round(t, 1), f"typed {action['text']!r}" + " nowhere" * (not self.focus)))
        elif action["action"] == "key":
            self.key(action["key"], action.get("repeat", 1))
            self.log.append((round(t, 1), f"pressed {action['key']}"))

    def click(self, t: float, name: str | None, clicks: int) -> None:
        if self.dialog and self.popup:
            self.popup = name != "Not now"
        elif self.dialog:
            self.focus = name == "field"
            self.selected = self.focus and clicks > 1
            if name == "Cancel":
                self.dialog = False
            elif name == "Save" and self.text:
                self.dialog = False
                self.status = f"Saved {self.text}"
                if self.text == self.name and self.took is None:
                    self.took = round(t, 2)
        elif name == "Export...":
            self.menu, self.dialog, self.text = None, True, ""
        else:
            self.menu = name if name in self.menus and name != self.menu else None

    def key(self, key: str, repeat: int) -> None:
        if key == "escape" and not (self.dialog and self.popup):
            self.menu, self.dialog, self.focus = None, False, False
        elif self.focus and key in ("ctrl+a", "super+a"):
            self.selected = True
        elif self.focus and key in ("backspace", "delete"):
            if self.selected:
                self.text = ""
            elif key == "backspace":
                self.text = self.text[:-repeat]
            self.selected = False

    def score(self) -> str:
        return "not saved" if self.took is None else f"saved after {self.took:.1f} s"


class Rebook:
    """Several parts in one task: remove a booking, make another one instead, and send both. Remove does nothing
    until a row is selected, nor does Save until the form is complete, and neither says why."""

    seconds = 100.0
    days = ("Mon", "Tue", "Wed", "Thu", "Fri")
    rooms = ("Cedar", "Harbor", "Maple", "Comet", "Violet", "Quartz", "Lagoon", "Amber")  # no names of people: some services mask them

    def __init__(self, seed: int = 0, linger_s: float = 6.0):
        r = random.Random(f"rebook {seed}")
        names = r.sample(self.rooms, 5)
        self.new = names.pop(), r.choice(self.days)
        self.rows = [(name, r.choice(self.days)) for name in names]
        self.old = r.choice(self.rows)
        self.wanted = sorted([row for row in self.rows if row != self.old] + [self.new])
        self.goal = (
            f"In the app Rooms, cancel the booking of the room {self.old[0]} and book the room {self.new[0]} on {self.new[1]} instead. "
            "The other bookings stay as they are. Nothing counts before the changes have been sent."
        )
        self.linger_s = linger_s
        self.selected: int | None = None
        self.form = self.focus = False
        self.text, self.day = "", None
        self.status = "4 bookings"
        self.took: float | None = None
        self.pointer = Pointer()
        self.verdict: str | None = None
        self.log: list[tuple[float, str]] = []

    def controls(self) -> dict[str, Box]:
        if self.form:
            found = {f"day {day}": (380 + i * 100, 330, 470 + i * 100, 374) for i, day in enumerate(self.days)}
            return found | {"field": (380, 250, 860, 290), "Close": (380, 420, 500, 464), "Save": (740, 420, 860, 464)}
        found = {f"row {i}": (240, 210 + i * 48, 1040, 258 + i * 48) for i in range(len(self.rows))}
        return found | {n: (240 + i * 130, 130, 360 + i * 130, 174) for i, n in enumerate(("New", "Remove", "Send"))}

    def draw(self, t: float) -> Image.Image:
        image = Image.new("RGB", SIZE, (60, 72, 88))
        d = ImageDraw.Draw(image)
        d.rectangle((200, 60, 1080, 620), fill=(246, 246, 246))
        d.rectangle((200, 60, 1080, 104), fill=(38, 70, 83))
        d.text((216, 70), "Rooms: new booking" if self.form else "Rooms", font=font(22), fill="white")
        d.text((216, 588), self.status, font=font(18), fill="black")
        for name, box in self.controls().items():
            kind, _, rest = name.partition(" ")
            middle = (box[0] + box[2]) / 2, (box[1] + box[3]) / 2
            if kind == "row":
                i = int(rest)
                d.rectangle(box, fill=(190, 215, 245) if i == self.selected else "white", outline=(200, 200, 200))
                for x, words in zip((260, 660), self.rows[i]):
                    d.text((x, middle[1]), words, font=font(20), fill="black", anchor="lm")
            elif kind == "field":
                d.text((260, middle[1]), "Room", font=font(20), fill="black", anchor="lm")
                d.rectangle(box, fill="white", outline=(40, 110, 220) if self.focus else (120, 120, 120), width=2)
                d.text((box[0] + 10, middle[1]), self.text, font=font(20), fill="black", anchor="lm")
                if self.focus:
                    end = box[0] + 12 + d.textlength(self.text, font=font(20))
                    d.line((end, box[1] + 8, end, box[3] - 8), fill="black", width=2)
            else:
                chosen = kind == "day" and rest == self.day
                d.rectangle(box, fill=(40, 110, 220) if chosen else (222, 226, 232), outline=(90, 90, 90))
                d.text(middle, rest or kind, font=font(20), fill="white" if chosen else "black", anchor="mm")
        if self.took is not None and t >= min(self.took + self.linger_s, self.seconds):
            self.verdict = "won"
        return image

    def do(self, t: float, action: dict) -> None:
        said = action["action"]
        if self.pointer.clicks(action):
            name = next((n for n, box in self.controls().items() if inside(box, *self.pointer.at)), None)
            said = f"clicked {name or 'nothing'}"
            self.click(t, name or "")
        elif action["action"] == "type" and self.focus:
            self.text += action["text"].replace("\n", "")
        elif action["action"] == "key" and self.focus:
            if action["key"] == "backspace":
                self.text = self.text[: -action.get("repeat", 1)]
            elif action["key"] in ("ctrl+a", "super+a"):
                self.text = ""  # what is typed next replaces it all
        self.log.append((round(t, 1), said))

    def click(self, t: float, name: str) -> None:
        kind, _, rest = name.partition(" ")
        self.focus = kind == "field"
        if kind == "row":
            self.selected = int(rest)
        elif kind == "day":
            self.day = rest
        elif kind == "New":
            self.form, self.text, self.day = True, "", None
        elif kind == "Close":
            self.form = False
        elif kind == "Save" and self.text and self.day:
            self.rows.append((self.text.strip(), self.day))
            self.form, self.selected = False, None
            self.status = f"{len(self.rows)} bookings, not sent"
        elif kind == "Remove" and self.selected is not None:
            del self.rows[self.selected]
            self.selected = None
            self.status = f"{len(self.rows)} bookings, not sent"
        elif kind == "Send":
            self.status = "Sent"
            self.took = round(t, 2) if sorted(self.rows) == self.wanted else None

    def score(self) -> str:
        if self.took is not None:
            return f"sent after {self.took:.1f} s"
        return f"{'removed' if self.old not in self.rows else 'not removed'}, {'booked' if self.new in self.rows else 'not booked'}, {self.status}"


GAMES = {
    "buttons": lambda seed: Buttons(),  # always the same
    "door": Door,
    "false-door": FalseDoor,
    "notice": Notice,
    "export": Export,
    "export-popup": lambda seed: Export(seed, popup=True),
    "rebook": Rebook,
}


class FakeBench:
    """One episode under the streaming rules. A context manager; ``address`` is its server's."""

    def __init__(self, game=None, *, seconds=None, fps=4.0, takes_s=0.1, streaming=True, messages=()):
        self.game = game or Buttons()
        self.seconds = seconds or self.game.seconds
        self.fps, self.takes_s = fps, takes_s
        self.streaming = streaming
        self.messages = sorted(messages)  # (second, text)
        self.news = threading.Condition()
        self.started: float | None = None
        self.newest: tuple[float, bytes] | None = None  # when, PNG
        self.given: dict[int, float] = {}  # FRAME number -> when it was captured
        self.actions: dict[str, dict] = {}
        self.waiting: str | None = None
        self.untold: list[str] = []
        self.statuses: dict[str, str] = {}
        self.applied = 0
        self.calls: list[tuple[str, dict]] = []
        self.ended: str | None = None

    # ---- the world

    def now(self) -> float:
        return time.monotonic() - self.started

    def begin(self) -> None:
        self.started = time.monotonic()
        self.capture()
        for part in (self.film, self.execute):
            threading.Thread(target=part, daemon=True).start()

    def capture(self) -> None:
        with self.news:
            revision = self.applied
            t = self.now()
            image = self.game.draw(t)
        out = io.BytesIO()
        image.save(out, "PNG")
        with self.news:
            # An action may have finished and its result already reached
            # the player during PNG encoding. Never number the pre-action
            # image as the next frame after that result.
            if self.applied != revision:
                return
            self.newest = (t, out.getvalue())
            while self.messages and self.messages[0][0] <= t:
                self.untold.append(f"MESSAGE FROM THE USER ({t:.1f} s into the episode): {self.messages.pop(0)[1]}")
            if self.game.verdict:
                self.ended = "the task is over"
            elif t >= self.seconds:
                self.ended = "the time limit was reached"
            self.news.notify_all()

    def film(self) -> None:
        while not self.ended:
            time.sleep(1 / self.fps)
            self.capture()

    def execute(self) -> None:
        while True:
            with self.news:
                self.news.wait_for(lambda: self.waiting or self.ended)
                if self.ended:
                    return
                name, self.waiting = self.waiting, None
            time.sleep(self.takes_s)
            with self.news:
                self.game.do(self.now(), self.actions[name])
                self.settle(name, "applied")

    def settle(self, name: str, status: str) -> None:
        self.statuses[name] = status
        if status == "applied":
            self.applied += 1
        said = json.dumps(self.actions[name], sort_keys=True)
        self.untold.append(f"Result of action {name} {said}: {status}.")
        self.news.notify_all()

    # ---- the tools: text, image, is it an error

    def tools(self) -> list[str]:
        return ["task", "look", "gui_action"] + ["cancel"] * self.streaming

    def task(self) -> tuple[str, bytes | None, bool]:
        return (
            f"GOAL\n{self.game.goal}\n\nRULES\nStreaming: the game runs on while you think.\n"
            f"Clock: real time. The episode lasts {self.seconds:g} s from your first look, and the world keeps "
            "moving while you think.\nThe referee ends the episode, not you.\n\n"
            "SCREEN: a 1920x1080 desktop, sent scaled down. Coordinates are pixels of the frame image the "
            "action names, from its top-left corner.\nKEYS the task declares: ArrowLeft, Space.",
            None,
            False,
        )  # fmt: skip

    def look(self, newer_than: int | None = None) -> tuple[str, bytes | None, bool]:
        if self.started is None:
            self.begin()
        with self.news:
            if newer_than is not None:
                since = self.given[newer_than]
                self.news.wait_for(lambda: self.newest[0] > since or self.untold or self.ended)
            if self.ended:
                return self.end()
            t, png = self.newest
            number = len(self.given)
            if self.given.get(number) != t:
                number += 1
                self.given[number] = t
            left = max(0.0, self.seconds - t)
            lines, self.untold = self.untold, []
            lines.append(f"FRAME {number}: {SIZE[0]}x{SIZE[1]} screenshot, {left:.1f} s left.")
            return "\n".join(lines), png, False

    def gui_action(self, **action) -> tuple[str, bytes | None, bool]:
        with self.news:
            if self.ended:
                return self.end()
            if action["frame"] not in self.given:
                return f"Not executed: there is no FRAME {action['frame']}; look first.", None, True
            name = f"mcp-{len(self.actions) + 1}"
            self.actions[name] = action
            if self.waiting:
                self.settle(self.waiting, "superseded, a newer action replaced it")
            self.waiting = name
            self.news.notify_all()
            said = f"Received: action {name}, on FRAME {action['frame']}. Its result comes with a later look."
            return said, None, False

    def cancel(self, action_ids: list[str]) -> tuple[str, bytes | None, bool]:
        with self.news:
            gone = [i for i in action_ids if i == self.waiting]
            for i in gone:
                self.waiting = None
                self.settle(i, "cancelled: cancelled_call")
            kept = [i for i in action_ids if i not in gone]
            text = f"Cancelled: {', '.join(gone) or 'none'}. Started or done already, so kept: "
            return text + f"{', '.join(kept) or 'none'}.", None, False

    def end(self) -> tuple[str, bytes | None, bool]:
        lines, self.untold = self.untold, []
        lines.append(f"The episode has ended: {self.ended}. Stop now; do not call any more tools.")
        return "\n".join(lines), None, False

    # ---- MCP

    def answer(self, method: str, params: dict) -> dict:
        if method == "initialize":
            info = {"name": "fake", "version": "1"}
            return {"protocolVersion": params["protocolVersion"], "capabilities": {"tools": {}}, "serverInfo": info}
        if method == "tools/list":
            return {"tools": [{"name": n, "inputSchema": {"type": "object"}} for n in self.tools()]}
        name, arguments = params["name"], params["arguments"]
        self.calls.append((name, arguments))
        text, png, error = getattr(self, name)(**arguments)
        content = [{"type": "text", "text": text}]
        if png:
            content.append({"type": "image", "data": base64.b64encode(png).decode(), "mimeType": "image/png"})
        return {"content": content, "isError": error}

    def __enter__(self) -> FakeBench:
        bench = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            disable_nagle_algorithm = True

            def do_POST(self) -> None:
                msg = json.loads(self.rfile.read(int(self.headers["content-length"])))
                status, body = 202, b""
                if self.headers["authorization"] != f"Bearer {TOKEN}" or self.path != "/mcp":
                    status = 401
                elif "id" in msg:
                    result = bench.answer(msg["method"], msg.get("params") or {})
                    status, body = 200, json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}).encode()
                self.send_response(status)
                self.send_header("content-type", "application/json")
                self.send_header("mcp-session-id", "s1")
                self.send_header("content-length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_) -> None:
                pass

        self.http = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.http.daemon_threads = True
        self.address = f"http://127.0.0.1:{self.http.server_port}"
        threading.Thread(target=self.http.serve_forever, daemon=True).start()
        return self

    def __exit__(self, *_) -> None:
        with self.news:
            self.ended = self.ended or "the run was stopped"
            self.news.notify_all()
        self.http.shutdown()
        self.http.server_close()


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--gateway", default="ws://127.0.0.1:7878")
    ap.add_argument("--fps", type=float, default=4.0, help="frames a second, as with --ak fps= in the benchmark")
    ap.add_argument("--game", choices=GAMES, default="buttons")
    ap.add_argument("--seed", type=int, default=0, help="another course of the same game")
    a = ap.parse_args()
    sys.path.insert(0, str(Path(__file__).parents[1] / "examples"))
    import realtime_bench

    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(message)s", stream=sys.stdout)
    logging.getLogger("httpx").setLevel(logging.WARNING)
    with FakeBench(GAMES[a.game](a.seed), fps=a.fps) as bench:
        asyncio.run(realtime_bench.play(bench.address, TOKEN, a.gateway))
    game = bench.game
    print(f"{game.verdict or 'not finished'}: {game.score()}; {game.log}", flush=True)
    return 0 if game.verdict == "won" else 1


if __name__ == "__main__":
    sys.exit(main())
