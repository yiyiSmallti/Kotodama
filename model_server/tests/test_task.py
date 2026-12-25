"""Task manager invariants and end-to-end turn handling over the real WebSocket protocol."""

import asyncio
import json
import time

import pytest

from kotodama_model.computer_use import Call, Reply, parse_reply, then_call, tool
from kotodama_model.guide import Guide
from kotodama_model.task import MAX_DESCRIPTION, PLAN_LIFETIME, PLANNER, REVIEW, TaskState
from test_bridge_memory import DONE, Script, play, screen, when
from test_guide import FRAME, Big, settle

FIND = dict(id="find", objective="Find report", complete_when="Q4 row visible",
            fallbacks={"failed": "use search", "no_change": "try sidebar", "stalled": "open recent"})
SAVE = dict(id="save", objective="Export", complete_when="Q4.pdf visible", depends_on=["find"])
PLAN = json.dumps(dict(decision="plan", steps=[FIND, SAVE], facts={"invoice": "old"}))
COMPLETE = json.dumps(dict(decision="complete", reason="Q4.pdf appears in Files", verified={"save": "Q4.pdf visible"}))
KEY = Call("key", {"keys": ["ctrl", "s"]})
WAIT = Reply(calls=[Call("wait", {"time": 0})])


def planner(ask, **kwargs):
    return staticmethod(lambda: Guide(ask, planning=True, **kwargs))


def test_checkpoint_is_local_and_not_a_reflex():
    props = tool(extras=["checkpoint"])["function"]["parameters"]["properties"]
    assert {"facts", "step_id", "evidence"} <= props.keys()
    assert parse_reply('checkpoint(facts={"order":"VX732"})').calls[0].action == "checkpoint"
    with pytest.raises(ValueError):
        then_call(when(then={"action": "checkpoint", "facts": {"a": "b"}}))


@pytest.mark.parametrize("steps", [[], [SAVE], [FIND, FIND], [FIND, dict(SAVE, depends_on=["save"])],
                                   [dict(FIND, fallbacks={"run": "do it"})], [dict(FIND, objective="x" * (MAX_DESCRIPTION + 1))]])
def test_malformed_or_cyclic_plan_is_atomic(steps):
    state = TaskState()
    with pytest.raises(ValueError):
        state.apply(json.dumps(dict(decision="plan", steps=steps, facts={"x": "bad"})), 0, time.monotonic(), moved=False)
    assert not state.pending and not state.facts and state.version == 0


@pytest.mark.parametrize("field", ["objective", "complete_when"])
def test_long_description_preserves_the_whole_plan_and_rejects_oversize_updates(field):
    state = TaskState()
    now = time.monotonic()
    assert all(str(MAX_DESCRIPTION) in prompt for prompt in (PLANNER, REVIEW))
    # A real two-step plan had a 268-character second objective. Preserve its full condition.
    def plan(size):
        return json.dumps(dict(decision="plan", steps=[FIND, {**SAVE, field: "x" * size}]))

    assert state.apply(plan(268), 0, now, moved=False)
    assert getattr(state.pending[1], field) == "x" * 268
    with pytest.raises(ValueError, match=field) as error:
        state.apply(plan(MAX_DESCRIPTION + 1), state.version, now, moved=False)
    assert "xxxxx" not in str(error.value)
    assert getattr(state.pending[1], field) == "x" * 268 and state.version == 1


def test_milestones_evidence_expiry_and_fallbacks(monkeypatch):
    now = time.monotonic()
    state = TaskState()
    state.apply(PLAN, 0, now, moved=False)
    state.record_action({"type": "key"}, 4, {"status": "failed"})
    assert '"suggested_fallback": "use search"' in state.context()
    state.record_action({"type": "key"}, 5, {"status": "done", "after_frame_seq": 7})
    for step, frame, evidence in [("save", 7, "saved"), ("find", 6, "row"), ("find", 7, "")]:
        with pytest.raises(ValueError):
            state.checkpoint(dict(step_id=step, evidence=evidence), frame)
    state.checkpoint(dict(step_id="find", evidence="row"), 7)
    assert state.current.id == "save"
    assert not state.apply(PLAN, 1, now, moved=True)
    assert state.review('{"decision":"complete","reason":"done"}', now) == "continue"
    assert state.review(COMPLETE, now) == "complete"
    monkeypatch.setattr(time, "monotonic", lambda: now + PLAN_LIFETIME)
    assert not state.current and state.completed == {"find": "row"}


def test_delayed_plans_cannot_revert_progress_or_overwrite_fresher_observations():
    async def go():
        big = Big()
        state = TaskState()
        guide = Guide(big, every_s=0, planning=True)
        guide.begin("save", state)
        guide.poke(FRAME, [])
        await settle()
        state.observe("invoice", "VX732")
        state.record_action({"type": "click"}, 6, {"status": "done"})
        await big.say(PLAN)
        assert state.current.id == "find" and state.facts["invoice"] == "VX732"
        guide.poke(FRAME, [])
        await settle()
        state.checkpoint(dict(step_id="find", evidence="row"), 7)
        await big.say('{"decision":"blocked","reason":"old screen"}')
        assert not state.stop and state.current.id == "save"
        guide.end()

    asyncio.run(go())


@pytest.mark.parametrize("order", ["VX732", "ZB944"])
def test_zoom_observations_outlive_rolling_history(order):
    brain = Script(Reply(calls=[Call("zoom", dict(region=[1, 2, 90, 80], text="order"))]),
                   Reply(order), *([WAIT] * 20), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="look up the order", ts_us=1)
        await gw.answer_crop(await gw.recv("request_crop"))
        for i in range(20):
            await gw.done(await gw.recv("action"))
            await show(screen())
        await gw.recv("turn_done")
        assert order in brain.prompts[-1] and "it shows:" not in brain.prompts[-1]

    play(brain, script)


def test_planning_overlaps_actions_and_local_milestones_then_independent_review():
    requests = []
    release = asyncio.Event()

    async def ask(images, prompt):
        requests.append(prompt)
        if "independently review" in prompt:
            return COMPLETE
        await release.wait()
        return PLAN

    brain = Script(WAIT, WAIT, Reply(calls=[Call("checkpoint", dict(step_id="find", evidence="Q4 row visible"))]),
                   Reply("premature", [KEY, *DONE.calls]), Reply("verified", DONE.calls))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="Export Q4", ts_us=1)
        for i in range(2):
            a = await gw.recv("action")
            if i == 1:
                assert requests
                release.set()
                while not agents[0].state.current:
                    await asyncio.sleep(0.01)
            await gw.done(a)
            await show(screen())
        a = await gw.recv("action")
        assert a["action"]["type"] == "key" and len(requests) == 1
        assert '"current": "save"' in brain.prompts[3]
        await gw.done(a)
        await show(screen(cue="green"))
        assert (await gw.recv("text"))["text"] == "verified"
        await gw.recv("turn_done")
        assert len(brain.prompts) == 5 and len(requests) == 2
        assert "Q4 row visible" in requests[-1]

    play(brain, script, make_guide=planner(ask, every_s=1000))


@pytest.mark.parametrize("ending", [DONE, Reply("done"), Reply(calls=[Call("answer", {"text": "done"})])])
def test_unfinished_checklist_blocks_all_completion_paths(ending):
    async def ask(images, prompt):
        if "independently review" in prompt:
            return '{"decision":"continue","reason":"verify the copy and export PDF"}'
        return "LEFT: verify the copy and export PDF"

    brain = Script((0.2, ending), ending, ending)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="Export Q4", ts_us=1)
        first = json.loads(await gw.ws.recv())
        assert first["type"] == "escalate" and "verify the copy" in first["reason"]
        assert len(brain.prompts) == 3 and "verify the copy" in brain.prompts[1]
        await gw.recv("turn_done")

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask)))


@pytest.mark.parametrize("reason,update,carry", [("new_user_text", "Use the second one", True),
                                                ("barge_in", "Use the second one", True),
                                                ("new_user_text", "/new open calendar", False),
                                                ("user_stop", "open calendar", False)])
def test_interrupted_goal_is_scoped_to_the_correction(reason, update, carry):
    brain = Script(Reply(calls=[Call("checkpoint", {"facts": {"invoice": "VX732"}})]), (30, DONE), DONE, DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="Export Q4", ts_us=1)
        while len(brain.prompts) < 2:
            await asyncio.sleep(0.01)
        await gw.send(type="interrupt", reason=reason, interrupt_id=1, ts_us=2)
        await gw.send(type="user_text", text=update, ts_us=3)
        await gw.recv("turn_done")
        prompt = brain.prompts[-1]
        assert ("Export Q4" in prompt) == carry and ("VX732" in prompt) == carry
        assert update.removeprefix("/new ") in prompt
        await gw.send(type="user_text", text="independent", ts_us=4)
        await gw.recv("turn_done")
        assert "Export Q4" not in brain.prompts[-1] and "VX732" not in brain.prompts[-1]

    play(brain, script)


def test_no_fresh_frame_is_not_success():
    brain = Script(Reply("saved", [KEY, *DONE.calls]))

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="save", ts_us=1)
        action = await gw.recv("action")
        await gw.send(type="action_result", action_id=action["action_id"], status="done", ts_us=2)
        assert "No fresh screen" in (await gw.recv("escalate"))["reason"]
        await gw.recv("turn_done")

    play(brain, script)


def test_stalled_work_gets_one_recovery_then_hands_back_even_with_no_step_limit():
    reviews = []

    async def ask(images, prompt):
        if "independently review" in prompt:
            reviews.append(prompt)
            return '{"decision":"continue","reason":"try a different path"}'
        return '{"decision":"keep"}'

    brain = Script(*([WAIT] * 30))

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="find the row", ts_us=1)
        for i in range(24):
            await gw.done(await gw.recv("action"))
            await show(screen(cue="green" if i % 2 else "red"))
        assert "No new evidence" in (await gw.recv("escalate"))["reason"]
        assert len(reviews) == 1 and "try a different path" in brain.prompts[12]

    play(brain, script, make_guide=planner(ask), max_steps=0)


@pytest.mark.parametrize("secret", ["hunter2", "private-input-" * 30])
def test_invalid_review_and_sensitive_text(secret):
    seen = []

    async def ask(images, prompt):
        seen.append(prompt)
        return "OK"

    brain = Script(Reply(calls=[Call("type", {"text": secret})]), DONE)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="enter value", ts_us=1)
        await gw.done(await gw.recv("action"))
        await show(screen())
        assert "No valid final review" in (await gw.recv("escalate"))["reason"]
        assert seen and secret[:12] not in "".join(seen)

    play(brain, script, make_guide=planner(ask))


@pytest.mark.parametrize("armed", [True, False])
def test_blocked_plan_wakes_a_waiting_reflex_or_slow_operator(armed):
    pause = asyncio.Event()

    async def ask(images, prompt):
        await pause.wait()
        return '{"decision":"blocked","reason":"Which account?"}'

    brain = Script(Reply(calls=[when()]) if armed else (30, Reply(calls=[KEY])))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="select account", ts_us=1)
        while not brain.prompts or (armed and not agents[0].reflexes.armed):
            await asyncio.sleep(0.01)
        pause.set()
        first = json.loads(await asyncio.wait_for(gw.ws.recv(), 1))
        assert first["type"] == "escalate" and first["reason"] == "Which account?"
        await gw.recv("turn_done")
        assert not agents[0].reflexes.armed

    play(brain, script, make_guide=planner(ask), reflex=True)


def test_new_milestone_cancels_an_in_flight_foreground_decision():
    second = asyncio.Event()
    plans = []

    async def ask(images, prompt):
        if "independently review" in prompt:
            return json.dumps(dict(decision="blocked", reason="check report"))
        plans.append(prompt)
        if len(plans) == 1:
            return PLAN
        await second.wait()
        return json.dumps(dict(decision="plan", steps=[dict(FIND, id="alternative")]))

    brain = Script(WAIT, (30, Reply(calls=[KEY])), DONE)

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="open report", ts_us=1)
        a = await gw.recv("action")
        while not agents[0].state.current:
            await asyncio.sleep(0.01)
        await gw.done(a)
        await show(screen())
        while len(brain.prompts) < 2:
            await asyncio.sleep(0.01)
        second.set()
        assert "check report" in (await gw.recv("escalate"))["reason"]
        assert '"current": "alternative"' in brain.prompts[2]

    play(brain, script, make_guide=planner(ask, every_s=0))


def test_review_timeout_does_not_report_success():
    async def ask(images, prompt):
        await asyncio.sleep(30)

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="export Q4", ts_us=1)
        first = json.loads(await asyncio.wait_for(gw.ws.recv(), 1))
        assert first["type"] == "escalate" and "unverified" in first["reason"]
        await gw.recv("turn_done")

    play(Script(Reply("saved", DONE.calls)), script, make_guide=planner(ask, timeout_s=0.05))


def test_interrupt_during_review_never_publishes_old_verdict():
    started = asyncio.Event()

    async def ask(images, prompt):
        if "independently review" not in prompt:
            return '{"decision":"keep"}'
        if "second one" in prompt:
            return '{"decision":"blocked","reason":"confirm second one"}'
        started.set()
        try:
            await asyncio.sleep(30)
        except asyncio.CancelledError:
            return COMPLETE

    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="export Q4", ts_us=1)
        await started.wait()
        await gw.send(type="interrupt", reason="new_user_text", interrupt_id=1, ts_us=2)
        await gw.send(type="user_text", text="second one", ts_us=3)
        first = json.loads(await gw.ws.recv())
        assert first["type"] == "escalate" and first["reason"] == "confirm second one"
        await gw.recv("turn_done")

    play(Script(Reply("saved", DONE.calls), DONE), script, make_guide=planner(ask))


def test_limit_cannot_certify_the_final_action_without_observation():
    async def script(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="save", ts_us=1)
        await gw.done(await gw.recv("action"))
        await show(screen(cue="green"))
        assert "step limit" in (await gw.recv("escalate"))["reason"]
        await gw.recv("turn_done")

    play(Script(Reply(calls=[KEY, *DONE.calls])), script, max_steps=1)


def test_arming_and_finishing_together_still_waits_for_the_event_then_checks_the_result():
    async def ask(images, prompt):
        if "independently review" in prompt:
            assert "it happened" in prompt
            return '{"decision":"complete","reason":"confirmation visible after the click"}'
        await asyncio.sleep(30)

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="click when yellow", ts_us=1)
        while not agents or not agents[0].reflexes.armed:
            await asyncio.sleep(0.01)
        await show(screen(door="yellow"))
        a = await gw.recv("action")
        assert a["action"]["type"] == "click"
        await gw.done(a)
        await show(screen(door="yellow", cue="green"))
        assert (await gw.recv("text"))["text"] == "confirmed"
        await gw.recv("turn_done")

    brain = Script(Reply("premature", [when(hold_ms=0), *DONE.calls]), Reply("confirmed", DONE.calls))
    play(brain, script, make_guide=planner(ask), reflex=True)


def test_fallback_refresh_keeps_the_live_decision_but_a_new_condition_invalidates_it():
    state = TaskState()
    now = time.monotonic()
    state.apply(PLAN, 0, now, moved=False)
    original = state.current
    for field, value in [("fallbacks", {"failed": "try search"}), ("complete_when", "invoice number visible")]:
        plan = json.dumps(dict(decision="plan", steps=[{**FIND, field: value}, SAVE]))
        state.apply(plan, state.version, now, moved=False)
        assert original.same_target(state.current) == (field == "fallbacks")
        assert state.reconsider.is_set() == (field == "complete_when")


@pytest.mark.parametrize("trigger", ["urgent", "failed", "fact", "advance", "elapsed"])
def test_slow_plan_has_room_to_run_but_new_evidence_or_urgency_wakes_it(monkeypatch, trigger):
    async def go():
        now = time.monotonic()
        monkeypatch.setattr(time, "monotonic", lambda: now)
        big = Big()
        guide = Guide(big, every_s=4.5, planning=True)
        state = TaskState()
        guide.begin("report", state)
        assert guide.poke(FRAME, [])
        await settle()
        now += 15
        await big.say(PLAN)
        state.record_action({"type": "click"}, 6, {"status": "done"})
        assert not guide.poke(FRAME, ["click"])
        now += 10
        assert not guide.poke(FRAME, ["click"])
        if trigger == "failed":
            state.failed("click")
        elif trigger == "fact":
            state.observe("row", "Q4")
        elif trigger == "advance":
            state.checkpoint({"step_id": "find", "evidence": "row"}, 7)
        elif trigger == "elapsed":
            now += 8
        assert guide.poke(FRAME, ["click"], urgent=trigger == "urgent")
        guide.end()

    asyncio.run(go())


FOCUS = dict(target="Q4 report", next="Use the search field", expect="Q4 row visible")
ADVANCE = json.dumps(dict(decision="advance", step_id="find", evidence="Q4 row visible"))


def test_guide_can_advance_only_the_observed_step_and_cannot_certify_the_task():
    state = TaskState()
    now = time.monotonic()
    state.apply(PLAN, 0, now, moved=False)
    state.apply(json.dumps(dict(decision="keep", focus=FOCUS)), 1, now, moved=True)
    assert "recheck_focus" in state.context(compact=True)
    assert not state.apply(ADVANCE, 1, now, moved=True)
    assert not state.apply(ADVANCE, 0, now, moved=False)
    assert state.apply(ADVANCE, 1, now, moved=False)
    assert state.current.id == "save" and state.completed == {"find": "Q4 row visible"}
    assert state.reconsider.is_set() and not state.focus
    with pytest.raises(ValueError):
        state.review(ADVANCE, now)
    assert state.review(json.dumps(dict(decision="advance", step_id="save", evidence="PDF visible")), now) == "continue"
    assert not state.pending


def test_invalid_focus_is_atomic_and_cannot_inject_actions():
    state = TaskState()
    now = time.monotonic()
    for focus in [[], {**FOCUS, "click": [1, 2]}, {**FOCUS, "target": " "}]:
        with pytest.raises(ValueError):
            state.apply(json.dumps(dict(json.loads(PLAN), focus=focus)), 0, now, moved=False)
        assert not state.pending and not state.facts and state.version == 0
    state.review(json.dumps(dict(decision="continue", reason="find Q4", focus=FOCUS)), now)
    assert "Q4 report" in state.context(compact=True) and "recheck_focus" not in state.context()
    state.record_action({"type": "key"}, 5, {"status": "done"})
    assert "recheck_focus" in state.context()


def test_in_flight_action_and_stale_frames_prevent_background_advancement():
    async def go():
        big = Big()
        state = TaskState()
        guide = Guide(big, planning=True, every_s=0)
        guide.begin("save", state)
        state.apply(PLAN, 0, time.monotonic(), moved=False)
        assert guide.poke(FRAME, [])
        await settle()
        state.dispatching = True
        await big.say(ADVANCE)
        assert state.current.id == "find" and not state.reconsider.is_set()
        state.dispatching = False
        state.record_action({"type": "key"}, FRAME.seq, {"status": "done"})
        assert not guide.poke(FRAME, [], urgent=True)
        assert await guide.review(FRAME, [], "check") == "unavailable"
        guide.end()

    asyncio.run(go())


def test_same_direction_scroll_requests_a_single_route_change_before_next_decision():
    reviews = []

    async def ask(images, prompt):
        if "independently review" not in prompt:
            return PLAN
        reviews.append(prompt)
        if len(reviews) == 1:
            return json.dumps(dict(decision="continue", reason="locate by name", focus=FOCUS))
        return json.dumps(dict(decision="complete", reason="PDF visible", verified={"find":"Q4", "save":"PDF"}))

    scroll = Reply(calls=[Call("scroll", {"direction": "down", "pixels": -400})])
    brain = Script(scroll, scroll, scroll, WAIT, WAIT, DONE)

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="Export Q4", ts_us=1)
        for i in range(5):
            a = await gw.recv("action")
            if i == 3:
                assert len(reviews) == 1 and FOCUS["target"] in brain.prompts[3]
            await gw.done(a)
            await show(screen(cue="green" if i % 2 else "red"))
        await gw.recv("turn_done")
        assert len(reviews) == 2

    play(brain, script, make_guide=planner(ask, every_s=1000))


def test_guide_facts_do_not_postpone_milestone_recovery():
    reviews = []

    async def ask(images, prompt):
        if "independently review" in prompt:
            reviews.append(prompt)
            return ADVANCE if len(reviews) == 1 else COMPLETE
        return PLAN

    brain = Script(*([WAIT] * 6), DONE)

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="Export Q4", ts_us=1)
        for i in range(6):
            a = await gw.recv("action")
            while not agents[0].state.current:
                await asyncio.sleep(.01)
            agents[0].state.observe("page", str(i))
            await gw.done(a)
            await show(screen())
        await gw.recv("turn_done")
        assert len(reviews) == 2 and '"current": "save"' in brain.prompts[-1]

    play(brain, script, make_guide=planner(ask, every_s=1000))


def test_optional_route_timeout_does_not_end_the_task_or_certify_success():
    async def ask(images, prompt):
        if "independently review" in prompt:
            await asyncio.sleep(5)
        return PLAN

    brain = Script(*([WAIT] * 6), DONE)

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="Export Q4", ts_us=1)
        for i in range(6):
            a = await gw.recv("action")
            while not agents[0].state.current:
                await asyncio.sleep(.01)
            await gw.done(a)
            await show(screen())
        assert "No valid final review" in (await gw.recv("escalate"))["reason"]
        assert "Route check unavailable" in brain.prompts[-1]
        await gw.recv("turn_done")

    play(brain, script, make_guide=planner(ask, every_s=1000, timeout_s=0.1))


OUTPUTS = {"pdf": "/out/Q4  final.pdf", "csv": "/out/data.csv"}
RECEIPTS = {
    "pdf": dict(target=OUTPUTS["pdf"], check="opened", matches=True, content="Page 1 shows the Q4 totals"),
    "csv": dict(target=OUTPUTS["csv"], check="compared", matches=True, content="All 30 records match"),
}


@pytest.mark.parametrize("bad", [None, {}, {"target": OUTPUTS["csv"]},
                                  dict(RECEIPTS["csv"], content=OUTPUTS["csv"]),
                                  dict(RECEIPTS["csv"], target="/source/data.csv"),
                                  dict(RECEIPTS["csv"], matches=False),
                                  dict(RECEIPTS["csv"], check="sent")])
def test_delivery_requires_independent_content_checks_even_after_every_checkpoint(bad):
    state = TaskState()
    now = time.monotonic()
    plan = json.dumps(dict(json.loads(PLAN), deliverables=OUTPUTS))
    assert state.apply(plan, 0, now, moved=False)
    for name in ("find", "save"):
        state.checkpoint(dict(step_id=name, evidence="looks done", receipts=RECEIPTS), 1)
    assert not state.pending and not state.receipts
    verdict = dict(decision="complete", reason="files saved", deliverables={})
    partial = {"pdf": RECEIPTS["pdf"]}
    if bad is not None:
        partial["csv"] = bad
    assert state.review(json.dumps(dict(verdict, receipts=partial)), now) == "continue"
    assert "csv" in state.feedback and "pdf" not in state.feedback
    state.record_action({"type": "click"}, 2, {"status": "done"})
    assert not state.receipts
    assert state.review(json.dumps(dict(verdict, receipts=RECEIPTS)), now) == "complete"


def test_manifest_survives_replanning_expiry_and_rejects_destination_substitution():
    state = TaskState()
    now = time.monotonic()
    state.apply(json.dumps(dict(json.loads(PLAN), deliverables=OUTPUTS)), 0, now, moved=True)
    state.apply(PLAN, state.version, now, moved=False)
    state.invalidate()
    assert state.deliverables == OUTPUTS and "/out/Q4  final.pdf" in state.context(compact=True)
    with pytest.raises(ValueError):
        state.apply(json.dumps(dict(json.loads(PLAN), deliverables={"pdf": "/out/Q4 final.pdf"})),
                    state.version, now, moved=False)
    assert state.deliverables == OUTPUTS and not state.pending
    assert not state.corrected("use different targets").deliverables


def test_long_task_review_must_inventory_outputs_even_without_a_plan():
    state = TaskState()
    for i in range(8):
        state.record_action({"type": "key"}, i, {"status": "done"})
    now = time.monotonic()
    result = dict(decision="complete", reason="final state visible")
    assert state.review(json.dumps(result), now) == "continue"
    assert state.review(json.dumps(dict(result, deliverables={})), now) == "complete"


def test_realtime_route_does_not_block_actions_or_replace_the_plan(monkeypatch):
    monkeypatch.setattr("kotodama_model.guide.URGENT_S", 0)
    started, release = asyncio.Event(), asyncio.Event()
    reviews = []

    async def ask(images, prompt):
        if "different route in the background" in prompt:
            started.set()
            await release.wait()
            return json.dumps(dict(decision="keep", focus=FOCUS, steps=[], deliverables=OUTPUTS))
        if "independently review" in prompt:
            reviews.append(prompt)
            return json.dumps(dict(decision="complete", reason="PDF visible", verified={"find":"Q4", "save":"PDF"}))
        return PLAN

    scroll = Reply(calls=[Call("scroll", {"direction": "down", "pixels": -400})])
    brain = Script(scroll, scroll, scroll, WAIT, DONE)

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="find report", ts_us=1)
        for i in range(3):
            await gw.done(await gw.recv("action"))
            await show(screen(cue="green" if i % 2 else "red"))
        await asyncio.wait_for(started.wait(), 2)
        a = await asyncio.wait_for(gw.recv("action"), 1)
        assert not reviews and agents[0].state.current.id == "find"
        release.set()
        while not agents[0].state.focus:
            await asyncio.sleep(.01)
        assert not agents[0].state.deliverables
        await gw.done(a)
        await show(screen())
        await gw.recv("turn_done")
        assert len(reviews) == 1 and FOCUS["target"] in brain.prompts[-1]

    play(brain, script, make_guide=planner(ask, every_s=1000), reflex=True)


@pytest.mark.parametrize("failure", [False, True])
def test_realtime_recovery_and_give_up_never_wait_for_guide(failure):
    pending = asyncio.Event()

    async def ask(images, prompt):
        assert "independently review" not in prompt
        await pending.wait()

    fail = Reply(calls=[Call("terminate", {"status":"failure"})])
    brain = Script(*([fail] if failure else [WAIT] * 12), WAIT)

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="find report", ts_us=1)
        for i in range(1 if failure else 13):
            a = await asyncio.wait_for(gw.recv("action"), 2)
            await gw.done(a)
            await show(screen())
        assert not pending.is_set()
        await gw.send(type="interrupt", reason="user_stop", interrupt_id=1, ts_us=2)

    play(brain, script, make_guide=planner(ask), reflex=True)


def test_route_rejects_stale_and_conflicting_results():
    state = TaskState()
    now = time.monotonic()
    state.apply(PLAN, 0, now, moved=False)
    version = state.version
    suggestion = dict(decision="keep", focus=FOCUS)
    assert not state.apply_route(suggestion, version, now - 31, moved=False)
    assert not state.apply_route(json.loads(ADVANCE), version, now, moved=False)
    assert not state.apply_route(dict(decision="blocked", reason="stale"), version, now, moved=True)
    state.checkpoint(dict(step_id="find", evidence="row"), 1)
    assert not state.apply_route(suggestion, version, now, moved=False)
    assert not state.focus and not state.stop and not state.reconsider.is_set()


def output_task():
    state = TaskState("Export Q4")
    state.apply(json.dumps(dict(json.loads(PLAN), deliverables=OUTPUTS)), 0, time.monotonic(), moved=False)
    return state


def test_first_explicit_inventory_is_fixed_even_if_empty():
    state = TaskState()
    state.apply(PLAN, 0, time.monotonic(), moved=False)
    assert not state.inventory_fixed
    state.apply('{"decision":"keep","deliverables":{}}', state.version, time.monotonic(), moved=False)
    with pytest.raises(ValueError):
        state.apply(json.dumps(dict(decision="keep", deliverables=OUTPUTS)), state.version, time.monotonic(), moved=False)
    assert state.inventory_fixed and not state.deliverables and not state.check_due
    assert not state.corrected("also save data").inventory_fixed


def test_interim_check_tracks_corrections_across_frames_without_certifying_delivery():
    state = output_task()
    now = time.monotonic()
    data = dict(decision="inspect", receipts={"pdf": RECEIPTS["pdf"]},
                issues={"csv": "Wrong location, compare the saved CSV"}, focus=FOCUS)
    assert state.inspect_outputs(data, state.version, now, moved=True)
    assert state.inspected.keys() == {"pdf"} and not state.receipts
    assert state.delivery_issues == data["issues"] and "recheck_focus" in state.context(compact=True)
    state.record_action({"type":"key"}, 1, {"status":"done"})
    invisible = dict(decision="inspect", unseen=["pdf","csv"])
    assert state.inspect_outputs(invisible, state.version, now, moved=False)
    assert state.delivery_issues and state.inspected
    corrected = dict(decision="inspect", receipts={"csv": RECEIPTS["csv"]}, issues={"pdf":"wrong month"})
    assert state.inspect_outputs(corrected, state.version, now, moved=False)
    assert state.inspected.keys() == {"csv"} and state.delivery_issues == {"pdf":"wrong month"}
    assert state.inspect_outputs(dict(decision="inspect", receipts=RECEIPTS), state.version, now, moved=False)
    assert not state.delivery_issues and not state.completed and not state.receipts
    assert state.review(COMPLETE, now) == "continue"
    assert not state.corrected("change month").inspected


@pytest.mark.parametrize("data", [
    dict(unseen=["pdf"]), dict(unseen=["csv","csv"]), dict(unseen=["pdf","other"]),
    dict(issues={"pdf":"missing"}, unseen=["pdf","csv"]),
    dict(receipts={"pdf": dict(RECEIPTS["pdf"], matches=False)}, unseen=["csv"]),
    dict(receipts={"pdf": dict(RECEIPTS["pdf"], target="/incorrect")}, unseen=["csv"]),
])
def test_partial_or_contradictory_inspection_is_atomic(data):
    state = output_task()
    with pytest.raises(ValueError):
        state.inspect_outputs(dict(decision="inspect", **data), state.version, time.monotonic(), moved=False)
    assert not state.inspected and not state.delivery_issues


def test_old_inspection_cannot_redirect_current_work():
    state = output_task()
    now = time.monotonic()
    data = dict(decision="inspect", receipts=RECEIPTS, focus=FOCUS)
    version = state.version
    assert not state.inspect_outputs(data, version, now-31, moved=False)
    state.checkpoint(dict(step_id="find", evidence="Q4 row"), 3)
    assert not state.inspect_outputs(data, version, now, moved=False)
    assert not state.focus and not state.inspected and state.check_due


def test_opening_inventory_and_asynchronous_inspection_share_one_guide_slot():
    async def go():
        big = Big()
        state = TaskState("Export Q4")
        guide = Guide(big, every_s=0, planning=True)
        guide.begin(state.goal, state)
        assert guide.poke(FRAME, [])
        await settle()
        assert "fixed delivery checklist" in big.asked[0][1]
        await big.say(json.dumps(dict(json.loads(PLAN), deliverables=OUTPUTS)))
        for seq in (1,2,3):
            state.record_action({"type":"click"}, seq, {"status":"done"})
            assert state.check_due == (seq == 3)
        guide.request_route()
        assert guide.poke(FRAME, [])
        await settle()
        assert "Audit the fixed delivery checklist" in big.asked[-1][1]
        inspection_prompt = big.asked[-1][1]
        assert '"unseen": ["pdf", "csv"]' in inspection_prompt
        assert '"find"' not in inspection_prompt and '"save"' not in inspection_prompt
        assert not state.check_due
        state.record_action({"type":"key"}, 4, {"status":"done"})
        state.checkpoint(dict(facts={"row":"Q4"}), 7)
        assert not guide.poke(FRAME, []) and len(big.waiting) == 1
        await big.say(json.dumps(dict(decision="inspect", issues={"pdf":"check page"}, unseen=["csv"], focus=FOCUS)))
        assert "check page" in state.context(compact=True) and not state.reconsider.is_set()
        assert state.check_due and guide.poke(FRAME, [])
        await settle()
        await big.say(json.dumps(dict(decision="inspect", receipts=RECEIPTS)))
        assert state.inspected.keys() == OUTPUTS.keys() and not state.delivery_issues
        assert guide.poke(FRAME, [])
        await settle()
        await big.say(json.dumps(dict(decision="keep", deliverables={"extra":"new target"})))
        assert state.check_due and state.deliverables == OUTPUTS and state.current.id == "find"
        guide.end()

    asyncio.run(go())


GROUP = {"batch": "All requested files under /out"}
MEMBERS = {k: dict(parent="batch", target=v, source="Q4 brief, export table") for k, v in OUTPUTS.items()}
COVERAGE = dict(target=GROUP["batch"], check="compared", matches=True, content="Both brief entries match the export")


def collection():
    state = TaskState("Deliver the files in the brief")
    state.apply(json.dumps(dict(decision="keep", deliverables=GROUP, collections=["batch"])),
                0, time.monotonic(), moved=False)
    return state


@pytest.mark.parametrize("review", [True, False])
def test_discovery_advance_commits_members_and_progress_together(review):
    state = collection()
    now = time.monotonic()
    state.apply(PLAN, 0, now, moved=False)

    def advance(children):
        text = json.dumps(dict(json.loads(ADVANCE), children=children))
        return state.review(text, now) if review else state.apply(text, state.version, now, moved=False)

    with pytest.raises(ValueError):
        advance({"pdf": dict(MEMBERS["pdf"], parent="unknown")})
    assert state.current.id == "find" and not state.inventory.children
    assert advance(MEMBERS)
    assert state.current.id == "save" and state.deliverables == {**GROUP, **OUTPUTS}


def test_discovered_members_survive_replanning_and_require_independent_final_coverage():
    state = collection()
    now = time.monotonic()
    done = dict(decision="complete", reason="ready", receipts={"batch": COVERAGE})
    assert state.review(json.dumps(done), now) == "continue"
    scan = dict(decision="inspect", children=MEMBERS, unseen=["batch"])
    assert state.inspect_outputs(scan, 0, now, moved=True)
    assert state.check_due and state.deliverables == {**GROUP, **OUTPUTS}
    assert "Q4 brief" in state.inspection_context() and "data.csv" in state.context(compact=True)
    state.invalidate()
    state.apply(json.dumps(dict(decision="keep")), state.version, now, moved=False)
    proofs = {"batch": COVERAGE, **RECEIPTS}
    state.inspect_outputs(dict(decision="inspect", receipts=proofs), state.version, now, moved=False)
    assert state.inspected.keys() == proofs.keys() and not state.receipts
    assert state.review(json.dumps(done), now) == "continue"
    assert state.review(json.dumps(dict(done, receipts=RECEIPTS)), now) == "continue"
    assert state.review(json.dumps(dict(done, receipts=proofs)), now) == "complete"
    assert not state.corrected("new brief").inventory.children


@pytest.mark.parametrize("bad", [
    {"batch": MEMBERS["pdf"]}, {"a": dict(MEMBERS["pdf"], source=" ")},
    {"a": dict(MEMBERS["pdf"], parent="csv")}, {"pdf": dict(MEMBERS["pdf"], target="/elsewhere")},
    {"a": MEMBERS["pdf"]}, {"a": dict(MEMBERS["csv"], parent="bogus")},
])
def test_children_are_append_only_and_atomic(bad):
    state = collection()
    now = time.monotonic()
    state.apply(json.dumps(dict(decision="keep", children={"pdf": MEMBERS["pdf"]})), 0, now, moved=False)
    with pytest.raises(ValueError):
        state.inspect_outputs(dict(decision="inspect", children={"csv": MEMBERS["csv"], **bad},
                                   issues={"pdf": "bad"}, unseen=["batch"]), 0, now, moved=False)
    assert state.inventory.children.keys() == {"pdf"} and not state.delivery_issues


def test_repair_counts_only_confirmed_attempts_visible_at_request_time():
    state = output_task()
    now = time.monotonic()
    data = dict(decision="inspect", issues={"pdf": "wrong page"}, unseen=["csv"], failed_repairs=["pdf"])
    def check(seq):
        state.inspect_outputs(data, state.version, now, moved=True, through=seq)
    check(0)
    state.record_action({"type":"key"}, 1, {"status":"done"})
    state.note_attempt("pdf", "ctrl+s")
    check(0)
    assert not state.repair_failures
    check(1)
    check(1)
    assert state.repair_failures == {"pdf": 1} and not state.repair_target
    state.record_action({"type":"key"}, 2, {"status":"done"})
    state.note_attempt("pdf", "Return")
    check(2)
    assert state.repair_target == "pdf" and state.reconsider.is_set()
    assert not state.corrected("forget report").repair_target
    with pytest.raises(ValueError):
        state.verify_repair("pdf", dict(receipts={"pdf": RECEIPTS["csv"]}))
    assert state.repair_target == "pdf"
    state.verify_repair("pdf", dict(receipts={"pdf": RECEIPTS["pdf"]}))
    assert not state.repair_failures and not state.repair_target and not state.receipts


def test_live_inventory_does_not_pause_for_repair():
    state = TaskState()
    state.apply(json.dumps(dict(decision="keep", deliverables=OUTPUTS, live=True)), 0, time.monotonic(), moved=False)
    state.delivery_issues["csv"] = "late"
    state.note_attempt("csv", "press")
    assert not state.attempts and state.timed and state.deliverables == OUTPUTS


@pytest.mark.parametrize("mode", ["verified", "exhausted", "changed", "blocked"])
def test_guide_actuation_requires_two_repairs_and_verified_handback(mode):
    rounds = []
    inspected = []
    stale = asyncio.Event()
    resume = asyncio.Event()

    async def ask(images, prompt):
        if "independently review" in prompt:
            return json.dumps(dict(decision="complete", reason="reopened", receipts=RECEIPTS))
        if "operator is paused" in prompt:
            rounds.append(prompt)
            if mode == "changed" and len(rounds) == 1:
                stale.set()
                await resume.wait()
                return json.dumps(dict(decision="act", call=dict(action="key", keys=["Delete"])))
            if mode == "blocked":
                return json.dumps(dict(decision="blocked", reason="Confirm destination"))
            if mode == "exhausted":
                return json.dumps(dict(decision="verified", receipts={}))
            if "guide-key" in prompt:
                return json.dumps(dict(decision="verified", receipts={"pdf": RECEIPTS["pdf"]}))
            return json.dumps(dict(decision="act", call=dict(action="key", keys=["guide-key"])))
        if "Audit the fixed" in prompt:
            if rounds:
                return json.dumps(dict(decision="inspect", receipts=RECEIPTS))
            inspected.append(prompt)
            return json.dumps(dict(decision="inspect", issues={"pdf":f"bad page (audit {len(inspected)})"}, unseen=["csv"],
                                   failed_repairs=["pdf"] if "repair_candidates" in prompt else []))
        return json.dumps(dict(decision="keep", deliverables=OUTPUTS))

    def key(name):
        return Reply(calls=[Call("key", {"keys": [name]})])

    async def brain(images, prompt):
        if rounds:
            assert mode in ("verified", "changed") and "Guide verified pdf" in prompt
            return Reply("finished", DONE.calls)
        if "delivery_issues" in prompt:
            await asyncio.sleep(0.06)
            return key("fix" + str(len(inspected)))
        await asyncio.sleep(0.06)
        return key("open" + str(len(inspected)))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="Export Q4", ts_us=1)
        for i in range(6):  # 3 actions, one already in flight at first audit, two attempts
            a = await gw.recv("action")
            await gw.done(a)
            await show(screen(cue="green" if i % 2 else "yellow"))
        if mode == "changed":
            await stale.wait()
            await show(screen(door="black"))
            await asyncio.sleep(0.05)
            resume.set()
        if mode in ("verified", "changed"):
            a = await gw.recv("action")
            assert a["action"]["combo"] == "guide-key"
            await gw.done(a)
            await show(screen(door="blue"))
            assert (await gw.recv("text"))["text"] == "finished"
            assert len(rounds) == (3 if mode == "changed" else 2)
        else:
            await gw.recv("escalate")
            assert len(rounds) == (6 if mode == "exhausted" else 1)
        await gw.recv("turn_done")

    play(brain, script, reflex=True, make_guide=planner(ask, every_s=0))


def test_collection_repair_needs_every_member_even_after_discovery():
    state = collection()
    state.delivery_issues["batch"] = "missing exports"
    state.repair_failures["batch"] = 2
    parent = dict(receipts={"batch": COVERAGE})
    with pytest.raises(ValueError):
        state.verify_repair("batch", parent)
    state.discover_members("batch", dict(children=MEMBERS))
    with pytest.raises(ValueError):
        state.verify_repair("batch", parent)
    state.verify_repair("batch", dict(receipts={"batch": COVERAGE, **RECEIPTS}))
    assert not state.repair_target and not state.receipts and len(state.inspected) == 3


@pytest.mark.parametrize("bad", [
    {"action":"terminate"}, {"action":"run_skill"}, {"action":"when"}, {"action":"type","text":42},
    {"action":"key","keys":["ctrl","s"],"then":{"action":"key"}}, {"action":"left_click","coordinate":[1]},
    [{"action":"left_click","coordinate":[1,2]}],
])
def test_repair_cannot_delegate_or_chain_actions(bad):
    from vllm_sensevoice import repair_call

    with pytest.raises(ValueError):
        repair_call(bad)


@pytest.mark.parametrize("live", [True, False])
def test_one_off_watch_protects_only_while_armed_unless_task_is_live(live):
    async def ask(images, prompt):
        return json.dumps(dict(decision="keep", deliverables=OUTPUTS, live=live))

    brain = Script((0.1, Reply(calls=[when()])), (3, DONE))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="Wait for export then check the files", ts_us=1)
        while not agents or not agents[0].reflexes.armed:
            await asyncio.sleep(0.01)
        agent = agents[0]
        assert agent.state.timed and agent.state.inventory_fixed
        await show(screen(door="yellow"))
        a = await gw.recv("action")
        await gw.done(a)
        await show(screen(door="yellow"))
        while len(brain.prompts) < 2:
            await asyncio.sleep(0.01)
        assert not agent.reflexes.armed and agent.state.timed is live
        agent.state.delivery_issues["csv"] = "wrong rows"
        agent.state.note_attempt("csv", "fix rows")
        assert bool(agent.state.attempts) is not live

    play(brain, script, reflex=True, make_guide=planner(ask, every_s=1000))


def test_evidence_uses_fresh_post_attempt_audits_and_prefers_leaf_outputs():
    state = collection()
    now = time.monotonic()
    state.apply(json.dumps(dict(decision="keep", children=MEMBERS)), 0, now, moved=False)
    state.delivery_issues = {"batch": "incomplete", "csv": "wrong totals", "pdf": "wrong page"}
    assert state.priority_issue == "csv"
    state.record_action({"type": "key"}, 1, {"status": "done"})
    state.note_attempt("csv", "save")
    assert '"collect_evidence": "csv"' in state.context(compact=True)
    assert '"collect_evidence": "csv"' in state.inspection_context()
    audit = dict(decision="inspect", unseen=["batch", "pdf", "csv"])

    def check(seq, through=1, at=now):
        return state.inspect_outputs(audit, 0, at, moved=True, through=through, frame_seq=seq)

    assert check(1, through=0) and not state.evidence_misses
    assert check(2) and check(2)
    assert state.evidence_misses == {"csv": 1} and not state.repair_target
    assert not check(3, at=now-31)
    with pytest.raises(ValueError):
        state.inspect_outputs(dict(decision="inspect", unseen=["csv"]), 0, now, moved=False, through=1, frame_seq=3)
    assert not state.repair_target
    assert check(4) and state.evidence_target == state.repair_target == "csv"
    assert state.reconsider.is_set() and not state.repair_failures
    assert not state.corrected("new output").collect_evidence
    with pytest.raises(ValueError):
        state.resolve_evidence("csv", dict(decision="issue", id="pdf", evidence="wrong row", fix="re-export"))
    state.resolve_evidence("csv", dict(decision="issue", id="csv", evidence="row 2 says Q1", fix="export Q4"))
    assert not state.evidence_misses and not state.repair_target and not state.receipts
    assert "row 2" in state.delivery_issues["csv"] and "export Q4" in state.context()


@pytest.mark.parametrize("visible", ["receipt", "defect", "timed"])
def test_evidence_streak_stops_on_visibility_and_does_not_preempt_live_work(visible):
    state = output_task()
    state.delivery_issues["pdf"] = "wrong page"
    state.record_action({"type": "click"}, 1, {"status": "done"})
    state.note_attempt("pdf", "export")

    def audit(seq, **kw):
        state.inspect_outputs(dict(decision="inspect", **kw), state.version, time.monotonic(),
                              moved=False, through=1, frame_seq=seq)

    audit(2, unseen=list(OUTPUTS))
    assert state.evidence_misses == {"pdf": 1}
    if visible == "timed":
        state.timed = True
        audit(3, unseen=list(OUTPUTS))
        assert not state.repair_target and not state.reconsider.is_set()
        return
    if visible == "receipt":
        audit(3, unseen=["csv"], receipts={"pdf": RECEIPTS["pdf"]})
    else:
        audit(3, unseen=["csv"], issues={"pdf": "old month"})
    assert not state.collect_evidence and not state.evidence_misses
    audit(4, unseen=list(OUTPUTS))
    assert not state.repair_target and not state.receipts


@pytest.mark.parametrize("call", [
    dict(action="key", keys=["Delete"]), dict(action="key", keys=["ctrl", "s"]),
    dict(action="key", keys=["Tab+Return"]), dict(action="type", text="submit\n"),
    dict(action="double_click", coordinate=[23, 10]), dict(action="run_skill"),
])
def test_evidence_rejects_write_shortcuts_and_chained_calls(call):
    from vllm_sensevoice import repair_call

    with pytest.raises(ValueError):
        repair_call(call, gathering=True)


@pytest.mark.parametrize("verdict", ["verified", "issue"])
def test_two_unseen_reports_switch_to_navigation_only_then_return_to_foreground(verdict):
    rounds = []
    seen = []
    final = []
    keys = iter(range(1, 10))

    async def ask(images, prompt):
        if "independently review" in prompt:
            final.append(prompt)
            return json.dumps(dict(decision="complete", reason="reopened", receipts=RECEIPTS))
        if "evidence collection only" in prompt:
            rounds.append(prompt)
            if len(rounds) == 1:
                return json.dumps(dict(decision="act", call=dict(action="type", text="not permitted")))
            if len(rounds) == 2:
                return json.dumps(dict(decision="act", call=dict(action="key", keys=["Alt", "Tab"])))
            if verdict == "issue":
                return json.dumps(dict(decision="issue", id="pdf", evidence="wrong month", fix="export Q4"))
            return json.dumps(dict(decision="verified", receipts={"pdf": RECEIPTS["pdf"]}))
        if "Audit the fixed" in prompt:
            seen.append(prompt)
            if len(seen) == 1:
                return json.dumps(dict(decision="inspect", issues={"pdf": "wrong page"}, unseen=["csv"]))
            return json.dumps(dict(decision="inspect", unseen=list(OUTPUTS)))
        return json.dumps(dict(decision="keep", deliverables=OUTPUTS))

    async def brain(images, prompt):
        if rounds:
            if verdict == "issue":
                assert "wrong month" in prompt
                return Reply(calls=[Call("key", {"keys": ["F9"]})])
            assert "Guide verified pdf" in prompt
            return Reply("verified", DONE.calls)
        await asyncio.sleep(0.07)
        return Reply(calls=[Call("key", {"keys": [f"F{next(keys)}"]})])

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="Export Q4", ts_us=1)
        for i in range(6):
            a = await gw.recv("action")
            await gw.done(a)
            await show(screen(cue="yellow" if i % 2 else "blue"))
        a = await gw.recv("action")
        assert a["action"]["combo"].lower() == "alt+tab"
        assert all('"collect_evidence": "pdf"' in p for p in seen[1:3])
        assert not agents[0].state.repair_failures
        await gw.done(a)
        await show(screen(door="blue"))
        if verdict == "verified":
            assert (await gw.recv("text"))["text"] == "verified"
            await gw.recv("turn_done")
            assert len(final) == 1
        else:
            assert (await gw.recv("action"))["action"]["combo"] == "F9"
            assert not agents[0].state.receipts and not final
        assert len(rounds) == 3

    play(brain, script, reflex=True, make_guide=planner(ask, every_s=0))
