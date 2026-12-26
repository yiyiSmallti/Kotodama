"""In-memory bridge regressions for interrupted desktop actions and nested review hints."""

import asyncio

import pytest

from kotodama_model import Frame, Kind, encode
from kotodama_model.computer_use import Call, Reply
from kotodama_model.guide import Guide
from kotodama_model.server import Crop
from test_bridge_memory import DONE, Script, screen, when
from test_live import Wire, wait_for
from test_server import START
from vllm_sensevoice import VisionAgent


SAVE = Reply(calls=[Call("key", {"keys": ["ctrl", "s"]})])
ENTER = Reply(calls=[Call("key", {"keys": ["Return"]})])
PAUSE = (30, DONE)


def agent(*replies):
    a = VisionAgent(Wire(), START)
    a.brain = Script(*replies)
    return a


def fake_crop(a):
    async def crop(*args):
        rect = dict(x=0, y=0, w=1280, h=720)
        return Crop(dict(req_id="crop", rect=rect, screen_rect=rect, scale=1), a.latest_frame)

    a.request_crop = crop


async def frame(a, seq, color="gray"):
    await a._dispatch_binary(encode(Kind.VIDEO, Frame(seq, seq * 1000, 1280, 720, screen(door=color))))


async def action(a, number=1):
    await wait_for(lambda: len(a.ws.messages("action")) >= number or a._turn.done())
    assert not a.ws.messages("error")
    return a.ws.messages("action")[number - 1]


async def ack(a, sent, seq, status="done"):
    await a._dispatch_json(dict(type="action_result", action_id=sent["action_id"], status=status,
                                after_frame_seq=seq))


async def interrupt(a, reason, text="Verify the result"):
    # In particular, resume_budget can be read before the old task unwinds.
    await a._dispatch_json(dict(type="interrupt", reason=reason, interrupt_id=a._last_interrupt + 1))
    if reason == "budget":
        await a._dispatch_json(dict(type="resume_budget"))
    else:
        await a.on_text(text)


async def finished(a):
    await asyncio.wait_for(a._turn, 2)
    assert not a.ws.messages("error") and not a._results
    assert a.ws.messages("turn_done")[-1]["after_interrupt"] == a._last_interrupt


@pytest.mark.parametrize("reason", ["budget", "new_user_text", "barge_in"])
@pytest.mark.parametrize("status", ["done", "failed", "blocked", "cancelled", "stale"])
def test_action_result_survives_interruption(reason, status):
    async def run():
        a = agent(ENTER, PAUSE, DONE)
        await frame(a, 1)
        await a.on_text("Accept selection")
        await ack(a, await action(a), 2, status)
        await frame(a, 2)
        await wait_for(lambda: len(a.brain.prompts) == 2)
        await interrupt(a, reason)
        await frame(a, 3)
        await finished(a)
        prompt = a.brain.prompts[-1]
        assert "Return" in prompt and f": {status}" in prompt
        assert bool(a.ws.messages("escalate")) == (status != "done")
        assert len(a.ws.messages("action")) == 1

    asyncio.run(run())


@pytest.mark.parametrize("reason", ["budget", "new_user_text"])
@pytest.mark.parametrize("timing", ["ack", "waiting_frame", "thinking"])
def test_repeated_shortcut_guard_survives_cancellation_and_resets_for_new_goal(reason, timing):
    async def run():
        a = agent(SAVE, SAVE, *([PAUSE] if timing == "thinking" else []), SAVE, DONE, SAVE, DONE)
        await frame(a, 1)
        await a.on_text("Save the document")
        await ack(a, await action(a), 2)
        await frame(a, 2, "blue")
        await ack(a, await action(a, 2), 3)
        if timing == "thinking":
            await frame(a, 3, "green")
            await wait_for(lambda: len(a.brain.prompts) == 3)
        elif timing == "waiting_frame":
            await wait_for(lambda: a.state.actions == 2)
        await interrupt(a, reason)
        await frame(a, 4, "red")
        await finished(a)
        assert len(a.ws.messages("action")) == 2
        assert "already sent twice" in a.brain.prompts[-1]
        assert a.brain.prompts[-2].count(": done") == 2
        await a.on_text("/new save something else")
        await ack(a, await action(a, 3), 5)
        await frame(a, 5)
        await finished(a)
        assert "So far (" not in a.brain.prompts[-2]

    asyncio.run(run())


@pytest.mark.parametrize("reason", ["budget", "new_user_text"])
@pytest.mark.parametrize("pending", [ENTER, Reply(calls=[Call("type", {"text": "private-value\n"})])])
def test_unknown_outcome_is_not_replayed_or_submitted(reason, pending):
    async def run():
        a = agent(pending, pending, ENTER, DONE)
        await frame(a, 1)
        await a.on_text("Update the field")
        old = await action(a)
        await interrupt(a, reason)
        await wait_for(lambda: not a._results)
        assert len(a.brain.prompts) == 1
        await ack(a, old, 2)  # A late reply cannot be attributed to another attempt.
        await frame(a, 2, "blue")
        await finished(a)
        assert a.ws.messages("action") == [old]
        assert "unknown" in a.brain.prompts[1] and "unknown" in a.brain.prompts[-1]
        assert "private-value" not in a.brain.prompts[1]
        assert "unknown" in a.ws.messages("escalate")[-1]["reason"]

    asyncio.run(run())


@pytest.mark.parametrize("timing", ["ack", "verification"])
def test_paste_timeout_remains_uncertain_across_multiple_edits(timing):
    async def run():
        paste = Reply(calls=[Call("type", {"text": "private-value\n"})])
        a = agent(paste, PAUSE, paste, ENTER, DONE)
        await frame(a, 1)
        await a.on_text("Submit the field")
        old = await action(a)
        await a._dispatch_json(dict(type="action_result", action_id=old["action_id"],
                                    status="failed", error="ReadTimeout"))
        if timing == "verification":
            await wait_for(lambda: a.state.min_frame == 2)
        await interrupt(a, "budget")
        await frame(a, 2)
        await wait_for(lambda: len(a.brain.prompts) == 2)
        await interrupt(a, "new_user_text")
        await frame(a, 3)
        await wait_for(lambda: a._turn.done() or len(a.ws.messages("action")) > 1)
        assert a.ws.messages("action") == [old]
        await finished(a)
        assert all("unknown" in p and "private-value" not in p for p in a.brain.prompts[1:3])
        assert "unknown" in a.ws.messages("escalate")[-1]["reason"]

    asyncio.run(run())


def test_budget_restore_masks_typed_history_and_loop_diagnostics():
    async def run():
        paste = Reply(calls=[Call("type", {"text": "private-value"})])
        a = agent(paste, paste, PAUSE, DONE)
        await frame(a, 1)
        await a.on_text("Fill the field")
        for n in (1, 2):
            await ack(a, await action(a, n), n + 1)
            await frame(a, n + 1)
        await wait_for(lambda: len(a.brain.prompts) == 3)
        await interrupt(a, "budget")
        await frame(a, 4)
        await finished(a)
        assert "private-value" not in a.brain.prompts[-1]
        assert "FAILED" in a.brain.prompts[-1] and "(2 times)" in a.brain.prompts[-1]

    asyncio.run(run())


def test_explicit_resume_restores_history_and_repeat_guard_with_planning():
    async def run():
        async def review(images, prompt):
            return '{"decision":"keep","summary":"Inspect the current state"}'

        a = agent(SAVE, SAVE, SAVE, DONE)
        a.guide = Guide(review, planning=True)
        a.max_steps = 2
        await frame(a, 1)
        await a.on_text("Save the document")
        for n, color in enumerate(("red", "blue"), 1):
            await ack(a, await action(a, n), n + 1)
            await frame(a, n + 1, color)
        await finished(a)
        assert a._paused and a._paused.journal
        await a.on_text("/resume")
        await frame(a, 4, "green")
        await finished(a)
        assert len(a.ws.messages("action")) == 2
        assert a.brain.prompts[2].count(": done") == 2
        assert "already sent twice" in a.brain.prompts[3]

    asyncio.run(run())


def test_ack_during_send_is_preserved_even_if_interrupted_before_send_returns():
    async def run():
        a = agent(ENTER, DONE)
        send = a.ws.send
        received = asyncio.Event()

        async def suspended_send(raw):
            await send(raw)
            if a.ws.sent[-1]["type"] == "action":
                await ack(a, a.ws.sent[-1], 2, "blocked")
                received.set()
                await asyncio.Event().wait()

        a.ws.send = suspended_send
        await frame(a, 1)
        await a.on_text("Accept the selection")
        await asyncio.wait_for(received.wait(), 2)
        await interrupt(a, "budget")
        await frame(a, 2)
        await finished(a)
        assert ": blocked" in a.brain.prompts[-1] and "unknown" not in a.brain.prompts[-1]

    asyncio.run(run())


def test_interruption_during_review_hint_does_not_mark_an_unsent_click_unknown():
    async def run():
        click = Call("left_click", dict(coordinate=[500, 556], intent="submit_form"))
        zoom = Call("zoom", dict(region=[0, 0, 1000, 1000], click="button"))
        a = agent(Reply(calls=[zoom]), Reply(calls=[click]), Reply(calls=[click]), DONE)
        fake_crop(a)
        send = a.ws.send

        async def suspend_first_hint(raw):
            await send(raw)
            if len(a.ws.sent) == 1:
                await asyncio.Event().wait()

        a.ws.send = suspend_first_hint
        await frame(a, 1)
        await a.on_text("Select the option")
        await wait_for(lambda: a.ws.messages("intent"))
        assert not a.ws.messages("action")
        await interrupt(a, "budget")
        await frame(a, 2)
        await ack(a, await action(a), 3)
        await frame(a, 3)
        await finished(a)
        assert "unknown" not in a.brain.prompts[2]
        assert len(a.ws.messages("action")) == 1

    asyncio.run(run())


def test_unacknowledged_synthetic_return_cannot_replay_the_paste():
    async def run():
        paste = Reply(calls=[Call("type", {"text": "private-value\n"})])
        a = agent(paste, paste, ENTER, DONE, paste, DONE)
        await frame(a, 1)
        await a.on_text("Submit the field")
        await ack(a, await action(a), 2)
        await frame(a, 2)
        assert (await action(a, 2))["action"]["combo"] == "Return"
        await interrupt(a, "budget")
        await frame(a, 3)
        await finished(a)
        assert len(a.ws.messages("action")) == 2
        assert "unknown" in a.brain.prompts[1] and "private-value" not in a.brain.prompts[1]
        await a.on_text("/new submit a different field")
        for n in (3, 4):
            await ack(a, await action(a, n), n + 1)
            await frame(a, n + 1)
        await finished(a)
        assert "unknown" not in a.brain.prompts[-2]

    asyncio.run(run())


def test_rearming_a_conditional_reflex_replaces_the_old_review_hint():
    class ConditionalAgent(VisionAgent):
        reflex = True

        async def check_condition(self, images, prompt):
            return "yes"

    async def run():
        a = ConditionalAgent(Wire(), START)
        await frame(a, 1)
        a._planned = False
        for intent in ("navigate", "submit_form"):
            watch = when(only_if="the door is yellow", intent=intent)
            assert await a.arm(watch, a.latest_frame, [])
        assert [p.intents for p in a.reflexes.armed] == [("submit_form", "")]
        assert not a.ws.sent

    asyncio.run(run())


@pytest.mark.parametrize("nested", ["", "submit_form"])
def test_reflex_overtaking_zoom_never_inherits_zoom_hint(nested):
    async def run():
        watch = when(then=dict(action="left_click", coordinate=[500, 556], intent=nested), hold_ms=0)
        zoom = Call("zoom", dict(region=[0, 0, 1000, 1000], click="button", intent="purchase"))
        a = agent(Reply(calls=[watch, zoom]), PAUSE, DONE)
        a.reflex = True
        fake_crop(a)
        await frame(a, 1)
        await a.on_text("Choose the option")
        await wait_for(lambda: len(a.brain.prompts) == 2)
        await frame(a, 2, "yellow")
        sent = await action(a)
        assert "crop" not in sent
        assert [m["intent"] for m in a.ws.messages("intent")] == ([nested] if nested else [])
        await ack(a, sent, 3)
        await frame(a, 3)
        await finished(a)
        assert len(a.ws.messages("action")) == 1

    asyncio.run(run())


@pytest.mark.parametrize("kind", ["zoom", "when"])
@pytest.mark.parametrize("outer,inner,expected", [
    ("", "submit_form", ["submit_form"]),
    ("purchase", "", ["purchase"]),
    ("purchase", "purchase", ["purchase"]),
    ("navigate", "submit_form", ["navigate", "submit_form"]),
])
def test_review_hints_follow_only_the_nested_action(kind, outer, inner, expected):
    async def run():
        click = dict(coordinate=[500, 556], intent=inner)
        if kind == "when":
            call = when(then=dict(action="left_click", **click), intent=outer, hold_ms=0)
            a = agent(Reply(calls=[call]), SAVE, DONE)
            a.reflex = True
        else:
            call = Call("zoom", dict(region=[0, 0, 1000, 1000], click="button", intent=outer))
            a = agent(Reply(calls=[call]), Reply(calls=[Call("left_click", click)]), SAVE, DONE)
            fake_crop(a)
        await frame(a, 1)
        await a.on_text("Select the option")
        if kind == "when":
            await wait_for(lambda: a.reflexes.armed)
            assert not a.ws.sent
            await frame(a, 2, "yellow")
        click_msg = await action(a)
        assert click_msg["action"]["type"] == "click" and "intent" not in click_msg["action"]
        assert [m["intent"] for m in a.ws.sent[:-1]] == expected
        await ack(a, click_msg, 3)
        await frame(a, 3)
        await ack(a, await action(a, 2), 4)
        await frame(a, 4)
        await finished(a)
        assert [m["intent"] for m in a.ws.messages("intent")] == expected

    asyncio.run(run())
