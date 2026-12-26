"""Notices repeated ineffective actions, repeated inputs and alternating loops.

    tried = Tried()
    tried.add(action, "left_click(500, 300)", frame.jpeg, (1280, 720))   # after success, with the pre-action screen
    tried.failed(frame.jpeg)          # those that did nothing, REPEATS times or more; set ``told`` once the model knows
    tried.refuse(action, frame.jpeg)  # raises ValueError for one it was told of

"Nothing" is what :mod:`reflex` calls no change: a blinking caret and a small clock
do not count, everything else does, however small, so that a checkbox or one more
digit is enough to go on. A separate short history catches loops that change the picture.

Typing is watched in one more way, as it always changes the screen: the same text
``TYPED`` times in a row is a loop, such as one command in a terminal over and over.
Enter, waiting, looking and clicks on the same places in between do not make it another try;
anything else does, such as Tab or a click somewhere new, as the text then goes elsewhere.

    tried.typed_again()               # that text, if any; set ``told`` as above, and ``refuse`` stops it too
"""

from __future__ import annotations

import time
from collections import deque
from dataclasses import dataclass, field
from typing import Callable

from PIL import Image

from .computer_use import MODIFIERS
from .reflex import Box, _changed, open_jpeg

REPEATS = 2
WINDOW_S = 20.0
SHOTS = 3  # pictures kept for each action
FORGET_S = 30.0  # a program that was busy may listen by now
NEAR = 0.01  # of the longer side of the screen: two clicks closer than that are meant for the same thing
TYPED = 3
TYPED_FORGET_S = 60.0  # longer than FORGET_S, as typing, Enter and a look at the result are a step each
MIN_TYPED = 2  # characters: a single one may be a move in a game, or one digit of many
# A larger part of the screen that always moves is a game or a film, and an action may well work in there.
MAX_BUSY = 0.02

# To wait is not to try something, and where the pointer goes is not always to be seen.
_IGNORED = ("wait", "mouse_move")
_ENTER = ("enter", "return", "kp_enter")
_FUNCTION_KEYS = {f"f{i}" for i in range(1, 13)}


class LoopBlocked(ValueError):
    """An input loop, even if the screen changed after every action."""


def _signature(action: dict, field_index: int) -> dict:
    if action["type"] == "type_text":
        return {**action, "field": field_index}
    if action["type"] != "key":
        return action
    keys = [k.strip().lower() for k in action["combo"].split("+")]
    mods = sorted({MODIFIERS[k] for k in keys if k in MODIFIERS})
    rest = [k if k not in ("enter", "kp_enter") else "return" for k in keys if k not in MODIFIERS]
    if rest == ["tab"] and mods in ([], ["shift"]):
        return {"type": "field_traversal", "field": field_index, "modifiers": mods}
    return {"type": "key", "modifiers": mods, "keys": rest}


def visual_change(before: bytes, after: bytes, ignore: Callable[[Image.Image], list[Box]] | None = None) -> bool | None:
    """An observed change between two frames, without inferring whether the action succeeded."""
    try:
        a = open_jpeg(before)
        if before == after:
            return False
        b = open_jpeg(after)
        return a.size != b.size or _changed(a, b, (0, 0, *b.size), ignore(b) if ignore else ())
    except OSError:
        return None


def same(a, b, near: float) -> bool:
    """Whether two actions are the same, apart from a few pixels."""
    if isinstance(a, dict) and isinstance(b, dict):
        if set(a) == set(b) == {"x", "y"}:
            return abs(a["x"] - b["x"]) <= near and abs(a["y"] - b["y"]) <= near
        return set(a) == set(b) and all(same(a[k], b[k], near) for k in a)
    return a == b


@dataclass
class _Try:
    action: dict
    what: str
    shots: list[bytes] = field(default_factory=list)  # the screen before each time, the newest last
    times: int = 0
    last: float = 0.0
    told: bool = False


@dataclass
class _Typed(_Try):
    """A text typed several times in a row."""

    between: list[dict] = field(default_factory=list)  # the clicks from one time to the next
    since: list[dict] = field(default_factory=list)  # those after the last time


class Tried:
    """The actions of one task. The methods take some hundredths of a second when there is a picture to compare."""

    def __init__(self, busy: Callable[[], list[Box]] | None = None):
        """``busy`` finds what is always changing on the screen, see :meth:`Reflexes.busy`."""
        self._busy = busy
        self._near = 0.0
        self.clear()

    def clear(self) -> None:
        self._typed: _Typed | None = None
        self._field = 0
        self._uncertain: dict | None = None
        self._all: list[_Try] = []
        self._recent: deque[tuple[float, dict]] = deque()
        self._blocked: deque[tuple[float, dict]] = deque()

    @property
    def has_uncertain_action(self) -> bool:
        return self._uncertain is not None

    def mark_uncertain(self, action: dict, size: tuple[int, int]) -> None:
        """An interrupted send may already have taken effect. Don't count it as a success."""
        if action["type"] not in _IGNORED:
            self._near = NEAR * max(size)
            self._uncertain = _signature(action, self._field)

    def check_uncertain(self, action: dict) -> None:
        prior = self._uncertain
        if prior is None:
            return
        sig = _signature(action, self._field)
        submit = prior["type"] == "type_text" and sig["type"] == "key" and sig["keys"] == ["return"]
        if submit or same(prior, sig, self._near):
            raise LoopBlocked("previous action outcome unknown. Check the result before retrying or submitting")

    def _expire(self, now: float) -> None:
        for entries in (self._recent, self._blocked):
            while entries and now - entries[0][0] >= WINDOW_S:
                entries.popleft()

    def _find(self, action: dict) -> _Try | None:
        return next((t for t in self._all if same(t.action, action, self._near)), None)

    def add(self, action: dict, what: str, screen: bytes, size: tuple[int, int]) -> bool:
        """Record a completed action. True if it completed an A-B-A-B cycle."""
        if action["type"] in _IGNORED:
            return False
        if action["type"] != "zoom":
            self._uncertain = None
        self._near = NEAR * max(size)
        self._follow_typing(action, what)
        if not (t := self._find(action)):
            self._all.append(t := _Try(action, what))
        t.shots = [*t.shots, screen][-SHOTS:]
        t.times += 1
        t.last = time.monotonic()
        self._expire(t.last)
        sig = _signature(action, self._field)
        if sig["type"] == "field_traversal":
            # Each successful field traversal starts a new text target. Keep other limits intact.
            self._field += 1
        self._recent.append((t.last, sig))
        if len(self._recent) >= 4:
            a, b, c, d = (self._recent[i][1] for i in range(-4, 0))
            if same(a, c, self._near) and same(b, d, self._near) and not same(a, b, self._near):
                self._blocked.extend((t.last, s) for s in (a, b, c, d))
                return True
        return False

    def _follow_typing(self, action: dict, what: str) -> None:
        if action["type"] == "type_text" and len(action["text"].strip()) >= MIN_TYPED:
            if not self._goes_on(action):
                self._typed = _Typed(action, what)
            t = self._typed
            if t.times == 1:
                t.between = t.since
            t.since = []
            t.times += 1
            t.last = time.monotonic()
        elif self._typed and action["type"] == "click":
            self._typed.since.append(action)
        elif action["type"] != "zoom" and not (action["type"] == "key" and action["combo"].lower() in _ENTER):
            self._typed = None

    def _goes_on(self, action: dict) -> bool:
        """Whether to do this now is to type the last text once more, in the same place."""
        t = self._typed
        return (
            t is not None
            and action["type"] == "type_text"
            and action["text"].strip() == t.action["text"].strip()
            and time.monotonic() - t.last < TYPED_FORGET_S
            and (t.times == 1 or all(any(same(c, b, self._near) for b in t.between) for c in t.since))
        )

    def typed_again(self) -> _Try | None:
        """The text that was typed ``TYPED`` times in a row or more, as long as once more would be the same again."""
        t = self._typed
        return t if t and t.times >= TYPED and self._goes_on(t.action) else None

    def suspects(self) -> bool:
        """Whether anything was done twice: if not, there is no need to compare pictures."""
        now = time.monotonic()
        self._all = [t for t in self._all if now - t.last < FORGET_S]
        return any(t.times >= REPEATS for t in self._all)

    def failed(self, screen: bytes) -> list[_Try]:
        """What was done ``REPEATS`` times or more and has changed nothing up to this screen."""
        if not self.suspects():
            return []
        found = [t for t in self._all if t.times >= REPEATS]
        try:
            now = open_jpeg(screen)
            ignore = self._ignore(now)
            return [t for t in found if self._nothing_since(t, now, ignore)]
        except OSError:
            return []  # a frame that cannot be read says nothing

    def visual_change(self, before: bytes, screen: bytes) -> bool | None:
        """Apply the same busy-region mask as failed(), including its large-animation fallback."""
        return visual_change(before, screen, self._ignore)

    def moved_on(self, before: bytes, screen: bytes) -> bool:
        """Whether the screen is another one by now. No if much of it moves all the time, as that says nothing."""
        try:
            a, b = open_jpeg(before), open_jpeg(screen)
        except OSError:
            return False
        if a.size == b.size and not _changed(a, b, (0, 0, *b.size)):
            return False
        boxes = self._busy() if self._busy else []
        if self._much(boxes, b):
            return False
        return a.size != b.size or _changed(a, b, (0, 0, *b.size), boxes)

    def refuse(self, action: dict, screen: bytes, *, visual: bool = True) -> None:
        """Raises ``ValueError``, in words for the model, if the action has just failed that often."""
        self._expire(time.monotonic())
        sig = _signature(action, self._field)
        if any(same(sig, s, self._near) for _, s in self._blocked):
            raise LoopBlocked("both actions in an A-B-A-B loop are blocked. Try another approach")
        # Individual navigation and editing keys (Tab, arrows, Return, ...) often need repeating.
        shortcut = sig["type"] == "key" and (sig["modifiers"] or any(k in _FUNCTION_KEYS for k in sig["keys"]))
        if sig["type"] == "type_text" or shortcut:
            if sum(s == sig for _, s in self._recent) >= REPEATS:
                raise LoopBlocked(f"same input already sent twice in {WINDOW_S:g}s. Check the result and change approach")
        if (t := self.typed_again()) and t.told and self._goes_on(action):
            raise LoopBlocked(f"the same text was typed {t.times} times in a row; read what the screen shows, "
                             "and do something else")
        if not visual:
            return
        t = self._find(action)
        if t and t.told and any(t is f for f in self.failed(screen)):
            raise ValueError(f"it was done {t.times} times and the screen did not change; do something else, "
                             "or wait if it may still be loading")

    def _ignore(self, now: Image.Image) -> list[Box]:
        boxes = self._busy() if self._busy else []
        return [] if self._much(boxes, now) else boxes

    @staticmethod
    def _much(boxes: list[Box], now: Image.Image) -> bool:
        return sum((x2 - x1) * (y2 - y1) for x1, y1, x2, y2 in boxes) > MAX_BUSY * now.width * now.height

    def _nothing_since(self, t: _Try, now: Image.Image, ignore: list[Box]) -> bool:
        """Forgets the times that did change something."""
        for i in range(len(t.shots) - 1, -1, -1):
            before = open_jpeg(t.shots[i])
            if before.size != now.size or _changed(before, now, (0, 0, *now.size), ignore):
                t.shots = t.shots[i + 1 :]
                t.times = len(t.shots)
                t.told = False
                break
        return t.times >= REPEATS
