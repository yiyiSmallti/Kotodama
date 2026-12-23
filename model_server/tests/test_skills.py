import asyncio
import io
import json
import os
import stat
import time

import pytest
from PIL import Image, ImageDraw, ImageFont

from kotodama_model import Frame, match
from kotodama_model.skills import Done, Skill, SkillStore, Step, christen, learn, replay, resembles

SIZE = (640, 400)
FONT = ImageFont.load_default(16)
GOAL = "Export the page as report.pdf please"
SECRET = "hunter2-Xyzzy"


class App:
    """Export opens a dialog with a field and Save. Three buttons look nearly alike."""

    def __init__(self, at=(60, 40), popup=None, echo=False):
        self.at, self.popup, self.echo = at, popup, echo
        self.dialog = self.focus = False
        self.text, self.saved = "", None
        self.pressed = []

    def buttons(self):
        x, y = self.at
        yield "Export", (x + 20, y + 50, x + 110, y + 80)
        for i, name in enumerate(("S17", "S18", "S19")):
            yield name, (x + 130 + 70 * i, y + 50, x + 190 + 70 * i, y + 80)
        if self.dialog:
            yield "field", (x + 90, y + 130, x + 330, y + 158)
            yield "Save", (x + 250, y + 190, x + 330, y + 220)
            yield "Cancel", (x + 150, y + 190, x + 230, y + 220)

    def draw(self):
        image = Image.new("RGB", SIZE, (52, 78, 104))
        d = ImageDraw.Draw(image)
        x, y = self.at
        d.rectangle((x, y, x + 400, y + 290), fill=(240, 240, 240), outline=(20, 20, 20))
        d.rectangle((x, y, x + 400, y + 26), fill=(30, 100, 180))
        d.text((x + 10, y + 4), "Pages", font=FONT, fill="white")
        for name, box in self.buttons():
            if name == "field":
                d.text((x + 20, box[1] + 4), "Name:", font=FONT, fill="black")
                d.rectangle(box, fill="white", outline=(20, 90, 220) if self.focus else (150, 150, 150),
                            width=3 if self.focus else 1)
                d.text((box[0] + 8, box[1] + 4), self.text, font=FONT, fill="black")
            else:
                d.rounded_rectangle(box, 5, fill=(205, 210, 220), outline=(90, 90, 90))
                d.text((box[0] + 14, box[1] + 5), name, font=FONT, fill="black")
        if self.echo and self.text:
            d.text((x + 20, y + 250), f"Ready: {self.text}", font=FONT, fill="black")
        if self.saved is not None:
            d.text((x + 20, y + 250), f"Saved {self.saved}", font=FONT, fill=(0, 110, 40))
        if self.popup:
            d.rectangle(self.popup, fill=(255, 235, 170), outline="black")
            d.text((self.popup[0] + 10, self.popup[1] + 10), "Update now?", font=FONT, fill="black")
        return image

    def jpeg(self, quality=80):
        data = io.BytesIO()
        self.draw().save(data, "JPEG", quality=quality)
        return data.getvalue()

    def do(self, action):
        if action["type"] == "type_text" and self.focus:
            self.text += action["text"]
        if action["type"] != "click":
            return
        x, y = action["at"]["x"], action["at"]["y"]
        p = self.popup
        hit = "popup" if p and p[0] <= x <= p[2] and p[1] <= y <= p[3] else next(
            (n for n, b in self.buttons() if b[0] <= x <= b[2] and b[1] <= y <= b[3]), None)
        self.pressed.append(hit)
        if hit == "Export":
            self.dialog = True
        elif hit == "field":
            self.focus = True
        elif hit == "Save":
            self.saved, self.dialog, self.focus = self.text, False, False


class Desk:
    """Has the app as its screen. ``results`` replaces what comes of an action, by its number."""

    def __init__(self, app, results=None, size=SIZE):
        self.app, self.results, self.size = app, results or {}, size
        self.seq, self.acts = 10, []

    async def frame(self, newer_than, timeout):
        if self.seq <= newer_than:
            if timeout <= 0:
                return None
            await asyncio.sleep(min(timeout, 0.03))
            self.seq = newer_than + 1
        return Frame(self.seq, 0, *self.size, self.app.jpeg(74))

    async def act(self, action, frame):
        assert frame.width == self.size[0]
        n = len(self.acts)
        self.acts.append(action)
        self.seq += 1
        if n in self.results:
            result = self.results[n]
            return await result() if callable(result) else result
        self.app.do(action)
        return {"status": "done", "after_frame_seq": self.seq}


def at(app, name, dx=40, dy=14):
    box = dict(app.buttons())[name]
    return {"x": box[0] + dx, "y": box[1] + dy}


def click(app, name, **where):
    return {"type": "click", "at": at(app, name, **where), "button": "left", "count": 1}


def record(app, steps):
    trace = []
    for step in steps:
        action = step(app) if callable(step) else step
        before = app.jpeg()
        app.do(action)
        trace.append(Done(action, before, app.jpeg()))
    return trace


def export(text="report.pdf", app=None):
    return record(app or App(), [
        lambda a: click(a, "Export"), {"type": "mouse_move", "to": {"x": 1, "y": 1}}, lambda a: click(a, "field"),
        {"type": "wait", "duration_ms": 100}, {"type": "type_text", "text": text}, lambda a: click(a, "Save"),
    ])


@pytest.fixture(scope="module")
def learned():
    return learn(GOAL, export(), "linux", SIZE)


@pytest.fixture
def store(tmp_path):
    return SkillStore(tmp_path / "memory")


@pytest.fixture
def ready(learned, store):
    skill = store.save(Skill(**{**vars(learned[0]), "name": "export-page"}), learned[1])
    return store.approve(skill.name)


def play(skill, store, app, params=None, desk=None, timeout=2.0, **kw):
    for step in skill.steps:
        step.timeout_s = timeout
    desk = desk or Desk(app)
    params = {"text1": "other name.pdf"} if params is None else params
    return (*asyncio.run(replay(skill, store, params, desk, **kw)), desk)


# ---------------------------------------------------------------- learning


def test_learns_the_steps_with_a_gap_for_the_name(learned):
    skill, images = learned
    assert skill.state == "candidate" and skill.params == {"text1": "given in the goal"}
    assert skill.goal == "Export the page as {text1} please"
    assert [s.do["type"] for s in skill.steps] == ["click", "click", "type_text", "click"]
    assert skill.steps[2].do == {"type": "type_text", "text": "{text1}"}
    assert all("at" not in s.do for s in skill.steps)
    assert skill.steps[0].expect and skill.steps[1].expect
    assert not skill.steps[2].expect and not skill.steps[3].expect
    assert set(images) == {f for s in skill.steps for f in (s.anchor, s.expect) if f}


@pytest.mark.parametrize(
    "extra",
    [
        {"type": "drag", "from": {"x": 1, "y": 1}, "to": {"x": 9, "y": 9}},
        {"type": "click", "button": "left", "count": 1},
        {"type": "click", "at": {"x": 9999, "y": 1}, "button": "left", "count": 1},
        {"type": "key", "combo": "h"},  # typed text, one key at a time
        {"type": "key", "combo": "shift+h"},
        {"type": "hold_key", "combo": "right", "duration_ms": 500},  # how far that went is not known
        {"type": "key", "combo": "h+u+n+t"},
        {"type": "key", "combo": "hunter2"},
        {"type": "launch", "what": "x"},
    ],
)
def test_does_not_learn_what_cannot_be_repeated(extra):
    save = {"type": "key", "combo": "ctrl+s"}
    assert learn("Save it", record(App(), [save, save]), "linux", SIZE)
    screen = App().jpeg()
    assert learn("Save it", [Done(a, screen, screen) for a in (save, extra, save)], "linux", SIZE) is None


def test_does_not_learn_a_click_on_nothing():
    data = io.BytesIO()
    Image.new("RGB", SIZE, (52, 78, 104)).save(data, "JPEG")
    action = {"type": "click", "at": {"x": 300, "y": 200}, "button": "left", "count": 1}
    assert learn("Save it", [Done(action, data.getvalue())] * 2, "linux", SIZE) is None


def test_needs_a_sensible_number_of_steps_and_real_screens():
    save = record(App(), [{"type": "key", "combo": "ctrl+s"}])
    assert learn("x", save, "linux", SIZE) is None
    assert learn("x", save * 31, "linux", SIZE) is None
    assert learn("x", save * 2, "linux", (800, 600)) is None
    assert learn("x", [Done(save[0].action, b"no image")] * 2, "linux", SIZE) is None


@pytest.mark.parametrize(
    "goal, typed, template, stored",
    [
        ("Find Cats now", "cats\n", "Find {text1} now", "{text1}\n"),
        ("把文件存成报告三月吧", "报告三月", "把文件存成{text1}吧", "{text1}"),
        ("Find 10 cats", "1", "Find 10 cats", "{text1}"),  # not the 1 of 10
        ("Find cats", " pass word \n", "Find cats", "{text1}\n"),
    ],
)
def test_typed_text_becomes_a_parameter(goal, typed, template, stored):
    trace = record(App(), [{"type": "type_text", "text": typed}, {"type": "key", "combo": "ctrl+s"}])
    skill, _ = learn(goal, trace, "linux", SIZE)
    assert (skill.goal, skill.steps[0].do["text"]) == (template, stored)
    assert (skill.params["text1"] == "not stored: ask or decide") == ("{" not in template)


def test_a_value_within_another_keeps_both_apart():
    keys = [{"type": "type_text", "text": t} for t in ("report", "report.pdf", "report")]
    skill, _ = learn("Save report as report.pdf", record(App(), keys), "linux", SIZE)
    assert skill.goal == "Save {text1} as {text2}"
    assert [s.do["text"] for s in skill.steps] == ["{text1}", "{text2}", "{text1}"]


# ---------------------------------------------------------------- privacy


def on_disk(root):
    return b"\n".join(str(p.relative_to(root)).encode() + b"\n" + (p.read_bytes() if p.is_file() else b"")
                      for p in root.rglob("*"))


def test_a_secret_is_nowhere_on_disk(store):
    goal = "Log in and save"
    skill, images = learn(goal, export(SECRET), "linux", SIZE)
    seen = []

    async def ask(jpegs, prompt):
        seen.append(prompt)
        assert jpegs == []
        return '{"name": "log-in", "says": "Logs in", "params": {"text1": "password"}}'

    asyncio.run(christen(skill, ask))
    store.save(skill, images)
    store.approve("log-in")
    store.used("log-in", True)
    data = on_disk(store.root)
    for part in (SECRET, "hunter2", "Xyzzy", json.dumps(SECRET)):
        assert part.encode() not in data and part not in seen[0]
    assert skill.params == {"password": "not stored: ask or decide"} and skill.steps[2].do["text"] == "{password}"


@pytest.mark.parametrize("text, goal", [(SECRET, "Log in and save"), ("report.pdf", GOAL)])
def test_no_picture_shows_what_was_typed(text, goal):
    """Each picture is on a screen on which nothing was typed."""
    _, images = learn(goal, export(text, App(echo=True)), "linux", SIZE)
    blank = App()
    blank.dialog = blank.focus = True
    screens = [App().draw(), blank.draw()]
    blank.focus = False
    screens.append(blank.draw())
    for name, picture in images.items():
        assert any(match.find(picture, s) for s in screens), name


def test_a_screen_that_repeats_a_secret_is_not_photographed():
    """A click right on it, and a click next to it on a screen that was not there before it was typed."""
    trace = export(SECRET)
    again = record(App(), [])
    app = App()
    app.saved = SECRET
    for x in (130, 240):
        action = {"type": "click", "at": {"x": x, "y": 300}, "button": "left", "count": 1}
        again.append(Done(action, app.jpeg(), App().jpeg()))
    assert learn("Log in", trace, "linux", SIZE)
    for one in again:
        assert learn("Log in", trace + [one], "linux", SIZE) is None


def test_a_last_click_that_changed_nothing_is_not_a_step(learned):
    """A look at the result that ended in a click would only be found with the same file name again."""
    app = App()
    trace = export(app=app)
    look = {"type": "click", "at": {"x": 130, "y": 300}, "button": "left", "count": 1}
    skill, _ = learn(GOAL, trace + [Done(look, app.jpeg(), app.jpeg())], "linux", SIZE)
    assert len(skill.steps) == len(learned[0].steps)


def test_pasting_counts_as_typing():
    app = App()
    trace = record(app, [lambda a: click(a, "Export"), lambda a: click(a, "field")])
    before = app.jpeg()
    app.text = SECRET
    trace.append(Done({"type": "key", "combo": "ctrl+v"}, before, app.jpeg()))
    skill, _ = learn("x", trace + [Done({"type": "key", "combo": "ctrl+s"}, app.jpeg())], "linux", SIZE)
    assert [bool(s.expect) for s in skill.steps] == [True, True, False, False]
    assert learn("x", trace + [Done(click(app, "field"), app.jpeg())], "linux", SIZE) is None


def test_files_are_private_and_without_metadata(store, learned):
    skill, images = learned
    images = {k: v.copy() for k, v in images.items()}
    for image in images.values():
        image.info["comment"] = image.info["Title"] = "from the camera"
    skill = store.save(skill, images)
    if os.name == "posix":
        for path in store.root.rglob("*"):
            assert stat.S_IMODE(path.stat().st_mode) == (0o700 if path.is_dir() else 0o600), path
    assert b"camera" not in on_disk(store.root)
    assert not [p for p in store.root.rglob(".new-*")]


# ---------------------------------------------------------------- naming


def named(learned, answer):
    skill = Skill(**{**vars(learned[0]), "steps": [Step(dict(s.do), s.anchor, s.offset, s.near, s.expect)
                                                 for s in learned[0].steps]})

    async def ask(jpegs, prompt):
        if isinstance(answer, Exception):
            raise answer
        return answer

    asyncio.run(christen(skill, ask))
    return skill


def test_a_model_names_the_skill(learned):
    skill = named(learned, 'Sure:\n```json\n{"name": "export-pdf", "says": "Exports\\n the page as {text1}", '
                           '"params": {"text1": "文件名"}}\n```')
    assert (skill.name, skill.says) == ("export-pdf", "Exports the page as {文件名}")
    assert skill.goal == "Export the page as {文件名} please" and list(skill.params) == ["文件名"]
    assert skill.steps[2].do["text"] == "{文件名}"


@pytest.mark.parametrize(
    "answer",
    [
        RuntimeError("offline"), "", "no", "[1]", None, '{"name": "ok-name"}',
        '{"name": "../up", "says": "x", "params": {}}',
        '{"name": "con", "says": "x", "params": {}}',
        '{"name": "good-name", "says": "", "params": {}}',
        '{"name": "good-name", "says": "x", "params": {"other": "y"}}',
        '{"name": "good-name", "says": "x", "params": {"text1": "two words"}}',
    ],
)
def test_a_bad_name_changes_nothing(learned, answer):
    assert named(learned, answer) == learned[0]


# ---------------------------------------------------------------- storing

BAD_NAMES = ["", "..", ".", "../skills/export-page", "a/b/c", "/etc", "export-page/", "export-page\n", "A-B-C", "~root",
             "x\\y-z", "nul", ".lock", "a" * 41, "export-page\0", None, 7]


def test_names_never_leave_the_folder(store, ready):
    (store.root / "outside.txt").write_text("x")
    for name in BAD_NAMES:
        for method in (store.get, store.approve, store.disable, store.forget, lambda n: store.used(n, True)):
            with pytest.raises(KeyError):
                method(name)
        with pytest.raises(ValueError):
            store.save(Skill(**{**vars(ready), "name": name}), {})
        with pytest.raises(KeyError):
            store.anchor(Skill(**{**vars(ready), "name": name}), "1.png")
    for file in ("../skill.json", "/etc/passwd", "..", "x.jpg", "1.png\n"):
        with pytest.raises(ValueError):
            store.anchor(ready, file)
    assert (store.root / "outside.txt").exists() and store.get("export-page")


@pytest.mark.skipif(os.name != "posix", reason="needs symbolic links")
def test_links_are_not_followed(store, ready, tmp_path):
    outside = tmp_path / "outside"
    os.rename(store.folder / "export-page", outside)
    os.symlink(outside, store.folder / "export-page")
    for method in (store.get, store.forget):
        with pytest.raises(KeyError):
            method("export-page")
    assert (outside / "skill.json").exists() and store.all() == []


def test_names_are_unique(store, learned):
    skill, images = learned
    names = [store.save(Skill(**{**vars(skill), "name": "a" * 40}), images).name for _ in range(3)]
    assert names == ["a" * 40, "a" * 38 + "-2", "a" * 38 + "-3"]
    assert [s.name for s in store.all()] == sorted(names)


def test_comes_back_as_it_was(store, learned):
    skill = store.save(Skill(**vars(learned[0])), learned[1])
    assert store.get(skill.name) == skill
    assert store.anchor(skill, "1.png").tobytes() == learned[1]["1.png"].tobytes()


def test_only_approved_skills_that_fit_are_offered(store, ready, learned):
    goal = "Export the page as notes.pdf"
    assert [s.name for s in store.pick(goal, "linux", SIZE)] == ["export-page"]
    assert not store.pick(goal, "windows", SIZE) and not store.pick(goal, "linux", (800, 600))
    assert not store.pick("Play some music", "linux", SIZE) and not store.pick(goal, "linux", SIZE, limit=0)
    store.disable("export-page")
    assert not store.pick(goal, "linux", SIZE)
    store.save(Skill(**vars(learned[0])), learned[1])  # a candidate
    assert not store.pick(goal, "linux", SIZE)


def test_two_failures_in_a_row_disable(store, ready):
    for ok, state in ((False, "trusted"), (True, "trusted"), (False, "trusted"), (False, "disabled")):
        assert store.used("export-page", ok).state == state
    assert store.get("export-page").used == 4
    assert store.approve("export-page").failed_in_a_row == 0


def test_forget_deletes_the_pictures(store, ready):
    store.forget("export-page")
    assert not list(store.folder.glob("*")) or [p.name for p in store.folder.iterdir()] == [".lock"]
    with pytest.raises(KeyError):
        store.forget("export-page")


@pytest.mark.parametrize(
    "damage",
    [
        lambda v: v.pop("steps"),
        lambda v: v["steps"][0].update(anchor="../../../x.png"),
        lambda v: v["steps"][0]["do"].update(at={"x": 1, "y": 1}),
        lambda v: v["steps"][0].update(anchor=None),
        lambda v: v["steps"][2]["do"].update(text="{unknown}"),
        lambda v: v.update(state="blessed"),
        lambda v: v.update(frame_size="big"),
        None,
    ],
)
def test_a_damaged_skill_is_skipped(store, ready, learned, caplog, damage):
    store.save(Skill(**vars(learned[0])), learned[1])
    path = store.folder / "export-page" / "skill.json"
    v = json.loads(path.read_text())
    if damage:
        damage(v)
    path.write_text(json.dumps(v) if damage else "{")
    assert len(store.all()) == 1 and "export-page" in caplog.text


# ---------------------------------------------------------------- replaying


@pytest.mark.parametrize("where", [(60, 40), (173, 91), (7, 3)])
def test_follows_a_moved_window(ready, store, where):
    app = App(where)
    ok, says, desk = play(ready, store, app)
    assert ok, says
    assert app.pressed == ["Export", "field", "Save"] and app.saved == "other name.pdf"
    assert "not checked" in says


def test_tells_look_alikes_apart(store):
    trace = record(App(), [lambda a: click(a, "S18", dx=25), {"type": "key", "combo": "ctrl+s"}])
    skill, images = learn("Press it", trace, "linux", SIZE)
    skill = store.save(skill, images)
    skill = store.approve(skill.name)
    app = App((111, 77))
    ok, says, _ = play(skill, store, app, {})
    assert ok and app.pressed == ["S18"], says
    app = App()  # the right one is covered, the others are there
    box = dict(app.buttons())["S18"]
    app.popup = box
    ok, says, desk = play(skill, store, app, {}, timeout=0.2)
    assert not ok and desk.acts == [] and says == "stopped before step 1 of 2: the button was not found"


def test_a_popup_in_the_way_stops_it(ready, store):
    app = App(popup=(100, 60, 400, 250))
    ok, says, desk = play(ready, store, app, timeout=0.2)
    assert not ok and desk.acts == [] and "before step 1 of 4" in says

    class Pops(Desk):
        async def act(self, action, frame):
            result = await super().act(action, frame)
            if len(self.acts) == 3:
                self.app.popup = (100, 60, 500, 300)
            return result

    app = App()
    ok, says, desk = play(ready, store, app, desk=Pops(app), timeout=0.6)
    assert not ok and len(desk.acts) == 3 and "before step 4 of 4" in says
    app.popup = None  # the model closes it, and lets the rest be done
    ok, says, _ = play(ready, store, app, start=3)
    assert ok and app.saved == "other name.pdf"


def test_waits_for_a_button_that_comes_late(ready, store):
    app = App(popup=(60, 60, 400, 250))
    desk = Desk(app)
    frame = desk.frame

    async def later(newer_than, timeout):
        if desk.seq > 12:
            app.popup = None
        return await frame(newer_than, timeout)

    desk.frame = later
    assert play(ready, store, app, desk=desk)[0]


@pytest.mark.parametrize("params", [{}, {"text1": ""}, {"text1": None}, {"text1": "x", "other": "y"}])
def test_wrong_parameters_do_nothing(ready, store, params):
    ok, says, desk = play(ready, store, App(), params)
    assert not ok and desk.acts == [] and "parameters" in says


def test_a_value_with_braces_is_typed_as_it_is(ready, store):
    app = App()
    assert play(ready, store, app, {"text1": "{text1} \\1"})[0] and app.saved == "{text1} \\1"


@pytest.mark.parametrize("status", ["failed", "blocked", "cancelled"])
def test_a_failed_action_stops_it(ready, store, status):
    ok, says, desk = play(ready, store, None, desk=Desk(App(), {1: {"status": status, "error": "no"}}))
    assert not ok and len(desk.acts) == 2
    assert says == f"stopped at step 2 of 4: the action was not done, {status} (no)"


def test_a_stale_click_is_aimed_again_but_not_stale_typing(ready, store):
    stale = {"status": "stale"}
    app = App()
    assert play(ready, store, app, desk=Desk(app, {0: stale}))[0] and app.saved
    ok, says, desk = play(ready, store, None, desk=Desk(App(), {2: stale}))
    assert not ok and len(desk.acts) == 3 and "step 3 of 4" in says


def test_stops_when_a_click_has_no_effect(ready, store):
    ok, says, desk = play(ready, store, None, desk=Desk(App(), {0: {"status": "done"}}), timeout=0.4)
    assert not ok and len(desk.acts) == 1
    assert says == "stopped after step 1 of 4: the screen did not change as it should"


def test_does_nothing_without_approval_or_on_another_screen(ready, store, learned):
    ok, says, desk = play(ready, store, None, desk=Desk(App(), size=(800, 600)))
    assert not ok and not desk.acts and "800x600" in says
    for start in (-1, 4):
        assert not play(ready, store, App(), start=start)[0]
    (store.folder / "export-page" / "anchors" / "1.png").write_bytes(b"x")
    ok, says, desk = play(ready, store, App())
    assert not ok and not desk.acts and "damaged" in says
    ready.state = "candidate"
    ok, says, desk = play(ready, store, App())
    assert not ok and not desk.acts and "approved" in says


@pytest.mark.parametrize("when", ["acting", "waiting"])
def test_cancelling_stops_at_once(ready, store, when):
    async def main():
        reached = asyncio.Event()

        async def hang():
            reached.set()
            await asyncio.sleep(60)

        app = App() if when == "acting" else App(popup=(60, 60, 400, 250))
        desk = Desk(app, {1: hang})
        task = asyncio.create_task(replay(ready, store, {"text1": "x"}, desk))
        if when == "acting":
            await asyncio.wait_for(reached.wait(), 5)
        else:
            await asyncio.sleep(0.15)
        count, t = len(desk.acts), time.monotonic()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert time.monotonic() - t < 0.1
        await asyncio.sleep(0.1)
        assert len(desk.acts) == count

    asyncio.run(main())


def test_the_event_loop_stays_free(ready, store):
    async def main():
        worst, over = 0.0, False

        async def tick():
            nonlocal worst
            while not over:
                t = time.monotonic()
                await asyncio.sleep(0.001)
                worst = max(worst, time.monotonic() - t)

        app = App()
        jpeg = app.jpeg()
        app.jpeg = lambda quality=0: jpeg  # drawing it is the test's own work
        ticking = asyncio.create_task(tick())
        await replay(ready, store, {"text1": "x"}, Desk(app))
        over = True
        await ticking
        return worst

    ready.steps[0].timeout_s = 0.3  # nothing changes on this screen
    assert asyncio.run(main()) < 0.1


# ---------------------------------------------------------------- recognizing


def test_recognizes_the_beginning(ready, store):
    trace = export("something", App((133, 71)))
    assert [resembles(ready, trace[:n], store) for n in range(len(trace) + 1)] == [0, 0, 0, 2, 2, 3, 4]
    other = record(App(), [{"type": "key", "combo": "ctrl+z"}])
    assert resembles(ready, other + trace[:3], store) == 2  # what came before does not matter
    assert resembles(ready, trace[:3] + other, store) == 0
    app = App()
    wrong = record(app, [lambda a: click(a, "S17", dx=20)])
    app.dialog = True
    wrong += record(app, [lambda a: click(a, "field")])
    assert resembles(ready, wrong, store) == 0
    store.forget("export-page")
    assert resembles(ready, trace, store) == 0
