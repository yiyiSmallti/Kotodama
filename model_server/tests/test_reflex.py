import asyncio
import io
import random
import time

import pytest
from PIL import Image, ImageDraw, ImageFont

from kotodama_model import reflex
from kotodama_model.protocol import Frame
from kotodama_model.reflex import Reflex, Reflexes, open_jpeg

SIZE = (1280, 720)
REGION = (600, 20, 1000, 120)
UNLESS = (40, 150, 1240, 700)
QUALITIES = [(70, 70), (70, 85), (85, 70), (75, 80)]


def jpeg(image, quality=80):
    out = io.BytesIO()
    image.save(out, "JPEG", quality=quality)
    return out.getvalue()


def text(draw, at, words, size=14, fill="white"):
    draw.text(at, words, font=ImageFont.load_default(size), fill=fill)


def desk(door=False, standby="S16", lamp=None, extra=None):
    """A dark screen with a door sign in REGION and a list of words in UNLESS."""
    image = Image.new("RGB", SIZE, (30, 34, 42))
    d = ImageDraw.Draw(image)
    d.rectangle((620, 30, 980, 110), fill=(200, 160, 40) if door else (60, 60, 70))
    text(d, (640, 50), "STREET DOOR: " + ("OPEN" if door else "closed"), 22)
    r = random.Random(1)
    for y in range(160, 630, 24):
        text(d, (50, y), "".join(r.choice("abc defgh ijk lmnop") for _ in range(110)))
    d.rectangle((60, 640, 300, 690), fill=(120, 20, 160))
    text(d, (80, 650), standby + " STANDBY")
    if lamp:
        d.ellipse((960, 90, 968, 98), fill=lamp)
    if extra:
        extra(d)
    return image


CLOSED = desk()


def plan(**changes):
    given = dict(region=REGION, event="changes", action={"type": "click"}, label="press", before=CLOSED)
    return Reflex(**{**given, **changes})


class Screen:
    """What a session offers: the newest frame, and a wait for the next one."""

    def __init__(self, image=CLOSED):
        self.frame, self.new = None, asyncio.Event()
        self.show(image)
        self.reflexes = Reflexes(lambda: self.frame, self.wait_newer)

    def show(self, image, quality=80):
        self.show_jpeg(jpeg(image, quality))

    def show_jpeg(self, data):
        self.frame = Frame(self.frame.seq + 1 if self.frame else 0, 0, *SIZE, data)
        self.new.set()

    async def wait_newer(self, seq, timeout):
        end = time.monotonic() + timeout
        while self.frame.seq <= seq:
            self.new.clear()
            try:
                await asyncio.wait_for(self.new.wait(), max(end - time.monotonic(), 0))
            except asyncio.TimeoutError:
                return None
        return self.frame

    async def outcome(self, within=1.0):
        try:
            return await asyncio.wait_for(self.reflexes.wait(), within)
        except asyncio.TimeoutError:
            return None


# --- comparing ---


@pytest.mark.parametrize("a, b", QUALITIES)
def test_jpeg_noise_is_no_change(a, b):
    before, now = open_jpeg(jpeg(CLOSED, a)), open_jpeg(jpeg(CLOSED, b))
    assert plan(before=before, region=(0, 0, 640, 720), unless=(640, 0, 1280, 720)).check(now) == "no"
    # The edges of an area do not line up with the blocks of the JPEG, and next to it anything may happen.
    other = desk(extra=lambda d: d.rectangle((0, 0, 619, 150), fill="red"))
    assert plan(before=before, region=(623, 33, 977, 107)).check(open_jpeg(jpeg(other, b))) == "no"


@pytest.mark.parametrize("a, b", QUALITIES)
def test_small_things_count(a, b):
    def check(old, new, **changes):
        return plan(before=open_jpeg(jpeg(old, a)), **changes).check(open_jpeg(jpeg(new, b)))

    assert check(CLOSED, desk(door=True)) == "yes"
    assert check(desk(lamp=(110, 110, 110)), desk(lamp=(0, 200, 0))) == "yes"
    assert check(desk(lamp=(200, 0, 0)), desk(lamp=(0, 130, 0))) == "yes"
    assert check(*(desk(extra=lambda d: text(d, (640, 85), word, 12)) for word in ("Off", "On"))) == "yes"
    assert check(CLOSED, desk(standby="S18"), unless=UNLESS) == "void"
    assert check(*(desk(extra=lambda d: text(d, (640, 85), word)) for word in ("3 left", "8 left"))) == "yes"


@pytest.mark.parametrize("a, b", QUALITIES)
def test_a_blinking_caret_does_not_count(a, b):
    old = open_jpeg(jpeg(CLOSED, a))
    for x in range(701, 709, 2):
        for width in (1, 2):
            caret = desk(extra=lambda d: d.rectangle((x, 80, x + width - 1, 97), fill="white"))
            assert plan(before=old).check(open_jpeg(jpeg(caret, b))) == "no"
    typed = desk(extra=lambda d: (d.rectangle((702, 80, 703, 97), fill="white"), text(d, (680, 80), "ab")))
    assert plan(before=old).check(open_jpeg(jpeg(typed, b))) == "yes"


def test_becomes_color():
    r = plan(region=(620, 30, 980, 110), event="becomes_color", color=(220, 170, 30))
    assert r.check(open_jpeg(jpeg(CLOSED))) == "no"
    assert r.check(open_jpeg(jpeg(desk(door=True)))) == "yes"
    assert r.check(desk(extra=lambda d: d.rectangle((620, 30, 980, 110), fill=(200, 30, 30)))) == "no"


def test_void_wins_and_another_screen_size_is_void():
    r = plan(unless=UNLESS)
    assert r.check(desk(door=True)) == "yes"
    assert r.check(desk(door=True, standby="S18")) == "void"
    assert r.check(CLOSED.resize((1024, 576))) == "void"


# --- arming ---


@pytest.mark.parametrize(
    "changes, reason",
    [
        ({"region": (700, 50, 700, 90)}, "empty"),
        ({"region": (1300, 50, 1400, 90)}, "off the screen"),
        ({"unless": (50, 50, 40, 40)}, "empty"),
        ({"unless": (0, 0, 1280, 720)}, "covers the region itself"),
        ({"event": "explodes"}, "unknown event"),
        ({"event": "becomes_color"}, "needs a color"),
        ({"event": "becomes_color", "region": (630, 85, 970, 105), "color": (60, 60, 70)}, "already"),
        ({"expires_s": 0}, "more than 0"),
    ],
)
def test_nonsense_is_refused_with_a_reason(changes, reason):
    reflexes = Screen().reflexes
    with pytest.raises(ValueError, match=reason):
        reflexes.arm(plan(**changes))
    assert reflexes.armed == []


def test_three_at_most():
    reflexes = Screen().reflexes
    for _ in range(3):
        reflexes.arm(plan())
    with pytest.raises(ValueError, match="3 conditions"):
        reflexes.arm(plan())
    assert len(reflexes.armed) == 3
    reflexes.clear()
    reflexes.arm(plan())


# --- waiting ---


def test_fires_on_a_screen_that_then_stands_still_and_disarms_all():
    async def go():
        screen = Screen()
        r, other = plan(unless=UNLESS), plan(region=(0, 0, 300, 100))
        screen.reflexes.arm(other)
        screen.reflexes.arm(r)
        waiting = asyncio.create_task(screen.outcome())
        await asyncio.sleep(0.1)
        assert not waiting.done()
        screen.show(desk(door=True))
        start = time.monotonic()
        got = await waiting
        took = time.monotonic() - start
        assert (got.kind, got.reflex, got.frame.seq) == ("fired", r, 1)
        assert Reflexes.HOLD_S - 0.01 <= took < 0.6
        assert screen.reflexes.armed == []

    asyncio.run(go())


def test_says_once_that_the_rest_of_the_screen_changed():
    async def go():
        screen = Screen()
        screen.reflexes.GAP_S = 0.2
        screen.reflexes.arm(plan())
        screen.reflexes.looked(screen.frame)
        assert await screen.outcome(0.3) is None

        def red(d):
            d.rectangle((900, 640, 1000, 690), fill="red")

        screen.show(desk(extra=red))
        assert (await screen.outcome()).kind == "elsewhere"
        assert await screen.outcome(0.3) is None  # until the model has looked again
        assert screen.reflexes.armed
        screen.reflexes.looked(screen.frame)
        assert await screen.outcome(0.3) is None
        screen.show(desk(door=True, extra=red))
        assert (await screen.outcome()).kind == "fired"

    asyncio.run(go())


def test_a_flicker_does_not_fire():
    async def go():
        screen = Screen()
        screen.reflexes.arm(plan())
        opened, closed = jpeg(desk(door=True)), jpeg(CLOSED)
        waiting = asyncio.create_task(screen.outcome(0.4))
        await asyncio.sleep(0.05)
        screen.show_jpeg(opened)
        await asyncio.sleep(0.07)
        screen.show_jpeg(closed)
        assert await waiting is None
        assert len(screen.reflexes.armed) == 1

    asyncio.run(go())


def test_what_changed_before_arming_counts():
    async def go():
        screen = Screen(desk(door=True))
        screen.reflexes.arm(plan())
        assert (await screen.outcome()).kind == "fired"

    asyncio.run(go())


def test_void_disarms_only_that_one_and_wins_over_yes():
    async def go():
        screen = Screen(desk(door=True, standby="S18"))
        r, other = plan(unless=UNLESS), plan(region=(0, 0, 300, 100))
        screen.reflexes.arm(r)
        screen.reflexes.arm(other)
        got = await screen.outcome()
        assert (got.kind, got.reflex) == ("void", r)
        assert screen.reflexes.armed == [other]
        assert await screen.outcome(0.3) is None

    asyncio.run(go())


def test_expiring_then_expired(monkeypatch):
    monkeypatch.setattr(Reflexes, "EARLY_S", 0.3)

    async def go():
        screen = Screen()
        r = plan(expires_s=0.5)
        screen.reflexes.arm(r)
        start = time.monotonic()
        got = await screen.outcome()
        assert (got.kind, got.reflex) == ("expiring", r)
        assert 0.19 <= time.monotonic() - start < 0.4
        assert screen.reflexes.armed == [r]
        got = await screen.outcome()
        assert (got.kind, got.reflex, got.frame) == ("expired", r, None)
        assert 0.49 <= time.monotonic() - start < 0.8
        assert screen.reflexes.armed == []
        assert await screen.outcome(0.1) is None  # each is said once

        # A short one is announced at once, and still fires while the model is thinking.
        screen.reflexes.arm(plan(expires_s=0.29))
        assert (await screen.outcome(0.15)).kind == "expiring"
        screen.show(desk(door=True))
        assert (await screen.outcome()).kind == "fired"

    asyncio.run(go())


def test_expired_while_nobody_waited():
    async def go():
        screen = Screen()
        r = plan(expires_s=0.02)

        async def ended():
            screen.reflexes.arm(r)
            await asyncio.sleep(0.04)

        await ended()
        assert screen.reflexes.armed == []
        got = await screen.outcome()
        assert (got.kind, got.reflex) == ("expired", r)
        assert await screen.outcome(0.05) is None

        await ended()
        screen.reflexes.clear()
        assert await screen.outcome(0.05) is None

        await ended()
        screen.reflexes.arm(plan())
        assert await screen.outcome(0.1) is None

        await ended()  # with another one still armed
        assert (await screen.outcome()).kind == "expired"
        assert len(screen.reflexes.armed) == 1

    asyncio.run(go())


def test_cancelled_and_called_again():
    async def go():
        screen = Screen()
        screen.reflexes.arm(plan())
        assert await screen.outcome(0.05) is None
        screen.show(desk(door=True))
        start = time.monotonic()
        while (got := await screen.outcome(0.05)) is None:  # cancelled again and again within the hold
            assert time.monotonic() - start < 1
        assert got.kind == "fired"

    asyncio.run(go())


def test_arming_and_clearing_while_waiting():
    async def go():
        screen = Screen(desk(door=True))
        waiting = asyncio.create_task(screen.outcome(1.5))
        await asyncio.sleep(0.05)
        screen.reflexes.arm(plan(region=(0, 0, 300, 100)))
        await asyncio.sleep(0.05)
        screen.reflexes.arm(plan())
        await asyncio.sleep(0.05)  # it is "yes" by now, but not for long enough
        screen.reflexes.clear()
        await asyncio.sleep(0.25)
        assert not waiting.done()
        screen.reflexes.arm(plan())
        assert (await waiting).kind == "fired"

    asyncio.run(go())


def test_nothing_is_decoded_when_nothing_is_armed(monkeypatch):
    decoded = []
    monkeypatch.setattr(reflex, "open_jpeg", lambda data: decoded.append(1) or open_jpeg(data))

    async def go():
        screen = Screen()
        waiting = asyncio.create_task(screen.outcome(0.3))
        for _ in range(5):
            await asyncio.sleep(0.02)
            screen.show(CLOSED)
        assert await waiting is None
        assert decoded == []
        screen.reflexes.arm(plan())
        await screen.outcome(0.2)
        assert len(decoded) == 1  # and a screen that stands still only once

    asyncio.run(go())


def test_a_broken_frame_is_passed_over():
    async def go():
        screen = Screen()
        screen.reflexes.arm(plan())
        screen.show_jpeg(b"no picture")
        assert await screen.outcome(0.1) is None
        screen.show(desk(door=True))
        assert (await screen.outcome()).kind == "fired"

    asyncio.run(go())
