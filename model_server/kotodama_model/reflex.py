"""Conditions the model sets in advance: "when this area changes, do that".

A model needs seconds to look at a frame and answer, and some things have to be
done sooner. So it names an area to watch and one action, and :class:`Reflexes`
compares every new frame with the one the model decided on, without asking it
again. This only says when the moment has come; the session sends the action.

Frames are JPEGs, so two pictures of the same screen are never quite equal.
What counts as a change is the average brightness or colour of a small cell,
which noise hardly moves, but a word or a small lamp does; or a clear difference
at one point, as between two digits. A bar as thin and upright as a text caret
does not count: it blinks all the time. Nor does what was changing all the time
before the condition was set, such as a clock or a film: see :meth:`Reflexes.busy`.

A change is not yet the right change. With ``only_if``, a sentence that has to be
true of the area, a model looks at that area alone when it has changed, and the
condition goes on until the answer is yes.
"""

from __future__ import annotations

import asyncio
import io
import logging
import math
import time
from collections import deque
from dataclasses import dataclass, field
from typing import Awaitable, Callable, Iterable, Iterator

from PIL import Image, ImageChops, ImageFilter

from .protocol import Frame
from .server import within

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


def _cells(a: Image.Image, b: Image.Image) -> Image.Image:
    """One pixel for each cell of two YCbCr pictures: not 0 where they differ by more than JPEG noise."""
    points = ImageChops.difference(a.getchannel(0).reduce(2), b.getchannel(0).reduce(2))
    cells = _at_least(points, POINT_CHANGED).reduce(CELL // 2)  # not 0 where any of its points is not
    for channel, limit in zip(ImageChops.difference(a.reduce(CELL), b.reduce(CELL)).split(), CHANGED):
        cells = ImageChops.lighter(cells, _at_least(channel, limit))
    return cells


def _groups(cells: Image.Image) -> Iterator[Box]:
    """The pixels around each group of cells that touch."""
    todo = {(i % cells.width, i // cells.width) for i, v in enumerate(cells.tobytes()) if v}
    while todo:
        group, queue = [], [todo.pop()]
        while queue:
            x, y = queue.pop()
            group.append((x, y))
            near = {(x + dx, y + dy) for dx in (-1, 0, 1) for dy in (-1, 0, 1)} & todo
            todo -= near
            queue += near
        xs, ys = zip(*group)
        yield min(xs) * CELL, min(ys) * CELL, (max(xs) + 1) * CELL, (max(ys) + 1) * CELL


def _blank(image: Image.Image, boxes: Iterable[Box]) -> Image.Image:
    image = image.copy()
    for box in boxes:
        if box := _inside(box, image):
            image.paste(0, box)
    return image


def _changed(before: Image.Image, after: Image.Image, box: Box, ignore: Iterable[Box] = ()) -> bool:
    """Whether the area looks different, apart from JPEG noise and a blinking caret."""
    x, y = box[:2]
    inner = [(x1 - x, y1 - y, x2 - x, y2 - y) for x1, y1, x2, y2 in ignore]
    a, b = (_blank(image.crop(box), inner).convert("YCbCr") for image in (before, after))
    cells = _cells(a, b)
    if sum(map(bool, cells.tobytes())) > 32:
        return True  # no caret is that large
    return any(not _is_caret(a, b, (x1, y1, min(x2, a.width), min(y2, a.height))) for x1, y1, x2, y2 in _groups(cells))


def busy(images: list[Image.Image]) -> list[Box]:
    """What was changing nearly all the time in pictures of one screen, about a second apart."""
    images = [i.convert("YCbCr") for i in images if i.size == images[-1].size]
    if len(images) < 4:
        return []  # too few to tell a clock from something that happened
    counts, pairs = None, list(zip(images, images[1:]))
    for a, b in pairs:
        # With its neighbours: from one digit to the next, a part of it may stay the same.
        one = _cells(a, b).point([0] + [1] * 255).filter(ImageFilter.MaxFilter(3))
        counts = one if counts is None else ImageChops.add(counts, one)
    boxes = []
    for x1, y1, x2, y2 in _groups(_at_least(counts, len(pairs) * 0.75)):
        core = x1 + CELL, y1 + CELL, min(x2 - CELL, images[0].width), min(y2 - CELL, images[0].height)
        if core[0] < core[2] and core[1] < core[3] and (
            sum(_is_caret(a, b, core) for a, b in pairs) * 2 > len(pairs)
        ):
            continue  # not counted as a change anyway
        # The tens of a clock are next to its seconds, and change too seldom to be seen here.
        wide = 2 * (y2 - y1) if y2 - y1 <= 64 else 16
        boxes.append((max(x1 - wide, 0), y1, x2 + wide, y2))
    return boxes


def _changed_outside(before: Image.Image, after: Image.Image, regions: list[Box]) -> bool:
    if before.size != after.size:
        return True
    # A cell more on each side: the compression spreads a change that far.
    return _changed(before, after, (0, 0, *after.size), [(x1 - 16, y1 - 16, x2 + 16, y2 + 16) for x1, y1, x2, y2 in regions])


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
    only_if: str | None = None  # what the region has to show then, in words
    ignore: list[Box] = field(default_factory=list)  # see busy()
    hold_ms: float | None = None  # default: debounce generic changes, react immediately to a specific colour
    intents: tuple[str, ...] = ()  # review hints for this action only, sent if the watch fires

    def check(self, image: Image.Image, last: Image.Image | None = None) -> str:
        """ "yes", "no", or "void", which wins: then the screen is not the one the plan was made for.
        ``last``: the region is to look different from this picture instead of ``before``."""
        if image.size != self.before.size:
            return "void"
        if self.unless and (box := _inside(self.unless, image)) and _changed(self.before, image, box, self.ignore):
            return "void"
        box = _inside(self.region, image)
        if box is None:
            return "no"
        if self.event == "becomes_color":
            return "yes" if _has_color(image, box, self.color) else "no"
        return "yes" if _changed(last or self.before, image, box, self.ignore) else "no"


@dataclass
class Outcome:
    # "fired" | "void" | "expiring" | "expired" | "elsewhere": see Reflexes.looked | "unsure": only_if got no answer
    kind: str
    reflex: Reflex
    frame: Frame | None  # the newest frame it was judged on; None for "expired"
    deadline: float | None = None  # a fired action can still expire before the bridge takes it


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
    image: Image.Image | None = None  # of ``frame``
    checking: asyncio.Task | None = None
    last: Image.Image | None = None  # content that was sent to only_if, also remembered after a negative answer
    checked_at: float = -math.inf

    def invalidate(self, *, stop: bool = False) -> None:
        # Content changed: discard the verdict, but let the request finish. Cancelling
        # HTTP on each frame does not necessarily stop inference at the provider.
        if stop and self.checking is not None:
            self.checking.cancel()
            self.checking = None
        self.last = None
        self.since = None


class Reflexes:
    """The conditions that are set now. :meth:`wait` for what becomes of them."""

    MAX = 3
    HOLD_S = 0.15
    EARLY_S = 5.0
    GAP_S, MAX_GAP_S = 1.0, 8.0  # between two looks that only the rest of the screen asks for; longer if it goes on

    CHECK_GAP_S, CHECK_S = 0.5, 10.0  # between requests for one plan, and how long each may take

    def __init__(
        self,
        newest: Callable[[], Frame | None],
        wait_newer: Callable[[int, float], Awaitable[Frame | None]],
        is_met: Callable[[Reflex, Frame], Awaitable[bool | None]] | None = None,
    ):
        """``is_met`` tells whether the region of the frame shows what ``only_if`` says; None: no telling."""
        self._is_met = is_met
        self._past: deque[tuple[float, Frame]] = deque(maxlen=9)
        self._busy_cache: tuple[tuple[int, ...], list[Box]] = ((), [])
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

    def arm(self, r: Reflex, *, replace: bool = False) -> None:
        """Raises ``ValueError``, in words for the model, if the condition makes no sense."""
        self._expire()
        if r.event not in EVENTS:
            raise ValueError(f"unknown event {r.event!r}; use one of: {', '.join(EVENTS)}")
        region = _inside(r.region, r.before)
        if region is None:
            raise ValueError("the region is empty or off the screen; it is x1, y1, x2, y2 with x1 < x2 and y1 < y2")
        if r.ignore:
            mask = _blank(Image.new("L", r.before.size, 255), r.ignore).crop(region)
            if mask.histogram()[255] * 5 < mask.width * mask.height:
                raise ValueError("the region changes all the time, so that says nothing; watch where only the event shows")
        if r.only_if and self._is_met is None:
            raise ValueError("only_if cannot be checked here; leave it out")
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
        if r.hold_ms is not None and not 0 <= r.hold_ms <= 1000:
            raise ValueError("hold_ms must be between 0 and 1000 milliseconds")
        if not math.isfinite(r.expires_s) or r.expires_s <= 0:
            raise ValueError("expires_s has to be more than 0")
        # A renewed conditional watch can keep its baseline, negative result and
        # pending check. A different guard, target or action starts a new watch.
        same = next((a for a in self._all if r.only_if and self._matches(a.reflex, r)), None)
        if replace:
            self._drop(*(a for a in self._all if a is not same))
        if same is None and len(self._all) >= self.MAX:
            raise ValueError(f"{self.MAX} conditions are set already, which is the most; disarm them first")
        self._ended.clear()
        if same is None:
            self._all.append(_Armed(r, time.monotonic() + r.expires_s))
        elif replace:
            same.ends = time.monotonic() + r.expires_s
            same.warned = False
        self._touched.set()

    @staticmethod
    def _matches(old: Reflex, new: Reflex) -> bool:
        return (old.region == new.region and old.event == new.event and old.color == new.color
                and old.action == new.action and old.only_if == new.only_if and old.unless == new.unless
                and old.hold_ms == new.hold_ms and old.ignore == new.ignore and old.intents == new.intents
                and old.expires_s == new.expires_s and old.before.size == new.before.size
                and (not old.unless or not _changed(old.before, new.before, old.unless, old.ignore)))

    def saw(self, frame: Frame) -> None:
        """Every frame, also while nothing is armed: to know what is always changing."""
        now = time.monotonic()
        while self._past and now - self._past[0][0] > 12:
            self._past.popleft()
        if not self._past or now - self._past[-1][0] >= 0.9:
            self._past.append((now, frame))

    def busy(self) -> list[Box]:
        """What is always changing now, for ``Reflex.ignore``. Takes a tenth of a second: not for the event loop."""
        past = list(self._past)
        key = tuple(frame.seq for _, frame in past)
        cached, boxes = self._busy_cache
        if key == cached:
            return list(boxes)
        images = []
        for _, frame in past:
            try:
                images.append(open_jpeg(frame.jpeg))
            except OSError:
                pass
        boxes = busy(images) if images else []
        self._busy_cache = key, boxes
        return list(boxes)

    def looked(self, frame: Frame) -> None:
        """The model was asked about this frame. Once anything else than the regions looks different from it,
        :meth:`wait` says "elsewhere", once: a model often forgets to name what its plan relies on."""
        if self._looked is None or self._looked.seq != frame.seq:
            self._looked, self._looked_image = frame, None
            self._looked_at = time.monotonic()
        self._rest_seen, self._elsewhere = frame.seq, False
        self._touched.set()

    def clear(self) -> None:
        self._drop(*self._all)
        self._ended.clear()
        self._touched.set()

    def _drop(self, *gone: _Armed) -> None:
        for a in gone:
            self._all.remove(a)
            a.invalidate(stop=True)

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
                # A newer frame may have arrived while the worker decoded this one.
                newest = self._newest()
                if newest and newest.seq > frame.seq and not any(a.verdict == "void" for a in self._all):
                    continue
            if outcome := self._outcome(frame):
                return outcome
            if self._all and not self._touched.is_set():
                await self._sleep(frame.seq if frame else -1)

    async def _judge(self, frame: Frame) -> None:
        """Compares the frame with every condition that has not seen it, away from the event loop."""
        came = time.monotonic()
        todo = [a for a in self._all if a.seen < frame.seq]

        looked, before = self._looked if self._rest_unseen(frame) else None, self._looked_image
        regions = [box for a in self._all for box in (a.reflex.region, *a.reflex.ignore)]

        def inspect(a: _Armed, image: Image.Image) -> str:
            r, last = a.reflex, a.last
            verdict = r.check(image)
            if verdict == "yes" and last is not None and not _changed(last, image, r.region, r.ignore):
                return "same"  # the pending check (or its negative result) still applies
            return verdict

        def look() -> tuple[Image.Image, list[str], Image.Image | None, bool]:
            image = open_jpeg(frame.jpeg)
            verdicts = [inspect(a, image) for a in todo]
            if not looked:
                return image, verdicts, before, False
            first = before or open_jpeg(looked.jpeg)
            return image, verdicts, first, _changed_outside(first, image, regions)

        try:
            image, verdicts, before, elsewhere = await asyncio.to_thread(look)
        except OSError as e:
            log.warning("frame %d cannot be read: %s", frame.seq, e)
            for a in todo:
                a.invalidate()
                a.seen = frame.seq
            self._rest_seen = max(self._rest_seen, frame.seq)
            return
        if looked and looked is self._looked:  # the model may have looked again meanwhile
            self._rest_seen, self._looked_image, self._elsewhere = frame.seq, before, elsewhere
        for a, verdict in zip(todo, verdicts):
            a.seen, a.frame, a.image, a.verdict = frame.seq, frame, image, verdict
            if verdict == "same":
                continue
            if a.last is not None:
                a.invalidate()
            if verdict != "yes":
                a.since = None
            elif a.since is None:
                a.since = came

    def _outcome(self, frame: Frame | None) -> Outcome | None:
        self._expire()
        now = time.monotonic()
        for a in self._all:
            if a.verdict == "void":
                self._drop(a)
                return Outcome("void", a.reflex, a.frame)
        for a in self._all:
            if a.checking is not None and a.checking.done():
                task, a.checking = a.checking, None
                answer = None if task.cancelled() else task.result()
                if a.last is None:
                    # The signal disappeared or changed while checking. Recheck only
                    # the latest eligible frame below, even if the old answer was yes.
                    log.debug("discarded superseded only_if result")
                    continue
                if answer:
                    return self._fired(a, a.frame)
                if answer is None:
                    self._drop(a)
                    return Outcome("unsure", a.reflex, a.frame)
        for a in self._all:
            if a.since is not None and a.checking is None and now >= self._due(a):
                if not a.reflex.only_if:
                    return self._fired(a, a.frame)
                self._check(a)
        if self._ended:
            return Outcome("expired", self._ended.pop(0), None)
        for a in self._all:
            if not a.warned and a.since is None and not a.checking and now >= a.ends - self._early(a):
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

    def _fired(self, a: _Armed, frame: Frame) -> Outcome:
        self._drop(*self._all)
        self._ended.clear()
        return Outcome("fired", a.reflex, frame, a.ends)

    def _due(self, a: _Armed) -> float:
        hold = self.HOLD_S if a.reflex.event == "changes" else 0.0
        if a.reflex.hold_ms is not None:
            hold = a.reflex.hold_ms / 1000
        return max(a.since + hold, a.checked_at + self.CHECK_GAP_S)

    def _check(self, a: _Armed) -> None:
        """Only a result for the current contents may fire. A change invalidates the pending request."""

        async def ask(frame: Frame) -> bool | None:
            try:
                return await within(self._is_met(a.reflex, frame), min(self.CHECK_S, a.ends - time.monotonic()))
            except Exception as e:
                log.warning("cannot check a condition: %s", e or type(e).__name__)
                return None

        task = asyncio.ensure_future(ask(a.frame))
        task.add_done_callback(lambda _: self._touched.set())
        a.checking = task
        a.last, a.checked_at, a.since = a.image, time.monotonic(), None

    def _rest_unseen(self, frame: Frame) -> bool:
        return bool(self._all and self._looked and self._rest_seen < frame.seq)

    async def _sleep(self, seq: int) -> None:
        """Until there is a newer frame, a condition was armed or cleared, or something is due."""
        due = []
        for a in self._all:
            due.append(a.ends)
            if a.since is not None and a.checking is None:
                due.append(self._due(a))
            elif not a.checking and not a.warned:
                due.append(a.ends - self._early(a))
        if self._elsewhere and all(a.since is None for a in self._all):
            due.append(self._looked_at + self._gap())
        timeout = max(min([*due, time.monotonic() + 30]) - time.monotonic(), 0.001)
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
        """The deadline applies even while debouncing or waiting for a model."""
        now = time.monotonic()
        for a in list(self._all):
            if now >= a.ends:
                self._drop(a)
                self._ended.append(a.reflex)
