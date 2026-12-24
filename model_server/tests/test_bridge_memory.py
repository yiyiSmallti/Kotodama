"""The bridge with plans, a guide and a memory, driven by scripted models on real pictures."""

import asyncio
import io
import json

import pytest
from PIL import Image, ImageDraw

import vllm_sensevoice as bridge
from kotodama_model import Frame, Kind, encode
from kotodama_model.computer_use import REFLEX, SKILLS, Call, Reply, parse_reply, tool
from kotodama_model.guide import Guide
from test_server import session

DOOR, LIST, GO = (500, 30, 700, 110), (100, 200, 900, 600), {"x": 640, "y": 400}


def screen(door="gray", cue="gray", extra=None):
    image = Image.new("RGB", (1280, 720), (30, 34, 42))
    d = ImageDraw.Draw(image)
    d.rectangle(DOOR, fill=door)
    d.rectangle((150, 250, 400, 300), fill=cue)
    if extra:
        d.rectangle(extra, fill="white")
    out = io.BytesIO()
    image.save(out, "JPEG", quality=85)
    return out.getvalue()


def when(**more):
    then = {"action": "left_click", "coordinate": [500, 556]}
    region = [390, 41, 547, 153]
    return Call("when", {"region": region, "event": "changes", "then": then, **more})


UNLESS = {"cancel_if_changes": [78, 277, 703, 833]}


class Script:
    """A model that answers from a list; a number is how long it thinks first."""

    def __init__(self, *replies):
        self.replies = list(replies)
        self.prompts = []

    async def __call__(self, images, prompt):
        self.prompts.append(prompt)
        r = self.replies.pop(0) if self.replies else Reply(calls=[Call("terminate", {"status": "success"})])
        if isinstance(r, tuple):
            await asyncio.sleep(r[0])
            r = r[1]
        return r


DONE = Reply(calls=[Call("terminate", {"status": "success"})])


def play(brain, script, **attrs):
    """Runs ``script(show, gw, agent)`` against the bridge."""

    async def go():
        agents = []

        class Agent(bridge.VisionAgent):
            def __init__(self, *a):
                super().__init__(*a)
                agents.append(self)

        Agent.brain = staticmethod(brain)
        for k, v in attrs.items():
            setattr(Agent, k, v() if k == "learned" else v)
        s, ws, gw = await session(Agent)

        async def show(jpeg):
            gw.seq += 1
            await ws.send(encode(Kind.VIDEO, Frame(gw.seq, gw.seq * 1000, 1280, 720, jpeg)))

        gw.done = lambda a: gw.send(
            type="action_result", action_id=a["action_id"], status="done", ts_us=1, after_frame_seq=gw.seq + 1
        )
        try:
            await script(show, gw, agents)
        finally:
            await ws.close()
            await s.__aexit__(None, None, None)

    asyncio.run(asyncio.wait_for(go(), 15))


def test_a_plan_runs_without_the_model():
    brain = Script(Reply(calls=[when(**UNLESS)]), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="when the door opens, press GO", ts_us=1)
        await asyncio.sleep(0.3)
        assert len(brain.prompts) == 1  # it is not asked while nothing happens
        await show(screen())
        began = asyncio.get_running_loop().time()
        await show(screen(door="yellow"))
        a = await gw.recv("action")
        assert asyncio.get_running_loop().time() - began < 0.5
        assert a["action"]["at"] == {"x": 640, "y": 400} and a["frame_seq"] == gw.seq
        await gw.done(a)
        await show(screen(door="yellow"))
        await gw.recv("turn_done")
        assert "it happened, so this was done at once" in brain.prompts[-1]

    play(brain, script, reflex=True)


def test_a_plan_is_dropped_when_what_it_relies_on_changes():
    brain = Script(Reply(calls=[when(**UNLESS)]), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await asyncio.sleep(0.2)
        await show(screen(cue="red"))
        await show(screen(cue="red", door="yellow"))
        with pytest.raises(asyncio.TimeoutError):
            await gw.recv("action", 0.6)
        assert "cancel_if_changes changed" in brain.prompts[1]

    play(brain, script, reflex=True)


def test_a_plan_that_runs_out_is_renewed_without_a_gap_and_beats_a_slow_answer():
    renewed = Reply(calls=[when(expires_s=1)])
    brain = Script(renewed, (5, Reply(calls=[Call("left_click", {"coordinate": [1, 1]})])), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await asyncio.sleep(0.65)
        assert len(brain.prompts) == 2 and "Still armed" in brain.prompts[1]
        await show(screen(door="yellow"))
        a = await gw.recv("action")
        assert a["action"]["at"] == {"x": 640, "y": 400}
        await gw.done(a)
        await show(screen(door="yellow"))
        await gw.recv("turn_done")  # the slow answer was thrown away, not run on top

    play(brain, script, reflex=True)


def test_a_plan_that_expires_goes_back_to_the_model():
    brain = Script(Reply(calls=[when(expires_s=1)]), Reply("waiting"), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await gw.recv("turn_done", 4)
        assert "expired, no action taken" in brain.prompts[-1]

    play(brain, script, reflex=True)


def test_an_interrupt_disarms():
    brain = Script(Reply(calls=[when()]))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await asyncio.sleep(0.2)
        assert agents[0].reflexes.armed
        await gw.send(type="interrupt", ts_us=2, reason="user_stop", interrupt_id=1)
        await show(screen(door="yellow"))
        with pytest.raises(asyncio.TimeoutError):
            await gw.recv("action", 0.6)
        assert not agents[0].reflexes.armed

    play(brain, script, reflex=True)


def test_plans_have_to_make_sense():
    bad = Reply(calls=[Call("when", {"region": [1, 1, 50, 50], "then": {"action": "terminate"}})])
    brain = Script(bad, Reply(calls=[when()]), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await asyncio.sleep(0.2)
        assert "not armed (`then` cannot be terminate)" in brain.prompts[1]

    play(brain, script, reflex=True)


def test_the_model_looks_again_when_what_it_did_not_name_changes_and_the_plan_stays():
    brain = Script(Reply(calls=[when()]), Reply(calls=[Call("wait", {"time": 5})]), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await asyncio.sleep(0.2)
        await show(screen(cue="red"))
        await asyncio.sleep(1.2)
        assert len(brain.prompts) == 2 and "Still armed" in brain.prompts[1]
        await show(screen(cue="red", door="yellow"))
        a = await gw.recv("action", 1)  # the `wait` does not get in the way
        assert a["action"]["type"] == "click"

    play(brain, script, reflex=True)


def test_a_plan_overtakes_a_zoom():
    async def brain(images, prompt):
        prompts.append(prompt)
        if len(prompts) == 1:
            return Reply(calls=[when(), Call("zoom", {"region": [0, 0, 1000, 1000]})])
        if images[0][0] == "look":
            await asyncio.sleep(10)
        return DONE

    prompts = []

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await gw.answer_crop(await gw.recv("request_crop"))
        await asyncio.sleep(0.2)
        await show(screen(door="yellow"))
        a = await gw.recv("action", 1)
        assert a["action"]["type"] == "click"

    play(brain, script, reflex=True)


def test_a_plan_without_a_call_only_wakes_the_model():
    wake = Call("when", {"region": [390, 41, 547, 153], "then": {"action": "wait", "time": 0.1}})
    brain = Script(Reply(calls=[wake]), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await asyncio.sleep(0.3)
        assert len(brain.prompts) == 1
        await show(screen(door="yellow"))
        await gw.recv("turn_done")
        assert "it happened just now" in brain.prompts[1]

    play(brain, script, reflex=True)


def test_the_guide_never_holds_up_the_model():
    asked = []

    async def slow(images, prompt):
        asked.append(prompt)
        if len(asked) == 1:
            await asyncio.sleep(0.4)
            return "Watch the left door, the right one is a decoy."
        await asyncio.sleep(60)

    brain = Script(*(Reply(calls=[Call("left_click", {"coordinate": [100 * i, 500]})]) for i in range(5)), DONE)

    async def script(show, gw, _):
        await show(screen())
        began = asyncio.get_running_loop().time()
        await gw.send(type="user_text", text="go", ts_us=1)
        for i in range(5):
            a = await gw.recv("action")
            if i == 1:
                assert asyncio.get_running_loop().time() - began < 0.35  # two steps, and no advice yet
                await asyncio.sleep(0.5)
            await gw.done(a)
            await show(screen())
        await gw.recv("turn_done")
        assert "decoy" not in brain.prompts[1] and "decoy" in brain.prompts[3]

    play(brain, script, make_guide=staticmethod(lambda: Guide(slow, every_s=0.1)))


def test_the_guide_has_the_last_word_before_giving_up():
    async def ask(images, prompt):
        return "Try the menu at the top."

    brain = Script(Reply("no idea", [Call("terminate", {"status": "failure"})]), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await gw.recv("turn_done")
        assert "Try the menu at the top." in brain.prompts[1]

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask)))


def test_learns_a_skill_and_uses_it_once_approved(tmp_path):
    async def ask(images, prompt):
        return "NONE"

    learned = []

    def memory():
        learned.append(bridge.Learned(str(tmp_path), ask, shared=True))
        return learned[-1]

    menu, field = (100, 100, 220, 140), (600, 300, 900, 340)
    steps = [
        Reply(calls=[Call("left_click", {"coordinate": [125, 167]})]),
        Reply(calls=[Call("left_click", {"coordinate": [586, 444]})]),
        Reply(calls=[Call("type", {"text": "report.pdf"})]),
    ]

    def look(open_=False, text=""):
        image = Image.new("RGB", (1280, 720), (30, 34, 42))
        d = ImageDraw.Draw(image)
        d.rectangle(menu, fill="navy")
        d.text((120, 112), "File menu", fill="white")
        if open_:
            d.rectangle(field, fill="white")
            d.text((610, 280), "File name", fill="white")
            d.text((610, 312), text, fill="black")
        out = io.BytesIO()
        image.save(out, "JPEG", quality=85)
        return out.getvalue()

    async def desktop(show, gw, n):
        looks = [look(True), look(True), look(True, "report.pdf")]
        for i in range(n):
            a = await gw.recv("action", 5)
            await gw.done(a)
            await show(looks[i])
            yield a["action"]

    async def first(show, gw, _):
        await show(look())
        await gw.send(type="user_text", text="export as report.pdf", ts_us=1)
        async for _ in desktop(show, gw, 3):
            pass
        await gw.recv("turn_done")
        for _ in range(300):
            if learned[-1].skills.all():
                break
            await asyncio.sleep(0.01)

    play(Script(*steps, DONE), first, learned=memory)
    [skill] = learned[-1].skills.all()
    assert skill.state == "candidate" and len(skill.steps) == 3
    [param] = skill.params
    learned[-1].skills.approve(skill.name)

    brain = Script(Reply(calls=[Call("run_skill", {"name": skill.name, "params": json.dumps({param: "other.pdf"})})]))

    async def second(show, gw, _):
        await show(look())
        await gw.send(type="user_text", text="export as other.pdf", ts_us=1)
        did = [a async for a in desktop(show, gw, 3)]
        await gw.recv("turn_done")
        assert did[-1] == {"type": "type_text", "text": "other.pdf"}
        assert len(brain.prompts) == 2 and skill.name in brain.prompts[0]

    play(brain, second, learned=memory)
    # The same steps once more are nothing new.
    play(Script(*steps, DONE), first, learned=memory)
    assert [s.name for s in learned[-1].skills.all()] == [skill.name]


def test_the_tool_only_offers_what_is_on():
    def actions(*extras):
        return tool(extras=extras)["function"]["parameters"]["properties"]["action"]["enum"]

    assert "when" not in actions() and "run_skill" not in actions()
    assert "when" in actions(*REFLEX) and "run_skill" in actions(*SKILLS)
    # Prose is not taken for one of these calls.
    assert parse_reply("I will act when (and only when) the door opens.").calls == []


def test_a_plan_does_not_take_what_the_model_does_itself_for_its_event():
    go = Call("left_click", {"coordinate": [500, 556]})
    # The first plan is about to expire at once; the model then clicks itself.
    brain = Script(Reply(calls=[when(expires_s=2)]), Reply(calls=[go]), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await gw.done(await gw.recv("action", 3))
        await show(screen(door="yellow"))
        with pytest.raises(asyncio.TimeoutError):
            await gw.recv("action", 0.6)

    play(brain, script, reflex=True)


def test_a_plan_is_not_made_on_a_mark_the_model_has_not_seen():
    click = Call("left_click", {"coordinate": [10, 10]})
    brain = Script((0.3, Reply(calls=[click, when(**UNLESS)])), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await asyncio.sleep(0.1)
        await show(screen(cue="red"))
        await gw.done(await gw.recv("action"))
        await show(screen(cue="red"))
        await gw.recv("turn_done")
        assert "has changed already" in brain.prompts[1]

    play(brain, script, reflex=True)


def test_short_plans_do_not_ask_without_limit():
    async def brain(images, prompt):
        prompts.append(prompt)
        return Reply(calls=[when(expires_s=1)])

    prompts = []

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await asyncio.sleep(1.6)
        assert len(prompts) <= 4

    play(brain, script, reflex=True, max_steps=3)


def memory_of(tmp_path, ask):
    return lambda: bridge.Learned(str(tmp_path), ask, shared=False)


def everything(tmp_path):
    return "".join(p.read_text("utf-8", "replace") for p in tmp_path.rglob("*") if p.suffix in (".json", ".jsonl"))


@pytest.mark.parametrize("typed", ["hunter2", "hunter2\n", "bob\thunter2\n"])
def test_what_was_typed_reaches_neither_the_guide_nor_the_disk(tmp_path, typed):
    seen = []

    async def ask(images, prompt):
        seen.append(prompt)
        return "Wait for the page to load before typing."

    fail = Reply(calls=[Call("left_click", {"coordinate": [1, 1]})])
    brain = Script(Reply(calls=[Call("type", {"text": typed})]), fail, DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="log in as bob with password hunter2", ts_us=1)
        paste = await gw.recv("action")
        assert paste["action"] == {"type": "type_text", "text": typed.rstrip("\n")}
        await gw.done(paste)
        await show(screen())
        if typed.endswith("\n"):
            submit = await gw.recv("action")
            assert submit["action"] == {"type": "key", "combo": "Return"}
            await gw.done(submit)
            await show(screen())
        a = await gw.recv("action")
        assert a["action"]["type"] == "click"
        await gw.send(type="action_result", action_id=a["action_id"], status="failed", ts_us=1, error="no")
        await gw.recv("turn_done")
        for _ in range(200):
            if (tmp_path / "notes.jsonl").exists():
                break
            await asyncio.sleep(0.01)

    play(brain, script, learned=memory_of(tmp_path, ask))
    assert seen and all("hunter2" not in p for p in seen)
    assert "Wait for the page" in everything(tmp_path) and "hunter2" not in everything(tmp_path)


def test_a_turn_with_a_plan_is_not_learned_as_plain_steps(tmp_path):
    async def ask(images, prompt):
        return "NONE"

    click = Reply(calls=[Call("left_click", {"coordinate": [195, 382]})])
    brain = Script(click, Reply(calls=[when()]), DONE)
    made = []

    def memory():
        made.append(memory_of(tmp_path, ask)())
        return made[-1]

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="when the door opens, press GO", ts_us=1)
        await gw.done(await gw.recv("action"))
        await show(screen(cue="red"))
        await asyncio.sleep(0.3)
        await show(screen(cue="red", door="yellow"))
        await gw.done(await gw.recv("action"))
        await show(screen(cue="red", door="yellow", extra=(900, 600, 1000, 700)))
        await gw.recv("turn_done")
        await asyncio.sleep(0.5)
        assert len(agents[0]._trace) == 2 and not agents[0]._teachable

    play(brain, script, reflex=True, learned=memory)
    assert made[-1].skills.all() == []


def test_a_made_up_skill_is_only_a_failed_step(tmp_path):
    async def ask(images, prompt):
        return "NONE"

    brain = Script(Reply(calls=[Call("run_skill", {"name": "made-up"})]), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await gw.recv("turn_done")
        assert "there is no such skill" in brain.prompts[1]

    play(brain, script, learned=memory_of(tmp_path, ask))


def test_giving_up_on_the_last_step_still_escalates():
    async def ask(images, prompt):
        return "Try the other door."

    up = Reply(text="I am stuck", calls=[Call("terminate", {"status": "failure"})])

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await gw.recv("escalate")

    play(Script(up), script, make_guide=staticmethod(lambda: Guide(ask)), max_steps=1)


def test_the_model_starts_anew_when_the_screen_changes_while_it_thinks():
    old = (3, Reply(calls=[Call("left_click", {"coordinate": [1, 1]})]))
    brain = Script(Reply(calls=[when()]), old, DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await asyncio.sleep(0.2)
        await show(screen(cue="red"))
        await asyncio.sleep(1.1)
        assert len(brain.prompts) == 2
        await show(screen(cue="blue"))
        await gw.recv("turn_done", 1.5)  # long before the old answer

    play(brain, script, reflex=True)


def test_a_plan_with_a_condition_asks_about_its_region_only():
    looks = []

    async def glance(images, prompt):
        looks.append((Image.open(io.BytesIO(images[0])).size, prompt))
        return "No." if len(looks) == 1 else "Yes"

    brain = Script(Reply(calls=[when(only_if="the door is yellow")]), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await asyncio.sleep(0.2)
        await show(screen(door="red"))
        with pytest.raises(asyncio.TimeoutError):
            await gw.recv("action", 0.7)
        assert len(brain.prompts) == 1  # the plan goes on without the model
        await show(screen(door="yellow"))
        await gw.done(await gw.recv("action", 1))
        await show(screen(door="yellow"))
        await gw.recv("turn_done")

    play(brain, script, reflex=True, glance=staticmethod(glance))
    assert len(looks) == 2 and "the door is yellow" in looks[0][1]
    assert looks[0][0][0] < 640 and looks[0][0][1] < 360


def clicks(n, x=500):
    return [Reply(calls=[Call("left_click", {"coordinate": [x + i, 500]})]) for i in range(n)]


def test_a_click_that_does_nothing_is_blocked_and_the_guide_is_asked_at_once(monkeypatch):
    monkeypatch.setattr("kotodama_model.guide.URGENT_S", 0)
    asked = []

    async def ask(images, prompt):
        asked.append(prompt)
        return "NEXT: Select the row first.\nDONE: nothing\nLEFT: remove the row, then add the new one"

    brain = Script(*clicks(3), *clicks(1, 100), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        for x in (640, 641):
            a = await gw.recv("action")
            assert a["action"]["at"]["x"] == x
            await asyncio.sleep(0.15)  # the guide is asked a tenth of a second after the model
            await gw.done(a)
            await show(screen())
        a = await gw.recv("action")
        assert a["action"]["at"]["x"] == 128  # the third of them never came
        await asyncio.sleep(0.2)
        await gw.done(a)
        await show(screen(cue="red"))
        await gw.recv("turn_done")
        assert "FAILED" not in brain.prompts[1]
        assert "FAILED" in brain.prompts[2] and "(2 times)" in brain.prompts[2]
        assert "not run (it was done 2 times and the screen did not change" in brain.prompts[3]
        assert "FAILED" not in brain.prompts[4]  # the screen has changed
        assert "SUPERVISOR CORRECTION" in brain.prompts[2] and "Select the row first." in brain.prompts[2]
        assert "LEFT: remove the row, then add the new one" in brain.prompts[4]
        # Long before its next turn, which would be in 1000 s.
        assert len(asked) >= 2 and "(did nothing 2 times, and is blocked now: left_click" in asked[1]
        assert "LEFT: remove the row" in asked[1]

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, every_s=1000)))


def test_a_click_may_be_repeated_while_it_does_something():
    brain = Script(*clicks(4), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        for i in range(4):
            await gw.done(await gw.recv("action"))
            await show(screen(cue=("red", "gray")[i % 2]))  # on and off again
        await gw.recv("turn_done")
        assert not any("FAILED" in p for p in brain.prompts)

    play(brain, script)


def test_the_same_command_is_not_typed_a_fourth_time(monkeypatch):
    from types import SimpleNamespace
    from kotodama_model import stuck

    # Slow commands fall outside the 20 s window but still form a typing loop.
    now = 0
    monkeypatch.setattr(stuck, "time", SimpleNamespace(monotonic=lambda: now))
    ls = [Reply(calls=[Call("type", {"text": "ls"})]), Reply(calls=[Call("key", {"keys": ["enter"]})])]
    brain = Script(*ls * 3, ls[0], Reply(calls=[Call("type", {"text": "cat a"})]), DONE)

    async def script(show, gw, _):
        nonlocal now
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        did = []
        for i in range(7):
            a = await gw.recv("action")
            did.append(a["action"].get("text"))
            now += 11
            await gw.done(a)
            await show(screen(extra=(100, 320, 200 + 50 * i, 700)))
        await gw.recv("turn_done")
        assert did == ["ls", None] * 3 + ["cat a"]
        assert not any("REPEATED" in p for p in brain.prompts[:5])
        assert "REPEATED 3 times in a row" in brain.prompts[5]
        assert "not run (the same text was typed 3 times in a row" in brain.prompts[7]
        assert "REPEATED" not in brain.prompts[8]

    play(brain, script, max_steps=0)


def test_the_same_look_is_not_taken_a_third_time():
    look = Reply(calls=[Call("zoom", {"region": [0, 0, 500, 500], "text": "the price"})])

    async def brain(images, prompt):
        if images[0][0] == "look":
            return Reply("Nothing there.")
        prompts.append(prompt)
        return look if len(prompts) < 4 else DONE

    prompts = []

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        for _ in range(2):
            await gw.answer_crop(await gw.recv("request_crop"))
        await gw.recv("turn_done")
        assert "not run (it was done 2 times" in prompts[3]

    play(brain, script)


def test_the_guide_knows_of_the_plans():
    asked = []

    async def ask(images, prompt):
        asked.append(prompt)
        return "OK"

    brain = Script(Reply(calls=[when()]), Reply(calls=[Call("wait", {"time": 5})]), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        await asyncio.sleep(0.3)
        await show(screen(cue="red"))
        await asyncio.sleep(1.4)
        assert "it can prepare a plan" in asked[0] and "(plan ready now: when" in asked[1]

    play(brain, script, reflex=True, make_guide=staticmethod(lambda: Guide(ask, every_s=0)))


def test_plan_survives_return_and_screen_change():
    async def ask(images, prompt):
        assert "Target OS: Linux" in prompt
        return "NOW: Terminal awaits Enter\nNEXT: Press Enter, then run the editor\nPLAN: Check the document"

    brain = Script(Reply(calls=[Call("key", {"keys": ["Enter"]})]), DONE)

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="open the document", ts_us=1)
        action = await gw.recv("action")
        while not agents[0].guide.screen:
            await asyncio.sleep(0.01)
        await gw.done(action)
        await show(screen(cue="red"))
        await gw.recv("turn_done")
        prompt = brain.prompts[-1]
        assert "NOW:" not in prompt and "NEXT: Press Enter, then run the editor" in prompt
        assert "PLAN: Check the document" in prompt and "go directly to step 2" in prompt
        assert "done (screen changed)" in prompt

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask)))


@pytest.mark.parametrize(("call", "n"), [
    (Call("type", {"text": "clear; ls -la ~/Desktop/final_review/"}), 68),
    (Call("key", {"keys": ["ctrl", "shift", "t"]}), 8),
])
def test_repeated_inputs_stop_after_two_even_in_a_batch_and_alert_the_guide(call, n):
    asked = []

    async def ask(images, prompt):
        asked.append(prompt)
        return "OK"

    brain = Script(Reply(calls=[call] * 3), *[Reply(calls=[call]) for _ in range(n - 3)], *clicks(1, 100), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        for cue in ("red", "blue"):
            a = await gw.recv("action")
            assert a["action"]["type"] in ("type_text", "key")
            await gw.done(a)
            await show(screen(cue=cue))
        a = await gw.recv("action")
        assert a["action"]["type"] == "click"
        await gw.done(a)
        await show(screen(cue="blue"))
        await gw.recv("turn_done")
        assert len(brain.prompts) == n
        assert "same input already sent twice" in brain.prompts[1]
        assert "done (no visual change)" in brain.prompts[-1]
        assert any("Detected an action loop" in p for p in asked)
        assert not any("final_review" in p for p in asked)

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, every_s=1000)), max_steps=0)


def test_click_cycle_blocks_both_until_another_approach_and_wakes_guide():
    asked = []

    async def ask(images, prompt):
        asked.append(prompt)
        return "OK"

    a, b = [Call("left_click", {"coordinate": point}) for point in ([291, 120], [305, 211])]
    brain = Script(Reply(calls=[a, b, a, b, a]), Reply(calls=[b]), *clicks(1, 100), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        for x, cue in zip([291, 305, 291, 305, 100], ["red", "blue", "red", "blue", "gray"]):
            action = await gw.recv("action")
            assert action["action"]["at"]["x"] == x
            await gw.done(action)
            await show(screen(cue=cue))
        await gw.recv("turn_done")
        assert "A-B-A-B loop detected" in brain.prompts[1]
        assert brain.prompts[2].count("not run (both actions") == 2
        assert any("Detected an action loop" in p for p in asked)

    play(brain, script, pixel_coords=True, make_guide=staticmethod(lambda: Guide(ask, every_s=1000)))


@pytest.mark.parametrize("failed", [False, True])
def test_submit_waits_for_paste_and_stops_on_failure(failed):
    brain = Script(Reply(calls=[Call("type", {"text": "pwd\r\n"})]), *clicks(1), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        a = await gw.recv("action")
        assert a["action"] == {"type": "type_text", "text": "pwd"}
        if failed:
            await gw.send(type="action_result", action_id=a["action_id"], status="failed", ts_us=1)
        else:
            await gw.done(a)
            await show(screen(cue="red"))
            submit = await gw.recv("action")
            assert submit["frame_seq"] == gw.seq
            assert submit["action"] == {"type": "key", "combo": "Return"}
            await gw.done(submit)
            await show(screen(cue="blue"))
        a = await gw.recv("action")
        assert a["action"]["type"] == "click"
        await gw.done(a)
        await show(screen())
        await gw.recv("turn_done")
        assert ("key Return (trailing newline)" in brain.prompts[1]) != failed

    play(brain, script)


@pytest.mark.parametrize("condition", ["", "door open"])
def test_fast_reflex_checks_only_explicit_conditions_and_normalizes_linux(condition):
    checks = []

    async def check(images, prompt):
        checks.append(Image.open(io.BytesIO(images[0])).size)
        assert "door open" in prompt
        return "Yes"

    plan = when(then={"action": "key", "keys": ["command"]}, only_if=condition)
    brain = Script(Reply(calls=[plan]), DONE)

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        while not agents or not agents[0].reflexes.armed:
            await asyncio.sleep(0.01)
        await show(screen(door="yellow"))
        a = await gw.recv("action")
        assert a["action"] == {"type": "key", "combo": "super"}
        assert "Target OS: Linux" in brain.prompts[0]
        assert checks == ([(217, 97)] if condition else [])
        await gw.done(a)
        await show(screen(door="yellow"))
        await gw.recv("turn_done")

    play(brain, script, reflex=True, check_condition=staticmethod(check))


def test_default_budget_runs_past_eight_steps():
    brain = Script(*[Reply(calls=[Call("wait", {"time": 0.01})]) for _ in range(9)], DONE)

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        for _ in range(9):
            await gw.done(await gw.recv("action"))
            await show(screen())
        await gw.recv("turn_done")
        assert len(brain.prompts) == 10 and agents[0].max_steps == 50

    play(brain, script)


def test_return_generated_for_a_repeated_line_does_not_block_other_commands():
    line = Call("type", {"text": "pwd\n"})
    brain = Script(Reply(calls=[line, line, line]), Reply(calls=[Call("type", {"text": "ls\n"})]), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        for text in ("pwd", "pwd", "ls"):
            paste = await gw.recv("action")
            assert paste["action"] == {"type": "type_text", "text": text}
            await gw.done(paste)
            await show(screen(cue="red"))
            submit = await gw.recv("action")
            assert submit["action"] == {"type": "key", "combo": "Return"}
            await gw.done(submit)
            await show(screen(cue="blue"))
        await gw.recv("turn_done")
        assert "same input already sent twice" in brain.prompts[1]

    play(brain, script)


def test_a_newline_and_immediate_enter_submit_only_once():
    brain = Script(Reply(calls=[
        Call("type", {"text": "pwd\n"}), Call("key", {"keys": ["Enter"]}),
        Call("key", {"keys": ["shift", "Return"]}),
    ]), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        for expected in ("pwd", "Return", "shift+Return"):
            a = await gw.recv("action")
            assert a["action"].get("text", a["action"].get("combo")) == expected
            await gw.done(a)
            await show(screen())
        await gw.recv("turn_done")

    play(brain, script)


def test_delayed_guide_request_cannot_cross_into_a_new_turn():
    seen = []

    async def ask(images, prompt):
        seen.append((images[0], prompt))
        return "OK"

    brain = Script(DONE, (0.4, DONE))

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="first goal", ts_us=1)
        await gw.recv("turn_done")
        second = screen(cue="red")
        await show(second)
        await gw.send(type="user_text", text="second goal", ts_us=2)
        await gw.recv("turn_done")
        assert [image for image, prompt in seen if "second goal" in prompt] == [second]

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, every_s=1000)))


@pytest.mark.parametrize("status", ["stale", "failed", "cancelled", "blocked"])
def test_only_confirmed_actions_consume_the_repeat_budget(status):
    text = Reply(calls=[Call("type", {"text": "report.txt"})])
    brain = Script(*[text] * 5, *clicks(1), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        for i in range(4):
            a = await gw.recv("action")
            assert a["action"]["type"] == "type_text"
            if i < 2:
                await gw.send(type="action_result", action_id=a["action_id"], status=status, ts_us=1)
            else:
                await gw.done(a)
                await show(screen(cue=("red", "blue")[i - 2]))
        a = await gw.recv("action")
        assert a["action"]["type"] == "click"
        await gw.done(a)
        await show(screen())
        await gw.recv("turn_done")
        assert "already sent twice" in brain.prompts[-1]

    play(brain, script)


def test_same_value_in_successive_tab_fields_is_not_a_loop():
    pair = [Call("type", {"text": "same value"}), Call("key", {"keys": ["Tab"]})]
    brain = Script(Reply(calls=pair * 4), *clicks(1), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        for i in range(8):
            a = await gw.recv("action")
            assert a["action"]["type"] == ("type_text", "key")[i % 2]
            await gw.done(a)
            await show(screen(extra=(50, 100 + 20 * i, 110, 110 + 20 * i)))
        await gw.done(await gw.recv("action"))
        await show(screen())
        await gw.recv("turn_done")
        assert "loop detected" not in brain.prompts[1]

    play(brain, script)


def test_history_ignores_the_same_clock_as_repeat_detection():
    brain = Script(*clicks(1), DONE)

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        action = await gw.recv("action")
        agents[0].tried._busy = lambda: [(950, 20, 1050, 75)]
        await gw.done(action)
        await show(screen(extra=(970, 30, 990, 50)))
        await gw.recv("turn_done")
        assert "(no visual change)" in brain.prompts[1]

    play(brain, script)


def test_when_passes_zero_debounce_and_cannot_dispatch_after_expiry():
    brain = Script(Reply(calls=[when(hold_ms=0, expires_s=0.75)]), DONE)

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="go", ts_us=1)
        while not agents or not agents[0].reflexes.armed:
            await asyncio.sleep(0.01)
        agent = agents[0]
        [plan] = agent.reflexes.armed
        assert plan.hold_ms == 0 and plan.expires_s == 0.75
        # A result queued for the bridge can have expired by the time it is handled.
        history = []
        await agent.settle(bridge.Outcome("fired", plan, agent.latest_frame, deadline=0), history)
        assert "expired, no action taken" in history[0]
        await show(screen(door="yellow"))
        action = await gw.recv("action")
        assert action["frame_seq"] == gw.seq
        await gw.done(action)
        await show(screen(door="yellow"))
        await gw.recv("turn_done")

    play(brain, script, reflex=True)
