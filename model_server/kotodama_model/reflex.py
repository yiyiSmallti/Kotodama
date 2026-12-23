"""Conditions the model sets in advance: "when this area changes, do that".

A model needs seconds to look at a frame and answer, and some things have to be
done sooner. So it names an area to watch and one action, and :class:`Reflexes`
compares every new frame with the one the model decided on, without asking it
again. This only says when the moment has come; the session sends the action.

Frames are JPEGs, so two pictures of the same screen are never quite equal.
What counts as a change is the average brightness or colour of a small cell,
which noise hardly moves, but a word or a small lamp does; or a clear difference
at one point, as between two digits. A bar as thin and upright as a text caret
does not count: it blinks all the time.
"""

from __future__ import annotations

import asyncio
import io
import logging
import time
from dataclasses import dataclass
from typing import Awaitable, Callable

from PIL import Image, ImageChops

from .protocol import Frame

log = logging.getLogger("kotodama_model")

Box = tuple[int, int, int, int]

EVENTS = ("changes", "becomes_color")

CELL = 8  # pixels
# 0..255, measured between JPEGs of quality 70 to 85. Noise moves the average of a cell by up to 5 in luma, by 9 in
# chroma where the colours are wild, and a point of 2x2 pixels by up to 22. A 6 that becomes an 8 (14 px text) moves
# the average by 1 only, but a point by 66.
CHANGED = (8, 10, 10)  # Y, Cb, Cr
POINT_CHANGED = 28
# How far a pixel may be from the colour the model named; it only knows it roughly.
LUMA_OFF, CHROMA_OFF = 64, 30


def open_jpeg(jpeg: bytes) -> Image.Image:
    image = Image.open(io.BytesIO(jpeg), formats=["JPEG"])
    image.load()
    return image.convert("RGB")


def _inside(box: Box, image: Image.Image) -> Box | None:
    """The part of the box that is on the image."""
    x1, y1, x2, y2 = (int(v) for v in box)
    x1, y1, x2, y2 = max(x1, 0), max(y1, 0), min(x2, image.width), min(y2, image.height)
    return (x1, y1, x2, y2) if x1 < x2 and y1 < y2 else None


def _at_least(channel: Image.Image, limit: float) -> Image.Image:
    return channel.point([255 if v >= limit else 0 for v in range(256)])


def _changed(before: Image.Image, after: Image.Image, box: Box) -> bool:
    """Whether the area looks different, apart from JPEG noise and a blinking caret."""
    a, b = (image.crop(box).convert("YCbCr") for image in (before, after))
    points = ImageChops.difference(a.getchannel(0).reduce(2), b.getchannel(0).reduce(2))
    cells = _at_least(points, POINT_CHANGED).reduce(CELL // 2)  # not 0 where any of its points is not
    for channel, limit in zip(ImageChops.difference(a.reduce(CELL), b.reduce(CELL)).split(), CHANGED):
        cells = ImageChops.lighter(cells, _at_least(channel, limit))
    todo = {(i % cells.width, i // cells.width) for i, v in enumerate(cells.tobytes()) if v}
    if len(todo) > 32:
        return True  # no caret is that large
    while todo:
        group, queue = [], [todo.pop()]
        while queue:
            x, y = queue.pop()
            group.append((x, y))
            near = {(x + dx, y + dy) for dx in (-1, 0, 1) for dy in (-1, 0, 1)} & todo
            todo -= near
            queue += near
        xs, ys = zip(*group)
        right, bottom = min((max(xs) + 1) * CELL, a.width), min((max(ys) + 1) * CELL, a.height)
        if not _is_caret(a, b, (min(xs) * CELL, min(ys) * CELL, right, bottom)):
            return True
    return False


def _changed_outside(before: Image.Image, after: Image.Image, regions: list[Box]) -> bool:
    if before.size != after.size:
        return True
    a, b = before.copy(), after.copy()
    for region in regions:
        if box := _inside(region, a):
            # A cell more on each side: the compression spreads a change that far.
            box = _inside((box[0] - 16, box[1] - 16, box[2] + 16, box[3] + 16), a)
            a.paste(0, box)
            b.paste(0, box)
    return _changed(a, b, (0, 0, *a.size))


def _is_caret(a: Image.Image, b: Image.Image, box: Box) -> bool:
    if box[2] - box[0] > 2 * CELL:
        return False
    diff = ImageChops.difference(a.crop(box), b.crop(box)).getchannel(0)
    top = diff.getextrema()[1]
    if top < POINT_CHANGED:
        return False
    x1, y1, x2, y2 = _at_least(diff, top / 2).getbbox()
    return x2 - x1 <= 3 and y2 - y1 >= 10


def _has_color(image: Image.Image, box: Box, color: tuple[int, int, int]) -> bool:
    """Whether most of the area has the colour; some writing on it does no harm."""
    area = image.crop(box).convert("YCbCr")
    wanted = Image.new("RGB", area.size, tuple(color)).convert("YCbCr")
    fits = Image.new("L", area.size, 255)
    for channel, off in zip(ImageChops.difference(area, wanted).split(), (LUMA_OFF, CHROMA_OFF, CHROMA_OFF)):
        fits = ImageChops.subtract(fits, _at_least(channel, off + 1))
    return fits.histogram()[255] * 2 > area.width * area.height


@dataclass
class Reflex:
    region: Box
    event: str  # "changes" | "becomes_color"
    action: dict | None  # None: only say that it happened
    label: str  # for the model's history
    before: Image.Image  # the full frame the model decided on
    color: tuple[int, int, int] | None = None
    unless: Box | None = None  # when this changes, the plan is void
    expires_s: float = 20.0

    def check(self, image: Image.Image) -> str:
        """ "yes", "no", or "void", which wins: then the screen is not the one the plan was made for."""
        if image.size != self.before.size:
            return "void"
        if self.unless and (box := _inside(self.unless, image)) and _changed(self.before, image, box):
            return "void"
        box = _inside(self.region, image)
        if box is None:
            return "no"
        if self.event == "becomes_color":
            return "yes" if _has_color(image, box, self.color) else "no"
        return "yes" if _changed(self.before, image, box) else "no"


@dataclass
class Outcome:
    kind: str  # "fired" | "void" | "expiring" | "expired" | "elsewhere": see Reflexes.looked
    reflex: Reflex
    frame: Frame | None  # the newest frame it was judged on; None for "expired"


@dataclass
class _Armed:
    """A reflex and what is known about it, kept between two calls of :meth:`Reflexes.wait`."""

    reflex: Reflex
    ends: float
    seen: int = -1  # the seq of the newest frame it was compared with
    frame: Frame | None = None
    verdict: str = "no"
    since: float | None = None  # when it became "yes"
    warned: bool = False


class Reflexes:
    """The conditions that are set now. :meth:`wait` for what becomes of them."""

    MAX = 3
    HOLD_S = 0.15
    EARLY_S = 5.0
    GAP_S, MAX_GAP_S = 1.0, 8.0  # between two looks that only the rest of the screen asks for; longer if it goes on

    def __init__(
        self,
        newest: Callable[[], Frame | None],
        wait_newer: Callable[[int, float], Awaitable[Frame | None]],
    ):
        self._newest = newest
        self._wait_newer = wait_newer
        self._all: list[_Armed] = []
        self._ended: list[Reflex] = []  # expired, and wait() has not said so yet
        self._touched = asyncio.Event()  # armed or cleared: wait() has to think again
        self._looked: Frame | None = None  # what the model saw last
        self._looked_image: Image.Image | None = None
        self._looked_at = 0.0
        self._rest_seen = -1  # the seq of the newest frame compared with it
        self._elsewhere = False  # it differs outside the regions
        self._told: list[float] = []  # when wait() said so

    @property
    def armed(self) -> list[Reflex]:
        self._expire()
        return [a.reflex for a in self._all]

    def arm(self, r: Reflex) -> None:
        """Raises ``ValueError``, in words for the model, if the condition makes no sense."""
        self._expire()
        if len(self._all) >= self.MAX:
            raise ValueError(f"{self.MAX} conditions are set already, which is the most; disarm them first")
        if r.event not in EVENTS:
            raise ValueError(f"unknown event {r.event!r}; use one of: {', '.join(EVENTS)}")
        region = _inside(r.region, r.before)
        if region is None:
            raise ValueError("the region is empty or off the screen; it is x1, y1, x2, y2 with x1 < x2 and y1 < y2")
        if r.unless is not None:
            unless = _inside(r.unless, r.before)
            if unless is None:
                raise ValueError("the area that must not change is empty or off the screen")
            if unless[0] <= region[0] and unless[1] <= region[1] and unless[2] >= region[2] and unless[3] >= region[3]:
                raise ValueError("cancel_if_changes covers the region itself; name the other place that `then` relies on, or leave it out")
        if r.event == "becomes_color":
            if r.color is None:
                raise ValueError("becomes_color needs a color")
            if _has_color(r.before, region, r.color):
                raise ValueError("the region has that color already; act now, or watch for something else")
        if r.expires_s <= 0:
            raise ValueError("expires_s has to be more than 0")
        self._ended.clear()
        self._all.append(_Armed(r, time.monotonic() + r.expires_s))
        self._touched.set()

    def looked(self, frame: Frame) -> None:
        """The model was asked about this frame. Once anything else than the regions looks different from it,
        :meth:`wait` says "elsewhere", once: a model often forgets to name what its plan relies on."""
        if self._looked is None or self._looked.seq != frame.seq:
            self._looked, self._looked_image = frame, None
            self._looked_at = time.monotonic()
        self._rest_seen, self._elsewhere = frame.seq, False
        self._touched.set()

    def clear(self) -> None:
        self._all.clear()
        self._ended.clear()
        self._touched.set()

    async def wait(self) -> Outcome:
        """The next thing that happens to a condition. Can be cancelled and called again: nothing is lost."""
        while True:
            self._touched.clear()
            self._expire()
            if not self._all and not self._ended:
                await self._touched.wait()
                continue
            frame = self._newest()
            if frame and (any(a.seen < frame.seq for a in self._all) or self._rest_unseen(frame)):
                await self._judge(frame)
            if outcome := self._outcome(frame):
                return outcome
            if self._all and not self._touched.is_set():
                await self._sleep(frame.seq if frame else -1)

    async def _judge(self, frame: Frame) -> None:
        """Compares the frame with every condition that has not seen it, away from the event loop."""
        came = time.monotonic()
        todo = [a for a in self._all if a.seen < frame.seq]

        looked, before = self._looked if self._rest_unseen(frame) else None, self._looked_image
        regions = [a.reflex.region for a in self._all]

        def look() -> tuple[list[str], Image.Image | None, bool]:
            image = open_jpeg(frame.jpeg)
            verdicts = [a.reflex.check(image) for a in todo]
            if not looked:
                return verdicts, before, False
            first = before or open_jpeg(looked.jpeg)
            return verdicts, first, _changed_outside(first, image, regions)

        try:
            verdicts, before, elsewhere = await asyncio.to_thread(look)
        except OSError as e:
            log.warning("frame %d cannot be read: %s", frame.seq, e)
            for a in todo:
                a.seen = frame.seq
            self._rest_seen = max(self._rest_seen, frame.seq)
            return
        if looked and looked is self._looked:  # the model may have looked again meanwhile
            self._rest_seen, self._looked_image, self._elsewhere = frame.seq, before, elsewhere
        for a, verdict in zip(todo, verdicts):
            a.seen, a.frame, a.verdict = frame.seq, frame, verdict
            if verdict != "yes":
                a.since = None
            elif a.since is None:
                a.since = came

    def _outcome(self, frame: Frame | None) -> Outcome | None:
        self._expire()
        now = time.monotonic()
        for a in self._all:
            if a.since is not None and now >= a.since + self.HOLD_S:
                self._all.clear()
                self._ended.clear()
                return Outcome("fired", a.reflex, a.frame)
        for a in self._all:
            if a.verdict == "void":
                self._all.remove(a)
                return Outcome("void", a.reflex, a.frame)
        if self._ended:
            return Outcome("expired", self._ended.pop(0), None)
        for a in self._all:
            if not a.warned and a.since is None and now >= a.ends - self._early(a):
                a.warned = True
                return Outcome("expiring", a.reflex, frame)
        about_to = any(a.since is not None for a in self._all)
        if self._elsewhere and self._all and not about_to and now >= self._looked_at + self._gap():
            self._elsewhere, self._looked = False, None  # said once, until the model has looked again
            self._told.append(now)
            return Outcome("elsewhere", self._all[0].reflex, frame)
        return None

    def _early(self, a: _Armed) -> float:
        return min(self.EARLY_S, a.reflex.expires_s / 2)

    def _gap(self) -> float:
        """A clock or a film would have the model asked all the time."""
        since = time.monotonic() - 20
        self._told = [t for t in self._told if t > since]
        return min(self.GAP_S * 2 ** max(len(self._told) - 3, 0), self.MAX_GAP_S)

    def _rest_unseen(self, frame: Frame) -> bool:
        return bool(self._all and self._looked and self._rest_seen < frame.seq)

    async def _sleep(self, seq: int) -> None:
        """Until there is a newer frame, a condition was armed or cleared, or something is due."""
        due = []
        for a in self._all:
            if a.since is not None:
                due.append(a.since + self.HOLD_S)
            else:
                due.append(a.ends if a.warned else a.ends - self._early(a))
        if self._elsewhere and all(a.since is None for a in self._all):
            due.append(self._looked_at + self._gap())
        timeout = max(min(due) - time.monotonic(), 0.001)
        tasks = [
            asyncio.ensure_future(self._wait_newer(seq, timeout)),
            asyncio.ensure_future(self._touched.wait()),
        ]
        try:
            done, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
            for task in done:
                task.result()  # an error in wait_newer is the caller's to see
        finally:
            for task in tasks:
                task.cancel()

    def _expire(self) -> None:
        """Disarms what is past its end. One that turned "yes" just before may still finish its hold."""
        now = time.monotonic()
        for a in list(self._all):
            if now >= a.ends + (0 if a.since is None else 2 * self.HOLD_S):
                self._all.remove(a)
                self._ended.append(a.reflex)
