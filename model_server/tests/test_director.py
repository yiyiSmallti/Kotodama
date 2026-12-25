"""Decision authority, per-output proof and the real WebSocket dispatch path."""

import asyncio
import json
import time

import pytest

from kotodama_model.computer_use import Call, Reply
from kotodama_model.director import Director, Operation
from kotodama_model.guide import Guide
from kotodama_model.task import TaskState
from test_bridge_memory import DONE, Script, play, screen

KEY = dict(action="key", keys=["ctrl", "s"], target="editor in foreground")
CLICK = dict(action="left_click", target="save button")
TYPE = dict(action="type", target="name field", text="chosen by supervisor")
OUTPUTS = dict(pdf="summary.pdf", sheet="details.csv")
PROOF = {k: dict(target=v, check="opened", content="Q4 sales with total 950", matches=True)
         for k, v in OUTPUTS.items()}


def assignment(item="pdf", ops=None, **extra):
    return dict(decision="assign", item=item, objective="save summary", until="save dialog visible",
                operations=ops if ops is not None else [KEY], **extra)


def test_discovery_is_atomic_and_cannot_keep_adding_members():
    state = TaskState()
    d = Director(state)
    d.decide(assignment("files", deliverables={"files": "selected reports"}, collections=["files"]))
    children = {k: dict(parent="files", target=v, source="user's brief, line 1") for k, v in OUTPUTS.items()}
    with pytest.raises(ValueError):
        d.decide(assignment(children=children, ops=[CLICK, dict(action="terminate")]))
    assert not state.inventory.children
    d.decide(assignment(children=children))
    assert d.item == "pdf" and not state.inspected
    with pytest.raises(ValueError):
        d.decide(assignment(children={"extra": dict(parent="files", target="extra", source="some page")}))
    with pytest.raises(ValueError):
        d.decide(assignment("sheet", receipts={"files": dict(PROOF["pdf"], target="selected reports")}))
    d.decide(assignment("sheet", receipts={"pdf": PROOF["pdf"]}))
    d.decide(dict(decision="review", receipts={"sheet": PROOF["sheet"]}))
    assert not d.review(dict(decision="complete", reason="done", receipts=PROOF))
    assert "files" not in state.receipts


@pytest.mark.parametrize("bad", [
    assignment("sheet"), assignment("other"), assignment("sheet", facts={"a": "typed"}),
    assignment("sheet", receipts={"pdf": dict(PROOF["pdf"], matches=False)}),
    assignment("sheet", receipts={"sheet": PROOF["sheet"]}),
    assignment("sheet", receipts={"pdf": dict(PROOF["pdf"], target="wrong")}),
    assignment("sheet", receipts={"pdf": dict(PROOF["pdf"], content="summary.pdf")}),
    assignment("pdf", ops=[]), assignment("pdf", ops=[KEY]*5),
    assignment("pdf", ops=[dict(TYPE, text="go\n"),dict(KEY, keys=["Return"])]),
    assignment("pdf", ops=[dict(CLICK, coordinate=[0,0])]),
    assignment("sheet", children={"sheet2":dict(target="xxx", parent="pdf", source="report")}),
    dict(decision="advance", step_id="pdf"), dict(decision="complete"), dict(decision="review"),
])
def test_unsupported_transition_never_mutates_the_contract(bad):
    state = TaskState()
    d = Director(state)
    d.decide(assignment(deliverables=OUTPUTS))
    with pytest.raises(ValueError):
        d.decide(bad)
    assert state.deliverables == OUTPUTS and d.item == "pdf"
    assert not state.inspected and not state.facts and not d.ready


@pytest.mark.parametrize("call", [
    Call("terminate"), Call("when"), Call("run_skill"), Call("zoom"),
    Call("type", {"text":"different input"}), Call("key", {"keys":["Delete"]}),
    Call("left_click", {"coordinate":[500,200],"then":{"action":"key"}}),
])
def test_no_action_substitution_or_chaining(call):
    op = Operation.parse(CLICK)
    with pytest.raises(ValueError):
        op.bind(Reply(calls=[call]))
    with pytest.raises(ValueError):
        op.bind(Reply(calls=[Call("left_click", dict(coordinate=[1,1])), call]))


def test_foreground_cannot_change_payload_or_key():
    with pytest.raises(ValueError):
        Operation.parse(KEY).bind(Reply(calls=[Call("key", {"keys":["Delete"]})]))
    op = Operation.parse(TYPE)
    with pytest.raises(ValueError):
        op.bind(Reply(calls=[Call("type", {"text":"new payload"})]))
    assert op.bind(Reply(calls=[Call("type", {"text":"@prepared"})])).args["text"] == TYPE["text"]


def test_reopen_one_leaf_after_review():
    state = TaskState()
    d = Director(state)
    with pytest.raises(ValueError):
        d.review(dict(decision="complete",reason="mine"))
    d.decide(assignment(deliverables=OUTPUTS))
    d.decide(assignment("sheet", receipts={"pdf":PROOF["pdf"]}))
    d.decide(dict(decision="review",receipts={"sheet":PROOF["sheet"]}))
    assert not d.review(dict(decision="continue",reason="see the actual PDF",item="pdf"))
    assert d.item=="pdf" and set(state.inspected)=={"sheet"}
    with pytest.raises(ValueError):
        d.decide(dict(decision="review"))
    d.decide(dict(decision="review",receipts={"pdf":PROOF["pdf"]}))
    assert d.review(dict(decision="complete",reason="all confirmed",receipts=PROOF))


def test_director_exclusively_assigns_and_reviews_on_new_screens():
    seen = []
    plans = [
        assignment(ops=[CLICK,TYPE], deliverables=OUTPUTS),
        assignment("sheet", receipts={"pdf": PROOF["pdf"]}),
        dict(decision="review", receipts={"sheet":PROOF["sheet"]}),
        dict(decision="complete", reason="verified", receipts=PROOF),
    ]

    async def ask(images, prompt):
        seen.append((images, prompt))
        return json.dumps(plans[len(seen)-1])

    brain = Script(Reply(calls=[Call("left_click",dict(coordinate=[500,300]))]),
                   Reply(calls=[Call("type",dict(text="@prepared"))]),
                   Reply(calls=[Call("key",dict(keys=KEY["keys"]))]))

    async def script(show, gw, agents):
        pics = [screen(cue=color) for color in ("green", "red", "blue", "black")]
        await show(pics[0])
        await gw.send(type="user_text", text="top-level instruction", ts_us=1)
        for i, expected in enumerate(["click","type_text","key"]):
            action = await gw.recv("action")
            assert action["action"]["type"] == expected
            if i == 1:
                assert action["action"]["text"] == TYPE["text"]
            await gw.done(action)
            await show(pics[i+1])
        assert (await gw.recv("text"))["text"] == "verified"
        await gw.recv("turn_done")
        assert all("top-level instruction" not in s and "details.csv" not in s for s in brain.prompts)
        assert "name field" not in brain.prompts[0] and TYPE["text"] not in brain.prompts[1]
        assert len(seen)==4 and "independently review" in seen[-1][1]
        assert [s[0][0] for s in seen] == [pics[0],pics[2],pics[3],pics[3]]

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask,directing=True)),reflex=True)


@pytest.mark.parametrize("mode", ["stale","success","swap","extra","facts","timeout"])
def test_invalid_worker_turn_stops_queued_calls(mode):
    seen = []
    release = asyncio.Event()

    async def ask(images, prompt):
        seen.append(prompt)
        if len(seen) == 1:
            return json.dumps(assignment(ops=[CLICK,TYPE],deliverables=OUTPUTS))
        return json.dumps(dict(decision="blocked",reason="check focus"))

    async def brain(images, prompt):
        calls = [Call("left_click",dict(coordinate=[400,400]))]
        if mode == "stale":
            if release.is_set():
                assert "Locate the target anew" in prompt
                return Reply(calls=[Call("checkpoint", {"facts": {"target": "gone"}})])
            release.set()
            await asyncio.sleep(.07)
        if mode == "timeout":
            agent[0].guide.director.issued = time.monotonic()-100
        if mode == "success":
            return DONE
        if mode == "facts":
            return Reply(calls=[Call("checkpoint",dict(facts={"paper":"not visible"},step_id="pdf"))])
        if mode == "swap":
            calls = [Call("type",dict(text="external"))]
        if mode == "extra":
            calls.append(Call("key",dict(keys=["Return"])))
        return Reply(calls=calls)

    agent=[]
    async def script(show,gw,agents):
        await show(screen())
        while not agents:
            await asyncio.sleep(0)
        agent.append(agents[0])
        await gw.send(type="user_text",text="do task",ts_us=1)
        if mode=="stale":
            await release.wait()
            await show(screen(cue="green"))
        assert (await gw.recv("escalate"))["reason"]=="check focus"
        await gw.recv("turn_done")
        assert len(seen)==2
        if mode == "facts":
            assert "unexpected_checkpoint" in seen[-1] and "not visible" in seen[-1]
        assert agents[0]._paused.actions == 0 and not agents[0]._paused.inspected

    play(brain,script,make_guide=staticmethod(lambda: Guide(ask,directing=True)))


def test_bad_decisions_and_user_stop_never_fall_back_to_free_execution():
    async def ask(images, prompt):
        return '{"decision":"keep"}'

    brain = Script(DONE)

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="save report", ts_us=1)
        assert "No valid director" in (await gw.recv("escalate"))["reason"]
        await gw.recv("turn_done")
        assert not brain.prompts and not agents[0]._paused.actions

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


def test_user_interrupt_discards_the_remaining_assignment():
    started = asyncio.Event()

    async def ask(images, prompt):
        if "independent goal" in prompt:
            return json.dumps(dict(decision="blocked", reason="new task"))
        return json.dumps(assignment(ops=[CLICK, TYPE], deliverables=OUTPUTS))

    async def brain(images, prompt):
        started.set()
        await asyncio.sleep(10)
        return Reply(calls=[Call("left_click", dict(coordinate=[0,0]))])

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="save report", ts_us=1)
        await started.wait()
        await gw.send(type="interrupt", interrupt_id=1, reason="new_user_text", ts_us=2)
        await gw.send(type="user_text", text="/new independent goal", ts_us=3)
        assert (await gw.recv("escalate"))["reason"] == "new task"
        await gw.recv("turn_done")
        assert not agents[0]._paused.actions and not agents[0]._paused.deliverables

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


def test_failed_gateway_action_discards_subsequent_operations():
    async def ask(images, prompt):
        if "Operation failed" in prompt:
            return json.dumps(dict(decision="blocked", reason="unable to save"))
        return json.dumps(assignment(ops=[CLICK, TYPE], deliverables=OUTPUTS))

    brain = Script(Reply(calls=[Call("left_click", {"coordinate":[200,300]})]))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="save report", ts_us=1)
        a = await gw.recv("action")
        await gw.send(type="action_result", action_id=a["action_id"], status="failed", ts_us=2)
        assert (await gw.recv("escalate"))["reason"] == "unable to save"
        await gw.recv("turn_done")
        assert len(brain.prompts) == 1

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


def test_long_discovery_can_use_more_than_twelve_assignments():
    async def ask(images, prompt):
        if len(brain.prompts) == 13:
            return json.dumps(dict(decision="blocked", reason="discovery reached 13"))
        return json.dumps(assignment(ops=[CLICK], deliverables=OUTPUTS, facts={"page": str(len(brain.prompts))}))

    brain = Script(*(Reply(calls=[Call("left_click", {"coordinate":[i*60+10,50]})]) for i in range(13)))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="read report", ts_us=1)
        for i in range(13):
            await gw.done(await gw.recv("action"))
            await show(screen(cue="red" if i%2 else "green"))
        assert (await gw.recv("escalate"))["reason"] == "discovery reached 13"

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


def test_new_grounding_discards_coordinates_and_remainder():
    started = asyncio.Event()

    async def ask(images, prompt):
        if "Assigned inputs sent" in prompt:
            return json.dumps(dict(decision="blocked", reason="inspect"))
        return json.dumps(assignment(ops=[CLICK, TYPE], deliverables=OUTPUTS))

    async def brain(images, prompt):
        if not started.is_set():
            started.set()
            await asyncio.sleep(.06)
            return Reply(calls=[Call("left_click", {"coordinate":[100,200]})])
        assert "Locate the target anew" in prompt
        return Reply(calls=[Call("left_click", {"coordinate":[500,500]})])

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="read report", ts_us=1)
        await started.wait()
        await show(screen(cue="green"))
        a = await gw.recv("action")
        assert a["action"]["at"] == {"x":640, "y":360} and a["frame_seq"]==gw.seq
        await gw.done(a)
        await show(screen())
        assert (await gw.recv("escalate"))["reason"] == "inspect"
        assert agents[0]._paused.actions == 1

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


SCROLL = dict(action="scroll", direction="down", amount=2, target="report pane")
FOCUS = dict(action="left_click", target="export name field")
POINT = dict(coordinate=[400, 300])


@pytest.mark.parametrize("navigation", [
    None, {}, [KEY], [TYPE], [dict(CLICK, action="left_click_drag")],
    [dict(CLICK, then=TYPE)], [dict(SCROLL, amount=40)], [FOCUS] * 7,
])
def test_navigation_cannot_authorize_general_inputs(navigation):
    d = Director(TaskState())
    with pytest.raises(ValueError):
        d.decide(assignment(navigation=navigation, deliverables=OUTPUTS))
    assert not d.active and not d.state.deliverables


def test_navigation_and_ordered_action_must_be_distinguishable():
    d = Director(TaskState())
    with pytest.raises(ValueError):
        d.decide(assignment(ops=[CLICK], navigation=[FOCUS], deliverables=OUTPUTS))
    assert not d.active


def test_repeated_navigation_is_bounded_and_does_not_unlock_inputs():
    d = Director(TaskState())
    d.decide(assignment(ops=[KEY, TYPE], navigation=[SCROLL], deliverables=OUTPUTS))
    for bad in (Call("type", {"text": "@prepared"}), Call("key", {"keys": ["Return"]}),
                Call("scroll", dict(POINT, direction="up", amount=2)), Call("left_click", POINT)):
        with pytest.raises(ValueError):
            d.bind(Reply(calls=[bad]))
    for _ in range(12):
        op, call = d.bind(Reply(calls=[Call("scroll", dict(POINT, direction="down", amount=2))]))
        assert call.action == "scroll" and len(d.operations) == 2
        d.sent(op, "sent")
    assert not d.active and not d.state.inspected
    assert "limit" in d.feedback
    with pytest.raises(ValueError):
        d.bind(Reply(calls=[Call("key", {"keys": KEY["keys"]})]))


def test_screen_retry_narrows_subtask_to_one_action():
    d = Director(TaskState())
    d.decide(assignment(ops=[TYPE, KEY], navigation=[FOCUS, SCROLL], deliverables=OUTPUTS))
    op, _ = d.bind(Reply(calls=[Call("left_click", POINT)]))
    d.retry(op)
    with pytest.raises(ValueError):
        d.bind(Reply(calls=[Call("type", {"text": "@prepared"})]))
    op, _ = d.bind(Reply(calls=[Call("left_click", POINT)]))
    d.sent(op, "sent")
    assert not d.active and not d.regrounding


@pytest.mark.parametrize("status", ["branch", "error", "complete"])
def test_worker_navigates_between_inputs_and_returns_without_self_certifying(status):
    seen = []

    async def ask(images, prompt):
        seen.append(prompt)
        if len(seen) == 1:
            return json.dumps(assignment(ops=[TYPE, KEY], navigation=[FOCUS, SCROLL], deliverables=OUTPUTS))
        assert "worker observation" in prompt and "visible result" in prompt
        return json.dumps(dict(decision="blocked", reason="verify independently"))

    brain = Script(Reply(calls=[Call("left_click", POINT)]),
                   Reply(calls=[Call("type", {"text": "@prepared"})]),
                   Reply(calls=[Call("scroll", dict(POINT, direction="down", amount=2))]),
                   Reply(calls=[Call("checkpoint", dict(facts={"status": status, "view": "visible result"}))]))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="original goal", ts_us=1)
        for kind, color in zip(("click", "type_text", "scroll"), ("red", "blue", "green")):
            action = await gw.recv("action")
            assert len(seen) == 1 and action["action"]["type"] == kind
            if kind == "type_text":
                assert action["action"]["text"] == TYPE["text"]
            await gw.done(action)
            await show(screen(cue=color))
        assert (await gw.recv("escalate"))["reason"] == "verify independently"
        await gw.recv("turn_done")
        assert len(seen) == 2 and len(brain.prompts) == 4
        assert all("save dialog visible" in s and "original goal" not in s and TYPE["text"] not in s
                   for s in brain.prompts)
        assert "type on name field" in brain.prompts[-1]
        assert not agents[0]._paused.inspected and not agents[0]._paused.receipts

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


def test_navigation_without_ordered_inputs_hands_back_on_wrong_key():
    d = Director(TaskState())
    d.decide(assignment(ops=[], navigation=[FOCUS], deliverables=OUTPUTS))
    assert d.active
    with pytest.raises(ValueError):
        d.bind(Reply(calls=[Call("key", {"keys": ["Return"]})]))
    d.report("unavailable")
    assert not d.active


def test_navigation_matches_integer_scroll_and_avoids_claiming_ambiguous_clicks():
    d = Director(TaskState())
    d.decide(assignment(ops=[], navigation=[FOCUS, dict(FOCUS, target="preview pane"),
                                            dict(SCROLL, amount=1)], deliverables=OUTPUTS))
    with pytest.raises(ValueError):
        d.bind(Reply(calls=[Call("scroll", dict(POINT, direction="down", amount=True))]))
    op, _ = d.bind(Reply(calls=[Call("left_click", POINT)]))
    d.sent(op, "sent")
    assert "navigation control" in d.done[0] and FOCUS["target"] not in d.done[0]


def test_expected_window_transition_uses_settled_frame_without_new_assignment():
    seen, inputs = [], []
    ready = screen(cue="green")

    async def ask(images, prompt):
        seen.append(prompt)
        if len(seen) == 1:
            return json.dumps(assignment(ops=[KEY, TYPE], navigation=[], deliverables=OUTPUTS))
        return json.dumps(dict(decision="blocked", reason="inspect result"))

    async def brain(images, prompt):
        inputs.append(images[0][1])
        if len(inputs) == 1:
            assert TYPE["target"] in prompt and TYPE["text"] not in prompt
            return Reply(calls=[Call("key", {"keys": KEY["keys"]})])
        return Reply(calls=[Call("type", {"text": "@prepared"})])

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="export report", ts_us=1)
        action = await gw.recv("action")
        await gw.done(action)
        await show(screen(cue="red"))
        await asyncio.sleep(.05)
        await show(ready)
        await asyncio.sleep(.04)
        await show(ready)
        a = await gw.recv("action")
        assert len(seen) == 1 and inputs[-1] == ready
        assert a["action"]["text"] == TYPE["text"] and a["frame_seq"] == gw.seq
        await gw.done(a)
        await show(screen(cue="blue"))
        await gw.recv("turn_done")

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


@pytest.mark.parametrize("visible", ["complete", "partial", "unfocused", "changed"])
def test_timeout_observes_new_frame_without_replaying_or_submitting(visible):
    text = "example prepared payload"
    readback = asyncio.Event()
    prompts = []
    new = screen(cue="blue")

    async def ask(images, prompt):
        assert text not in prompt
        prompts.append(prompt)
        if len(prompts) == 1:
            return json.dumps(assignment(ops=[dict(TYPE, text=text + "\n")], deliverables=OUTPUTS))
        if "Input outcome check" in prompt:
            assert images == [new]
            readback.set()
            if visible == "changed":
                await asyncio.sleep(.1)
            return json.dumps(dict(complete=True, focused=visible != "unfocused",
                                   value=text[:4] if visible == "partial" else text))
        assert visible == "complete" and "Input visible after timeout" in prompt
        if len(prompts) == 3:
            return json.dumps(assignment(ops=[dict(TYPE, text=text)]))
        assert "already seen" in prompt
        return json.dumps(dict(decision="blocked", reason="needs inspection"))

    brain = Script(Reply(calls=[Call("type", {"text": "@prepared"})]))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="export", ts_us=1)
        action = await gw.recv("action")
        assert action["action"]["text"] == text
        await gw.send(type="action_result", action_id=action["action_id"], status="failed",
                      error="ReadTimeout", ts_us=2)
        await asyncio.sleep(.05)
        await show(new)
        await asyncio.sleep(.05)
        await show(new)
        await asyncio.wait_for(readback.wait(), 2)
        if visible == "changed":
            await show(screen(cue="red"))
        reason = (await gw.recv("escalate"))["reason"]
        assert ("needs inspection" if visible == "complete" else "Input uncertain") in reason
        await gw.recv("turn_done")
        assert len(brain.prompts) == 1 and agents[0]._paused.actions == 1

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


def test_one_loading_wait_does_not_return_authority_or_send_desktop_input():
    seen = []

    async def ask(images, prompt):
        seen.append(prompt)
        if len(seen) == 1:
            return json.dumps(assignment(ops=[KEY], navigation=[], deliverables=OUTPUTS))
        return json.dumps(dict(decision="blocked", reason="inspect"))

    brain = Script(Reply(calls=[Call("wait", {"time": 500})]), Reply(calls=[Call("key", {"keys": KEY["keys"]})]))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="user_text", text="export", ts_us=1)
        while not brain.prompts:
            await asyncio.sleep(.01)
        await show(screen(cue="blue"))
        action = await gw.recv("action")
        assert action["action"]["type"] == "key" and len(seen) == 1
        await gw.done(action)
        await show(screen(cue="green"))
        await gw.recv("turn_done")

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


def test_collection_scroll_compares_pages_in_same_guide_request():
    pages = [screen(cue="blue"), screen(cue="green")]
    seen = []

    async def ask(images, prompt):
        seen.append(images)
        if len(seen) == 1:
            return json.dumps(assignment("reports", [SCROLL], deliverables={"reports": "selected"},
                                         collections=["reports"]))
        assert "Only the LAST" in prompt
        return json.dumps(dict(decision="blocked", reason="inspect"))

    brain = Script(Reply(calls=[Call("scroll", dict(POINT, direction="down", amount=2))]))

    async def script(show, gw, agents):
        await show(pages[0])
        await gw.send(type="user_text", text="inspect", ts_us=1)
        await gw.done(await gw.recv("action"))
        await show(pages[1])
        await gw.recv("turn_done")
        assert seen == [[pages[0]], pages]

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))
