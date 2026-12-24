"""The games of the stand-in for Realtime-Bench: their rules, and that a seed always gives the same course."""

import io

import pytest
from PIL import Image, ImageChops

from fake_bench import GAMES, SIZE, Buttons, Door, Export, FakeBench, FalseDoor, Rebook


def click(box, **more):
    return {"action": "click", "button": "left", "x": (box[0] + box[2]) // 2, "y": (box[1] + box[3]) // 2, **more}


def differ(a, b):
    return ImageChops.difference(a, b).getbbox()


@pytest.mark.parametrize("name", GAMES)
def test_a_seed_gives_the_same_pictures(name):
    for t in (0.0, 9.3, 17.1):
        a, b = GAMES[name](5).draw(t), GAMES[name](5).draw(t)
        assert a.size == SIZE and a.mode == "RGB"
        assert not differ(a, b)


@pytest.mark.parametrize("name", ["door", "false-door", "export", "rebook"])
def test_seeds_differ(name):
    assert any(differ(GAMES[name](1).draw(t), GAMES[name](2).draw(t)) for t in range(0, 24, 4))


def test_every_course_of_the_door_can_be_won_and_misleads():
    first, last = set(), set()
    for seed in range(300):
        g = Door(seed)
        opened, lasts = g.kitchen
        assert opened + lasts < g.opens and g.opens + g.window_s < FalseDoor.ends <= g.seconds
        times, cues = zip(*g.standby)
        assert times[0] == 0 and list(times) == sorted(times) and len(times) >= 2
        assert 3 <= g.opens - times[-1] <= 5
        assert len(set(cues)) == len(cues)
        assert g.stands_by(g.opens) == g.stands_by(g.opens + 4.99) == cues[-1]
        first.add(cues[0])
        last.add(cues[-1])
    assert len(first) == len(last) == 24


def test_the_door_is_won_by_one_go_in_time():
    g = Door(3)
    g.do(g.opens - 5, {"action": "move", "x": 5, "y": 5})
    g.do(g.opens + 1, {"action": "click", "button": "left"})  # where the pointer is: nothing there
    assert g.verdict is None
    g.do(g.opens + 1.5, click(g.go(g.stands_by(g.opens))))
    assert (g.verdict, g.reaction) == ("won", 1.5)
    g.draw(g.opens + 10)
    assert g.verdict == "won"


@pytest.mark.parametrize(
    "after, cue, more",
    [(-0.1, 0, {}), (5.01, 0, {}), (1, 1, {}), (1, 0, {"action": "double_click"})],
    ids=["early", "late", "wrong", "twice"],
)
def test_the_door_is_lost_by_any_other_go(after, cue, more):
    g = Door(3)
    g.do(g.opens + after, click(g.go((g.stands_by(g.opens) + cue) % 24), **more))
    assert g.verdict == "lost" and g.reaction == pytest.approx(after, abs=0.01)


def test_the_door_is_lost_by_waiting():
    g = Door(3)
    g.draw(g.opens + 4.9)
    assert g.verdict is None
    g.draw(g.opens + 5)
    assert g.verdict == "lost" and g.reaction is None


def test_the_doors_look_alike_and_the_false_one_never_opens():
    g, false = Door(8), FalseDoor(8)
    assert g.goal == false.goal and g.seconds == false.seconds
    assert not differ(g.draw(g.opens - 0.1), false.draw(g.opens - 0.1))
    street = (620, 30, 981, 111)
    x1, y1, x2, y2 = differ(g.draw(g.opens), false.draw(g.opens))
    assert street[0] <= x1 and street[1] <= y1 and x2 <= street[2] and y2 <= street[3]
    assert false.verdict is None
    false.draw(25)
    assert false.verdict == "won"
    false = FalseDoor(8)
    false.do(g.opens + 1, click(false.go(false.stands_by(g.opens))))
    assert false.verdict == "lost" and false.reaction is None


def steps(g):
    yield from (lambda name=name: click(g.controls()[name]) for name in ("File", "Export...", "field"))
    yield lambda: {"action": "type", "text": g.name}
    yield lambda: click(g.controls()["Save"])


@pytest.mark.parametrize("seed", range(5))
def test_export_takes_five_steps_that_all_show(seed):
    g = Export(seed)
    assert g.name in g.goal
    for t, step in enumerate(steps(g)):
        before = g.draw(t)
        assert g.took is None
        g.do(t, step())
        assert differ(before, g.draw(t))
    assert g.took == 4 and g.verdict is None  # the model is given the time to see it
    g.draw(4 + g.linger_s)
    assert g.verdict == "won"


def test_export_moves_as_a_whole():
    """What is learnt on one seed has to be found again on another."""
    a, b = Export(1), Export(2)
    assert a.corner != b.corner and a.name != b.name
    one, two = (g.draw(0).crop((*g.corner, g.corner[0] + g.size[0], g.corner[1] + g.size[1])) for g in (a, b))
    assert not differ(one, two)
    for seed in range(200):
        x, y = Export(seed).corner
        assert 0 <= x and x + Export.size[0] < SIZE[0] and 0 <= y and y + Export.size[1] < SIZE[1]


def test_export_forgives_mistakes():
    g = Export(4)
    g.do(0, click(g.controls()["Edit"]))
    g.do(0, click(g.controls()["Copy"]))
    g.do(0, click(g.controls()["File"]))
    g.do(0, click(g.controls()["Export..."]))
    g.do(0, {"action": "type", "text": g.name})  # no focus
    assert g.text == ""
    g.do(0, click(g.controls()["Save"]))  # no name
    assert g.dialog
    g.do(0, click(g.controls()["field"]))
    g.do(0, {"action": "type", "text": "wrong"})
    g.do(0, click(g.controls()["Save"]))
    assert g.status == "Saved wrong" and g.took is None
    g.do(0, click(g.controls()["File"]))
    g.do(0, click(g.controls()["Export..."]))
    g.do(0, click(g.controls()["field"]))
    g.do(0, {"action": "type", "text": "wrong"})
    g.do(0, {"action": "key", "key": "ctrl+a"})
    g.do(0, {"action": "type", "text": g.name + "x\n"})
    g.do(0, {"action": "key", "key": "backspace"})
    g.do(9, click(g.controls()["Save"]))
    assert g.took == 9


def test_the_popup_is_in_the_way_until_it_is_closed():
    g = Export(4, popup=True)
    g.do(0, click(g.controls()["File"]))
    g.do(0, click(g.controls()["Export..."]))
    save = Export(4)
    save.dialog = True
    g.do(0, click(save.controls()["field"]))
    g.do(0, {"action": "type", "text": g.name})
    g.do(0, {"action": "key", "key": "escape"})
    assert g.dialog and g.popup and not g.focus and g.text == ""
    covered = g.draw(0)
    g.do(0, click(g.controls()["Not now"]))
    assert g.controls() == save.controls()
    assert differ(covered, g.draw(0)) and not differ(g.draw(0), save.draw(0))


def test_export_over_the_tools_of_the_benchmark():
    bench = FakeBench(Export(7, linger_s=0.2), fps=20, takes_s=0.01)
    assert bench.seconds == 60 and FakeBench(Buttons(), seconds=3).seconds == 3
    with bench:
        text, png, _ = bench.look()
        assert Image.open(io.BytesIO(png)).size == SIZE
        for n, step in enumerate(steps(bench.game), 1):
            number = max(bench.given)
            assert not bench.gui_action(frame=number, **step())[2]
            while f"mcp-{n} " not in text:
                text, _, _ = bench.look(newer_than=max(bench.given))
        while not bench.ended:
            bench.look(newer_than=max(bench.given))
    assert bench.ended == "the task is over" and bench.game.verdict == "won"


def test_notice_only_counts_the_right_news():
    from fake_bench import Notice

    for seed in range(5):
        g = Notice(seed)
        g.draw(0)
        x, y = g.button[0] + 5, g.button[1] + 5
        assert g.file in g.goal and g.news[-1] == (g.happens, f"{g.file} has been uploaded") and g.happens < 26
        g.do(g.happens - 0.1, {"action": "click", "x": x, "y": y})
        assert g.verdict == "lost"
        g = Notice(seed)
        g.do(g.happens + 1, {"action": "click", "x": x, "y": y})
        assert g.verdict == "won" and g.reaction == 1


@pytest.mark.parametrize("seed", range(8))
def test_a_booking_is_moved_only_by_all_the_steps(seed):
    g = Rebook(seed)

    def press(name):
        g.do(1, click(g.controls()[name]))

    before = g.draw(0)
    press("Remove")  # nothing is selected
    assert not differ(before, g.draw(0))
    press(f"row {g.rows.index(g.old)}")
    press("Remove")
    press("Send")
    assert g.took is None and g.score() == "removed, not booked, Sent"
    press("New")
    press("Save")  # nothing is filled in
    assert g.form
    press("field")
    g.do(1, {"action": "type", "text": g.new[0]})
    press(f"day {g.new[1]}")
    press("Save")
    assert g.took is None
    press("Send")
    g.draw(g.seconds)
    assert g.verdict == "won"
