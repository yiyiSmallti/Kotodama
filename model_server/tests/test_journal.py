"""Session isolation, bounded context, recall and reflection over the real bridge."""

import asyncio
import json
import time

import pytest

from kotodama_model.computer_use import Call, Reply
from kotodama_model.guide import Guide
from kotodama_model.journal import Journal
from kotodama_model.task import TaskState
from test_bridge_memory import DONE, Script, play, screen
from test_guide import FRAME
from test_task import planner, PLAN

KEEP = json.dumps({"decision": "keep", "summary": "Prefer the signed edition", "facts": {"edition": "signed"}})
QUESTION = Reply(calls=[Call("checkpoint", {"reflect": "Which edition?"})])


def test_long_session_compacts_without_forgetting_or_exceeding_budgets():
    j = Journal()
    j.add("checkpoint", "first target", b"one")
    for i in range(3600):
        j.add("action", f"click on item {i}", b"abc")
    assert len(j.summaries) == 128
    assert "first target" in j.recall(1)
    assert len(j.frames) == j.FRAMES and j.size == 3 * j.FRAMES
    j.add("reflection", "unresolved second file")
    for compact, deep, limit in [(True, False, 1500), (False, False, 4900), (False, True, 24100)]:
        context = j.render(compact=compact, deep=deep)
        assert "unresolved second file" in context and len(context) <= limit
    for i in range(600):
        j.add("action", "key X")
    assert len(j.events) == j.EVENTS
    for n in [True, "3", 1, -1, j.count + 1]:
        with pytest.raises(ValueError):
            j.recall(n)


def test_frame_bytes_limited_and_stage_triggers_once():
    j = Journal()
    j.FRAME_BYTES = 5
    j.add("checkpoint", "one", b"abc")
    j.add("stage", "two", b"def")
    assert j.frames == {2: b"def"} and j.size == 3
    j.since_review = 2
    assert j.due()
    j.begin_review()
    assert not j.due()


def test_recall_uses_old_frame_then_current_and_cannot_complete():
    calls = []

    async def ask(images, prompt):
        calls.append((images, prompt))
        if len(calls) == 1:
            return '{"decision":"recall","event":1}'
        if len(calls) == 2:
            return KEEP
        return '{"decision":"complete","reason":"historical success"}'

    async def go():
        state = TaskState("check")
        guide = Guide(ask, planning=True)
        guide.begin(state.goal, state)
        j = state.journal
        j.add("checkpoint", "old source", b"old")
        for i in range(120):
            j.add("action", "scroll")
        assert await guide.reflect(FRAME, [])
        assert calls[1][0] == [b"old", FRAME.jpeg] and "Historical excerpt" in calls[1][1]
        assert state.facts == {"edition": "signed"} and "signed edition" in j.render(compact=True)
        assert not await guide.reflect(FRAME, [])
        assert not state.receipts and not state.stop
    asyncio.run(go())


@pytest.mark.parametrize("stale", ["actions", "goal", "live", "revision", "older"])
def test_reflection_cannot_cross_boundaries(stale):
    async def ask(*args):
        if stale == "actions":
            state.actions += 1
        if stale == "goal":
            guide.begin("other")
        if stale == "revision":
            state.invalidate()
        return KEEP
    state = TaskState("first")
    guide = Guide(ask, planning=True)
    guide.begin(state.goal, state)
    if stale == "live":
        state.timed = True
    if stale == "older":
        state.min_frame = FRAME.seq + 1
    assert not asyncio.run(guide.reflect(FRAME, []))
    assert not state.facts and not state.journal.events


def test_session_explicit_planning_question_has_no_side_effects():
    async def ask(images, prompt):
        if "Stage reflection" in prompt:
            assert "Which edition?" in prompt
            return KEEP
        if "independently review" in prompt:
            return '{"decision":"complete","reason":"confirmed"}'
        return '{"decision":"keep"}'

    brain = Script(QUESTION, DONE)

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="Choose edition", ts_us=1)
        await gw.recv("turn_done")
        assert "signed edition" in brain.prompts[1] and '"edition": "signed"' in brain.prompts[1]

    play(brain, script, make_guide=planner(ask))


def test_resume_after_budget_and_explicit_new_isolation():
    async def ask(images, prompt):
        if "Stage reflection" in prompt:
            assert "first session" in prompt and "paper ID" in prompt
            return KEEP
        return '{"decision":"keep"}'

    brain = Script(Reply(calls=[Call("checkpoint", {"facts": {"paper ID": "P57"}})]), QUESTION, QUESTION)

    async def script(show, gw, agents):
        for i, text in enumerate(["first session", "/resume", "/new second task"]):
            await show(screen())
            await gw.send(type="user_text", text=text, ts_us=i+1)
            await gw.recv("escalate")
            await gw.recv("turn_done")
        assert "signed edition" in brain.prompts[1] and "P57" in brain.prompts[1]
        assert "P57" not in brain.prompts[2] and "first session" not in brain.prompts[2]

    play(brain, script, make_guide=planner(ask), max_steps=1)


def test_interrupted_contract_clears_claims_and_rechecks():
    s = TaskState("export")
    s.journal = Journal()
    s.apply(PLAN, 0, time.monotonic(), moved=False)
    s.checkpoint({"step_id":"find","evidence":"Q4 visible"}, 0)
    s.receipts["old"] = "not current"
    new = s.resumed()
    assert "find" in new.prior and new.journal.due() and "Q4 visible" in new.journal.render()
    assert not new.receipts and not new.pending and not new.completed
    new.timed = True
    with pytest.raises(ValueError):
        new.checkpoint({"reflect":"which file"}, 1)


@pytest.mark.parametrize("live", [False, True])
def test_six_operations_pause_only_persistent_work(live):
    pauses = []

    async def ask(images, prompt):
        if "Stage reflection" in prompt:
            pauses.append(prompt)
            return KEEP
        if "Audit the fixed" in prompt:
            return json.dumps({"decision": "inspect", "unseen": ["out"]})
        return json.dumps({"decision": "keep", "deliverables": {"out": "report"}, "live": live})

    async def brain(images, prompt):
        await asyncio.sleep(0.015)
        prompts.append(prompt)
        return Reply(calls=[Call("key", {"keys": [f"f{len(prompts)}"]})])

    prompts = []

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="report", ts_us=1)
        for i in range(7):
            await gw.done(await gw.recv("action"))
            await show(screen(cue="green" if i % 2 else "red"))
        await gw.recv("escalate")
        await gw.recv("turn_done")
        assert len(pauses) == int(not live)
        assert ("signed edition" in prompts[6]) == (not live)
        assert all("signed edition" not in s for s in prompts[:6])

    play(brain, script, make_guide=planner(ask), max_steps=7, reflex=True)


def test_bare_keep_cannot_resolve_a_question():
    async def ask(images, prompt):
        return '{"decision":"keep"}'

    state = TaskState("choose version")
    guide = Guide(ask, planning=True)
    guide.begin(state.goal, state)
    state.checkpoint({"reflect": "Which edition?"}, FRAME.seq)
    assert not asyncio.run(guide.reflect(FRAME, []))
    assert not state.journal.last_reflection
