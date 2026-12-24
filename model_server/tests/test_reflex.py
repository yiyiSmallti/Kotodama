import asyncio
import io
import random
import time

import pytest
from PIL import Image, ImageDraw, ImageFont

from kotodama_model import reflex
from kotodama_model.protocol import Frame
from kotodama_model.reflex import busy, open_jpeg, Reflex, Reflexes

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
        screen.reflexes.arm(plan(expires_s=0.6))
        assert (await screen.outcome(0.45)).kind == "expiring"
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


# --- what is always changing ---

LINE = (40, 640, 900, 700)


def clock(t, line="", caret=False):
    image = Image.new("RGB", SIZE, (30, 34, 42))
    d = ImageDraw.Draw(image)
    text(d, (1100, 20), f"00:{t // 60:02}:{t % 60:02}", 24)
    text(d, (60, 660), line, 20)
    if caret:
        d.rectangle((300, 300, 301, 318), fill="white")
    return image


def test_a_clock_is_always_changing_down_to_its_tens_but_news_are_not():
    [box] = busy([clock(t, f"news {t // 3}") for t in range(4, 10)])
    assert box[0] <= 1100 and box[2] >= 1200 and box[3] < 100
    before, after = clock(9), clock(70)
    for region in ((1080, 0, 1270, 60), (600, 0, 1270, 200)):
        assert plan(region=region, before=before).check(after) == "yes"
        assert plan(region=region, before=before, ignore=[box]).check(after) == "no"
    assert plan(region=LINE, unless=(600, 0, 1270, 200), before=before, ignore=[box]).check(after) == "no"
    assert plan(region=LINE, before=before, ignore=[box]).check(clock(70, "news")) == "yes"


def test_a_caret_or_a_short_history_is_nothing_to_ignore():
    assert busy([Image.new("RGB", SIZE)] * 6) == []
    assert busy([clock(1, caret=bool(i % 2)) for i in range(8)]) == []
    assert busy([clock(t) for t in range(3)]) == []


def test_a_condition_on_nothing_but_a_clock_is_refused():
    reflexes = Screen().reflexes
    ignore = busy([clock(t) for t in range(6)])
    with pytest.raises(ValueError, match="all the time"):
        reflexes.arm(plan(region=(1090, 15, 1210, 50), before=clock(5), ignore=ignore))
    reflexes.arm(plan(region=LINE, before=clock(5), ignore=ignore))


def test_the_past_is_kept_about_a_second_apart(monkeypatch):
    now = [100.0]
    monkeypatch.setattr("kotodama_model.reflex.time.monotonic", lambda: now[0])
    reflexes = Screen().reflexes
    for i in range(80):
        now[0] += 0.125
        reflexes.saw(Frame(i, 0, *SIZE, jpeg(clock(i // 8), 80)))
    assert len(reflexes._past) == 9
    [box] = reflexes.busy()
    assert box[0] <= 1100


# --- only_if ---


class Judge:
    """Answers from what the frame says, each after a while."""

    def __init__(self, screen, answers, takes=0.2):
        self.answers, self.takes, self.asked, self.cancelled = answers, takes, [], 0
        screen.reflexes._is_met = self

    async def __call__(self, reflex, frame):
        self.asked.append(frame.seq)
        try:
            await asyncio.sleep(self.takes)
        except asyncio.CancelledError:
            self.cancelled += 1
            raise
        answer = self.answers[frame.seq]
        if isinstance(answer, Exception):
            raise answer
        return answer


def conditional(**changes):
    return plan(region=LINE, before=clock(0), only_if="it is done", **changes)


def test_the_wrong_change_does_not_fire_and_the_right_one_does_later():
    async def go():
        screen = Screen(clock(0))
        judge = Judge(screen, {1: False, 2: True})
        screen.reflexes.arm(conditional())
        screen.show(clock(0, "something else"))
        assert await screen.outcome(0.6) is None and screen.reflexes.armed
        screen.show(clock(0, "it is done"))
        got = await screen.outcome()
        assert (got.kind, got.frame.seq, judge.asked) == ("fired", 2, [1, 2])
        assert screen.reflexes.armed == []

    asyncio.run(go())


def test_an_obsolete_negative_does_not_suppress_the_latest_frame():
    async def go():
        screen = Screen(clock(0))
        judge = Judge(screen, {1: False, 2: True}, takes=0.8)
        screen.reflexes.CHECK_GAP_S = 0.1
        screen.reflexes.arm(conditional())
        screen.show(clock(0, "something else"))
        assert await screen.outcome(0.3) is None
        screen.show(clock(0, "it is done"))
        assert await screen.outcome(0.3) is None and judge.asked == [1]
        got = await screen.outcome(2)
        assert (got.kind, got.frame.seq, judge.asked, judge.cancelled) == ("fired", 2, [1, 2], 0)

    asyncio.run(go())


@pytest.mark.parametrize("answer", [None, RuntimeError("no server")])
def test_without_an_answer_the_model_is_to_look_itself(answer):
    async def go():
        screen = Screen(clock(0))
        Judge(screen, {1: answer}, takes=0)
        screen.reflexes.arm(conditional())
        screen.show(clock(0, "it is done"))
        assert (await screen.outcome()).kind == "unsure"
        assert screen.reflexes.armed == []

    asyncio.run(go())


def test_a_check_ends_with_its_plan():
    async def go():
        for end in ("clear", "void"):
            screen = Screen(clock(0))
            judge = Judge(screen, {1: True}, takes=0.5)
            screen.reflexes.arm(conditional(unless=(1050, 0, 1280, 100)))
            screen.show(clock(0, "it is done"))
            assert await screen.outcome(0.3) is None and judge.asked == [1]
            if end == "clear":
                screen.reflexes.clear()
                assert await screen.outcome(0.6) is None
            else:
                screen.show(clock(8, "it is done"))
                assert (await screen.outcome()).kind == "void"
                assert await screen.outcome(0.6) is None
            assert judge.cancelled == 1

    asyncio.run(go())


def test_a_color_that_stays_is_checked_once():
    async def go():
        screen = Screen(CLOSED)
        judge = Judge(screen, {1: False, 3: True}, takes=0)
        r = plan(event="becomes_color", color=(200, 160, 40), only_if="it is the street door")
        screen.reflexes.arm(r)
        screen.show(desk(door=True))
        assert await screen.outcome(0.8) is None and judge.asked == [1]
        screen.show(CLOSED)
        assert await screen.outcome(0.2) is None
        screen.show(desk(door=True))
        assert (await screen.outcome()).kind == "fired"

    asyncio.run(go())


def test_only_if_needs_somebody_to_ask():
    with pytest.raises(ValueError, match="cannot be checked"):
        Screen().reflexes.arm(conditional())


def test_expiry_cancels_pending_check_and_preempts_debounce():
    async def go():
        screen = Screen(desk(door=True))
        judge = Judge(screen, {0: True}, takes=1.2)
        screen.reflexes.arm(plan(only_if="door open", expires_s=0.55))
        got = await screen.outcome(1.6)
        assert got.kind == "expired" and not screen.reflexes.armed
        await asyncio.sleep(0.01)
        assert judge.asked == [0] and judge.cancelled == 1
        screen.reflexes.arm(plan(expires_s=0.08))
        assert (await screen.outcome()).kind == "expired"

    asyncio.run(go())


@pytest.mark.parametrize("event", ["changes", "becomes_color"])
def test_only_if_answer_cannot_fire_after_the_signal_is_gone(event):
    async def go():
        screen = Screen()
        judge = Judge(screen, {1: True, 3: True}, takes=0.35)
        screen.reflexes.arm(plan(event=event, color=(200, 160, 40), only_if="door open"))
        screen.show(desk(door=True))
        assert await screen.outcome(0.27) is None and judge.asked == [1]
        screen.show(CLOSED)
        assert await screen.outcome(0.55) is None
        assert judge.cancelled == 0 and screen.reflexes.armed
        screen.show(desk(door=True))
        got = await screen.outcome()
        assert (got.kind, got.frame.seq) == ("fired", 3)

    asyncio.run(go())


def test_new_contents_in_same_color_supersede_check_but_other_regions_do_not():
    async def go():
        screen = Screen()
        judge = Judge(screen, {1: True, 2: True}, takes=0.35)
        screen.reflexes.CHECK_GAP_S = 0
        screen.reflexes.arm(plan(event="becomes_color", color=(200, 160, 40), only_if="right label"))
        screen.show(desk(door=True))
        assert await screen.outcome(0.25) is None and judge.asked == [1]
        screen.show(desk(door=True, lamp="red"))
        assert await screen.outcome(0.25) is None and judge.asked == [1, 2]
        screen.show(desk(door=True, lamp="red", standby="S18"))
        got = await screen.outcome()
        assert (got.kind, got.frame.seq, judge.cancelled) == ("fired", 3, 0)

    asyncio.run(go())


def test_only_if_coalesces_a_burst_and_renewal_and_never_fires_a_stale_yes():
    async def go():
        screen = Screen(clock(0))
        release = asyncio.Event()
        requests = []

        async def check(reflex, frame):
            requests.append(frame.seq)
            if len(requests) == 1:
                await release.wait()
                return True
            return False

        watches = screen.reflexes
        watches._is_met = check
        watches.CHECK_GAP_S = 0
        watches.arm(conditional(hold_ms=0))
        screen.show(clock(0, "possible"))
        assert await screen.outcome(0.1) is None and requests == [1]
        pending = watches._all[0].checking
        for n in range(2, 10):
            screen.show(clock(0, "different " + str(n)))
            await watches._judge(screen.frame)
            assert watches._outcome(screen.frame) is None
        watches.arm(conditional(hold_ms=0), replace=True)
        watches.arm(conditional(hold_ms=0))
        assert len(watches.armed) == 1 and watches._all[0].checking is pending
        assert requests == [1] and not pending.done()
        release.set()
        assert await screen.outcome(0.15) is None
        assert requests == [1, 9] and not pending.cancelled()
        watches.arm(conditional(hold_ms=0), replace=True)
        screen.show(clock(1, "different 9"))
        assert await screen.outcome(0.15) is None and requests == [1, 9]

    asyncio.run(go())


def test_replacing_the_action_retires_the_old_condition():
    async def go():
        screen = Screen(clock(0))
        judge = Judge(screen, {1: True}, takes=0.4)
        screen.reflexes.arm(conditional(hold_ms=0))
        screen.show(clock(0, "it is done"))
        assert await screen.outcome(0.15) is None
        screen.reflexes.arm(conditional(hold_ms=0, action={"type": "key"}), replace=True)
        got = await screen.outcome()
        assert got.reflex.action == {"type": "key"} and judge.cancelled == 1

    asyncio.run(go())


def test_explicit_debounce_and_instant_color_default():
    async def go():
        screen = Screen(desk(door=True))
        screen.reflexes.HOLD_S = 2
        for r in [plan(hold_ms=0), plan(event="becomes_color", color=(200, 160, 40))]:
            screen.reflexes.arm(r)
            assert (await screen.outcome(0.5)).kind == "fired"
        screen.reflexes.arm(plan(event="becomes_color", color=(200, 160, 40), hold_ms=250))
        assert await screen.outcome(0.1) is None
        assert (await screen.outcome()).kind == "fired"
        for invalid in (-1, float("nan"), 1001):
            with pytest.raises(ValueError, match="hold_ms"):
                screen.reflexes.arm(plan(hold_ms=invalid))

    asyncio.run(go())
