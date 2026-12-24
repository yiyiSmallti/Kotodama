import io

import pytest
from PIL import Image, ImageDraw

from kotodama_model import stuck
from kotodama_model.stuck import Tried, same

SIZE = (1280, 720)


def screen(*boxes):
    image = Image.new("RGB", SIZE, (40, 44, 52))
    for box in boxes:
        ImageDraw.Draw(image).rectangle(box, fill="white")
    out = io.BytesIO()
    image.save(out, "JPEG", quality=80)
    return out.getvalue()


def click(x, y=300, **more):
    return {"type": "click", "at": {"x": x, "y": y}, "button": "left", "count": 1, **more}


A, B = screen(), screen((600, 300, 612, 312))


def tried(*steps, busy=None):
    t = Tried(busy)
    for action, before in steps:
        t.add(action, "it", before, SIZE)
    return t


def test_what_is_the_same_action():
    assert same(click(500), click(510), 12.8) and not same(click(500), click(520), 12.8)
    assert not same(click(500), click(500, count=2), 12.8)
    assert not same({"type": "type_text", "text": "a"}, {"type": "type_text", "text": "b"}, 12.8)


def test_fails_after_two_times_without_a_change():
    t = tried((click(500), A))
    assert not t.suspects() and t.failed(A) == []
    t.add(click(504), "it", A, SIZE)
    [f] = t.failed(A)
    t.refuse(click(500), A)  # the model has not been told yet
    f.told = True
    with pytest.raises(ValueError, match="2 times"):
        t.refuse(click(500), A)
    t.refuse(click(700), A)
    t.refuse(click(500), B)  # the screen has just changed
    assert t.failed(B) == []
    t.refuse(click(500), B)


def test_a_change_in_between_counts():
    assert tried((click(500), A), (click(500), B)).failed(A) == []  # on and off again
    # The first click only marks the button; from then on nothing happens.
    t = tried((click(500), A), (click(500), B))
    assert t.failed(B) == []
    t.add(click(500), "it", B, SIZE)
    assert len(t.failed(B)) == 1


def test_taking_turns_with_another_action_does_not_help():
    assert len(tried(*[(click(500), A), (click(900), A)] * 2).failed(A)) == 2


def test_waiting_is_not_an_attempt_and_time_heals(monkeypatch):
    assert tried(*[({"type": "wait", "duration_ms": 1}, A)] * 5).failed(A) == []
    t = tried(*[(click(500), A)] * 2)
    now = stuck.time.monotonic()
    monkeypatch.setattr(stuck.time, "monotonic", lambda: now + 31)
    assert t.failed(A) == []


def test_a_clock_does_not_count_as_a_change_but_a_film_does():
    clock, film = (590, 290, 630, 320), (0, 0, 900, 700)
    steps = [(click(200), A)] * 2
    assert len(tried(*steps, busy=lambda: [clock]).failed(B)) == 1
    assert tried(*steps, busy=lambda: [film]).failed(B) == []


def test_a_broken_picture_blocks_nothing():
    assert tried(*[(click(1), b"jpeg")] * 2).failed(b"jpeg") == []


def test_whether_the_screen_is_another_one():
    clock, film = (590, 290, 630, 320), (0, 0, 900, 700)
    assert tried().moved_on(A, B) and not tried().moved_on(A, A) and not tried().moved_on(b"jpeg", B)
    assert not tried(busy=lambda: [clock]).moved_on(A, B)
    assert not tried(busy=lambda: [film]).moved_on(A, screen((1000, 100, 1100, 200)))  # nobody can tell


LS = {"type": "type_text", "text": "ls -la"}
ENTER, TAB = {"type": "key", "combo": "Return"}, {"type": "key", "combo": "Tab"}


def changing(*actions):
    """Each action is done on another screen, as in a terminal."""
    return tried(*[(a, screen((0, 20 * i, 600, 20 * i + 10))) for i, a in enumerate(actions)])


@pytest.mark.parametrize(
    "between",
    [[], [ENTER], [ENTER, {"type": "wait", "duration_ms": 1}], [ENTER, click(500)], [click(900), click(500)],
     [ENTER, {"type": "zoom", "from": {"x": 0, "y": 0}, "to": {"x": 9, "y": 9}, "text": None}]],
    ids=["nothing", "enter", "wait", "click", "clicks", "zoom"],
)
def test_the_same_text_over_and_over_is_stopped_although_the_screen_changes(between):
    assert changing(*[LS, *between] * 2).typed_again() is None
    t = changing(*[LS, *between] * 3)
    assert t.failed(B) == []
    t.refuse(LS, B)  # the model has not been told yet
    t.typed_again().told = True
    for text in ("ls -la", "ls -la\n"):
        with pytest.raises(ValueError, match="typed 3 times in a row"):
            t.refuse({"type": "type_text", "text": text}, B)
    t.refuse({"type": "type_text", "text": "cat a.txt"}, B)
    t.refuse(ENTER, B)
    t.add(click(100), "it", B, SIZE)
    t.refuse(LS, B)  # it goes somewhere else now
    assert t.typed_again() is None


@pytest.mark.parametrize(
    "actions",
    [
        [LS, TAB] * 5,
        [LS, ENTER, {"type": "type_text", "text": "make"}, ENTER] * 5,
        [a for i in range(5) for a in (click(100 + 100 * i), LS)],
        [{"type": "type_text", "text": "w"}] * 5,
    ],
    ids=["fields", "in turns", "places", "one letter"],
)
def test_the_same_text_may_be_typed_again_elsewhere(actions):
    assert changing(*actions).typed_again() is None


def test_a_repeated_text_is_forgotten_in_time(monkeypatch):
    t = changing(*[LS, ENTER] * 3)
    now = stuck.time.monotonic()
    monkeypatch.setattr(stuck.time, "monotonic", lambda: now + 61)
    assert t.typed_again() is None
    t.add(LS, "it", A, SIZE)
    assert t.typed_again() is None
    changed = changing(*[LS] * 3)
    changed.clear()
    assert changed.typed_again() is None
