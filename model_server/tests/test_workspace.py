import asyncio
import json

import pytest

from kotodama_model.director import Director
from kotodama_model.guide import Guide
from kotodama_model.task import TaskState
from kotodama_model.workspace import TOOLS
from test_bridge_memory import Script, play, screen


def request(name="read", **more):
    return dict(decision="assign", item="doc", deliverables={"doc": "report.txt"},
                objective="check report", until="total visible",
                tool={"name": name, "args": {"path": "report.txt"}}, **more)


@pytest.mark.parametrize("name", list(TOOLS))
def test_off_by_default_and_no_mixed_authority(name):
    d = Director(TaskState())
    with pytest.raises(ValueError):
        d.decide(request(name))
    d.tools = {name}
    with pytest.raises(ValueError):
        d.decide(request(name, operations=[dict(action="key", target="window", keys=["Return"])]))
    assert not d.state.inventory_fixed
    assert d.decide(request(name)) == "assign"
    assert d.tool == (name, {"path": "report.txt"})
    assert not d.active


def test_tool_result_only_reaches_guide_and_requires_review():
    prompts = []
    brain = Script()
    proof = dict(doc=dict(target="report.txt", check="inspected", matches=True, content="Q3 total 250"))

    async def ask(images, prompt):
        prompts.append(prompt)
        if len(prompts) == 1:
            assert "read: path" in prompt and "bash: command" not in prompt
            return json.dumps(request())
        assert "Q3 total 250" in prompt
        if len(prompts) == 2:
            return json.dumps(dict(decision="review", receipts=proof))
        assert "independently review" in prompt
        return json.dumps(dict(decision="complete", reason="verified", receipts=proof))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="workspace_tools", tools=["read", "mystery"])
        await gw.send(type="user_text", text="check report", ts_us=1)
        req = await gw.recv("workspace_call")
        assert req["name"] == "read" and req["after_interrupt"] == 0
        await gw.send(type="workspace_result", req_id="wrong", result={"text": "wrong"})
        await gw.send(type="workspace_result", req_id=req["req_id"], result={"text": "Q3 total 250"})
        assert (await gw.recv("text"))["text"] == "verified"
        await gw.recv("turn_done")
        assert len(prompts) == 3 and not brain.prompts

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


def test_workspace_interrupt_drops_late_results():
    async def ask(images, prompt):
        assert "sensitive late value" not in prompt
        if "next task" in prompt:
            return json.dumps(dict(decision="blocked", reason="new task"))
        return json.dumps(request())

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="workspace_tools", tools=["read"])
        await gw.send(type="user_text", text="read", ts_us=1)
        req = await gw.recv("workspace_call")
        await gw.send(type="interrupt", interrupt_id=1, reason="new_user_text", ts_us=2)
        await gw.send(type="workspace_result", req_id=req["req_id"], result={"text": "sensitive late value"})
        await gw.send(type="user_text", text="/new next task", ts_us=3)
        assert (await gw.recv("escalate"))["reason"] == "new task"
        await gw.recv("turn_done")
        await asyncio.sleep(0)
        assert not agents[0]._workspace_waiters

    play(Script(), script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


def test_write_acknowledgement_cannot_certify_output():
    d = Director(TaskState())
    d.tools = {"write", "read"}
    assert d.decide(request("write")) == "assign"
    d.tool_result = '{"verified":true,"bytes":12}'
    d.report("Workspace write returned an observation.")
    proof = dict(doc=dict(target="report.txt", check="inspected", matches=True, content="Q3 total 250"))
    with pytest.raises(ValueError, match="inspect actual content"):
        d.decide(dict(decision="review", receipts=proof))
    assert not d.state.inspected and not d.ready
    assert d.decide(request("read")) == "assign"


def test_tools_first_requires_explicit_gui_exception_and_returns_to_tools():
    d = Director(TaskState())
    d.tools = {"read"}
    data = request(operations=[dict(action="left_click", target="layout preview")])
    del data["tool"]
    for gui in (None, {}, dict(reason="convenience", detail="easier"), dict(reason="visual_only")):
        with pytest.raises(ValueError):
            d.decide(dict(data, gui=gui))
    assert not d.active and not d.state.inventory_fixed
    gui = dict(reason="visual_only", detail="inspect the rendered page")
    with pytest.raises(ValueError):
        d.decide(request(gui=gui))
    assert d.decide(dict(data, gui=gui)) == "assign"
    d.sent(d.operations[0], "done")
    assert not d.active
    with pytest.raises(ValueError):
        d.decide(data)
    assert d.decide(request()) == "assign"
    assert not d.active


def test_shell_timeout_requires_inspection_and_prevents_replay():
    d = Director(TaskState())
    d.tools = {"bash", "ls"}
    data = request("bash")
    data["tool"]["args"] = {"command": "long operation"}
    d.decide(data)
    d.observe_tool("bash", {"error": "command timed out"}, "timeout")
    short = dict(data, tool=dict(name="bash", args={"command": "short operation"}))
    with pytest.raises(ValueError, match="inspect actual effects"):
        d.decide(short)
    d.decide(request("ls"))
    d.observe_tool("ls", {"error": "missing path"}, "error")
    with pytest.raises(ValueError, match="inspect actual effects"):
        d.decide(short)
    d.decide(request("ls"))
    d.observe_tool("ls", {"entries": ["report.txt"]}, "list")
    assert d.needs_inspection
    with pytest.raises(ValueError, match="replay"):
        d.decide(data)
    assert d.decide(short) == "assign"


def test_batch_requires_current_distinct_readbacks_and_independent_review():
    d = Director(TaskState())
    d.tools = {"bash"}
    data = request("bash")
    data["tool"]["args"] = {"command": "compare files"}
    data["deliverables"]["other"] = "second.txt"
    proof = {k: dict(target=t, matches=True, check="compared", content="source equals destination",
                     quote=f"{t} | matched bytes") for k, t in data["deliverables"].items()}
    evidence = dict(exit_code=0, stdout="\n".join(r["quote"] for r in proof.values()))
    for result in (dict(evidence, truncated=True), dict(evidence, exit_code=1),
                   dict(evidence, stdout="report.txt | matched bytes")):
        d.decide(data)
        d.observe_tool("bash", result, "earlier")
        with pytest.raises(ValueError):
            d.decide(dict(decision="review", receipts=proof))
        assert not d.state.inspected
    d.decide(data)
    d.observe_tool("bash", evidence, "latest")
    wrong = dict(proof, other=dict(proof["other"], quote=proof["doc"]["quote"]))
    with pytest.raises(ValueError):
        d.decide(dict(decision="review", receipts=wrong))
    assert d.decide(dict(decision="review", receipts=proof)) == "review"
    assert not d.state.receipts and d.tool_history == ["earlier"] * 3
    assert d.review(dict(decision="complete", reason="both verified", receipts=proof))


@pytest.mark.parametrize("declined", [False, True])
def test_direct_write_reads_exact_target_before_next_decision(declined):
    brain, prompts = Script(), []
    proof = dict(doc=dict(target="report.txt", check="opened", matches=True, content="sum 250"))

    async def ask(images, prompt):
        prompts.append(prompt)
        if len(prompts) == 1:
            assert "Use workspace tools first" in prompt
            data = request("write")
            data["tool"]["args"]["content"] = "sum 250"
            return json.dumps(data)
        assert "sum 250" in prompt
        if len(prompts) == 2:
            return json.dumps(dict(decision="review", receipts=proof))
        return json.dumps(dict(decision="complete", reason="verified", receipts=proof))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="workspace_tools", tools=["write", "read"])
        await gw.send(type="user_text", text="save total", ts_us=1)
        req = await gw.recv("workspace_call")
        assert req["name"] == "write"
        result = {"error": "local approval declined or expired"} if declined else {"verified": True}
        await gw.send(type="workspace_result", req_id=req["req_id"], result=result)
        if declined:
            await gw.recv("escalate")
            assert len(prompts) == 1
        else:
            read = await gw.recv("workspace_call")
            assert read["name"] == "read" and read["args"] == {"path": "report.txt"} and len(prompts) == 1
            await show(screen())
            await gw.send(type="workspace_result", req_id=read["req_id"], result={"text": "sum 250"})
            assert (await gw.recv("text"))["text"] == "verified"
        await gw.recv("turn_done")
        assert not brain.prompts

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


def test_tool_gui_tool_handoff_keeps_source_with_guide():
    from kotodama_model.computer_use import Call, Reply

    brain = Script(Reply(calls=[Call("left_click", {"coordinate": [500, 300]})]))
    gui = request(gui={"reason": "visual_only", "detail": "check the print preview layout"},
                  operations=[{"action": "left_click", "target": "print preview"}])
    del gui["tool"]
    proof = dict(doc=dict(target="report.txt", check="opened", matches=True, content="verified 250"))
    decisions = iter([request(), gui, request(), dict(decision="review", receipts=proof),
                      dict(decision="complete", reason="all verified", receipts=proof)])

    async def ask(images, prompt):
        if brain.prompts:
            assert "private source row" in prompt and "Earlier workspace excerpts" in prompt
        return json.dumps(next(decisions))

    async def script(show, gw, agents):
        await show(screen(cue="red"))
        await gw.send(type="workspace_tools", tools=["read"])
        await gw.send(type="user_text", text="review layout and saved value", ts_us=1)
        first = await gw.recv("workspace_call")
        await gw.send(type="workspace_result", req_id=first["req_id"], result={"text": "private source row"})
        action = await gw.recv("action")
        assert action["action"]["type"] == "click"
        await gw.done(action)
        await show(screen(cue="blue"))
        second = await gw.recv("workspace_call")
        assert second["name"] == "read" and second["req_id"] != first["req_id"]
        await gw.send(type="workspace_result", req_id=second["req_id"], result={"text": "verified 250"})
        assert (await gw.recv("text"))["text"] == "all verified"
        await gw.recv("turn_done")
        assert len(brain.prompts) == 1 and "private source row" not in brain.prompts[0]

    play(brain, script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


def test_both_workspace_prompts_share_the_pace_and_leave_the_desktop_one_alone():
    from kotodama_model.director import direction
    from kotodama_model.native import INSTRUCTION
    from kotodama_model.workspace import PACE

    for prompt in (INSTRUCTION, direction({"read"}), direction({"read", "bash"})):
        assert prompt.count(PACE) == 1
    assert PACE not in direction(set())  # there the visual worker does everything already
