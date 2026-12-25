"""Long unattended work: exploring is not looping, silence is not a wrong answer, and files need no new picture."""

import asyncio
import json

import pytest

import vllm_sensevoice as bridge
from kotodama_model.director import Director
from kotodama_model.feedback import REFUSALS
from kotodama_model.guide import DIRECT_S, TIMEOUT_S, Guide, text_model
from kotodama_model.native import PAST_CHARS, functions
from kotodama_model.task import REVIEW_AFTER, TaskState
from test_bridge_memory import Script, play, screen
from test_native import call, chat

BUDGET = REVIEW_AFTER * 2
RECEIPT = dict(target="out.txt", check="opened", matches=True, content="total 42")


def directing(ask, **options):
    return dict(make_guide=staticmethod(lambda: Guide(ask, directing=True, **options)), max_steps=0)


async def begin(show, gw, tools=("read", "bash")):
    """One picture for the whole task: the desktop never changes."""
    await show(screen())
    await gw.send(type="workspace_tools", tools=list(tools))
    await gw.send(type="user_text", text="write the report", ts_us=1)


async def answer(gw, result):
    req = await gw.recv("workspace_call")
    await gw.send(type="workspace_result", req_id=req["req_id"], result=result)
    return req


def test_long_exploration_reaches_delivery_with_one_reminder_per_stage():
    bodies = []
    explore = BUDGET + 6

    async def post(url, headers, body):
        bodies.append(body)
        n = len(bodies)
        if n == 1:
            return 200, chat(call("d", "declare_outputs", outputs=[dict(id="report", target="out.txt")]))
        if n <= explore + 1:
            return 200, chat(call("same", "bash", command=f"show sheet {n}"))
        return 200, chat(call("b", "report_blocked", reason="explored enough"))

    async def script(show, gw, agents):
        await begin(show, gw)
        for i in range(explore):
            await answer(gw, dict(exit_code=0, stdout=f"rows of part {i}"))
        assert (await gw.recv("escalate"))["reason"] == "explored enough"
        await gw.recv("turn_done")

    play(Script(), script, **directing(text_model("http://test", "big", post=post, api="chat")))
    reminded = [i for i, b in enumerate(bodies) if "Reminder:" in str(b)]
    assert len(reminded) == explore // REVIEW_AFTER
    last = [m for m in bodies[-1]["messages"] if m["role"] == "tool"]
    assert "rows of part 0" in str(last) and "rows of part 29" in str(last)
    assert len({m["tool_call_id"] for m in last}) == len(last)


@pytest.mark.parametrize("result", [dict(exit_code=0, stdout="same"), dict(exit_code=1, stdout="", stderr="no module")])
def test_repeated_commands_or_errors_are_stopped(result):
    asked = []

    async def post(url, headers, body):
        asked.append(body)
        if len(asked) == 1:
            return 200, chat(call("d", "declare_outputs", outputs=[dict(id="report", target="out.txt")]))
        # The same command, or a different one that fails in the same way.
        command = "again" if not result["exit_code"] else f"try {len(asked)}"
        return 200, chat(call("a", "bash", command=command))

    async def script(show, gw, agents):
        await begin(show, gw)
        while True:
            m = json.loads(await gw.ws.recv())
            if m["type"] == "workspace_call":
                await gw.send(type="workspace_result", req_id=m["req_id"], result=result)
            elif m["type"] == "escalate":
                break
        assert "kept repeating" in m["reason"]
        await gw.recv("turn_done")

    play(Script(), script, **directing(text_model("http://test", "big", post=post, api="chat")))
    assert BUDGET <= len(asked) <= BUDGET + 4


def test_novelty():
    d = Director(TaskState())
    assert d.novel(["bash", "test"], "1 failed")
    assert not d.novel(["bash", "test"], "2 failed")  # twice in a row
    assert d.novel(["edit", "a"], "ok")
    assert d.novel(["bash", "test"], "passed")  # after a change it is a new question
    assert d.novel(["bash", "x"], "boom", failed=True)
    assert not d.novel(["bash", "y"], "boom", failed=True)


def test_silent_guide_is_asked_again_without_using_up_the_task(monkeypatch):
    monkeypatch.setattr(bridge, "RETRY_S", 0.001)
    prompts = []

    async def ask(images, prompt):
        prompts.append(prompt)
        n = len(prompts)
        if n in (1, 2, 3):
            await asyncio.sleep(10)
        if n == 4:
            assert "no answer in time" in prompt
            return json.dumps(dict(decision="assign", tool=dict(name="read", args=dict(path="in"))))
        return json.dumps(dict(decision="blocked", reason="done here"))

    async def script(show, gw, agents):
        await begin(show, gw)
        await gw.recv("workspace_call")
        director = agents[0].guide.director
        assert director.failures == director.outages == 0 and agents[0].state.idle <= 1
        await gw.send(type="interrupt", interrupt_id=1, reason="stop", ts_us=2)

    play(Script(), script, **directing(ask, timeout_s=0.05))


@pytest.mark.parametrize("silent", ["decision", "review"])
def test_dead_guide_ends_the_task_even_if_only_the_review_is_silent(monkeypatch, silent):
    monkeypatch.setattr(bridge, "RETRY_S", 0.001)
    asked = []

    async def ask(images, prompt):
        final = "independently review" in prompt
        asked.append(final)
        if silent == "decision" or final:
            await asyncio.sleep(10)
        if len(asked) == 1:
            return json.dumps(dict(decision="assign", item="report", objective="read", until="read",
                                   deliverables={"report": "out.txt"}, tool=dict(name="read", args=dict(path="out.txt"))))
        return json.dumps(dict(decision="review", receipts={"report": RECEIPT}))

    async def script(show, gw, agents):
        await begin(show, gw)
        if silent == "review":
            await answer(gw, {"text": "total 42"})
        assert "gave no answer" in (await gw.recv("escalate"))["reason"]
        await gw.recv("turn_done")

    play(Script(), script, **directing(ask, timeout_s=0.05))
    # An interrupted review is repeated as such, without another decision.
    assert asked == ([False] * 5 if silent == "decision" else [False, False] + [True] * 5)


def test_unattended_run_goes_on_with_a_default_and_reports_it():
    prompts = []

    async def ask(images, prompt):
        prompts.append(prompt)
        n = len(prompts)
        assert "Unattended run" in prompt
        if n == 1:
            return json.dumps(dict(decision="blocked", reason="Which start date?"))
        if n == 2:
            assert "Which start date?" in prompt
            return json.dumps(dict(decision="assign", item="report", objective="write", until="saved",
                                   deliverables={"report": "out.txt"}, assumptions=["start date: 1 January"],
                                   tool=dict(name="bash", args=dict(command="make"))))
        if n == 3:
            assert "before the last write or command" in prompt
            return json.dumps(dict(decision="review", receipts={"report": RECEIPT}))
        assert "start date: 1 January" in prompt
        return json.dumps(dict(decision="complete", reason="verified", receipts={"report": RECEIPT}))

    async def script(show, gw, agents):
        await begin(show, gw)
        await answer(gw, dict(exit_code=0, stdout="total 42"))
        said = (await gw.recv("text"))["text"]
        assert said.startswith("verified") and "start date: 1 January" in said and "Which start date?" in said
        await gw.recv("turn_done")

    play(Script(), script, **directing(ask, autonomous=True))


def test_unattended_run_still_stops_when_it_insists():
    d = Director(TaskState())
    blocked = dict(decision="blocked", reason="would delete the production data")
    d.autonomous = True
    with pytest.raises(ValueError):
        d.decide(dict(blocked))
    assert not d.state.stop
    assert d.decide(dict(blocked)) == "blocked" and d.state.stop == blocked["reason"]

    d = Director(TaskState())
    assert d.decide(dict(blocked)) == "blocked"


def test_assumptions_are_offered_only_to_unattended_runs():
    d = Director(TaskState())
    d.tools = {"read"}
    assert "assumptions" not in functions(d)["declare_outputs"]["parameters"]["properties"]
    d.autonomous = True
    made = call("a", "declare_outputs", outputs=[dict(id="r", target="out")], assumptions=["format: CSV"])
    assert d.decide(d.exchange.decision([made], functions(d), d)) == "declare"
    assert d.state.assumptions == ["format: CSV"] == d.state.resumed().assumptions


def test_past_exchanges_are_bounded_and_whole():
    d = Director(TaskState())
    d.tools = {"read"}
    for i in range(8):
        d.exchange.decision([call("0", "read", path=f"f{i}")], functions(d), d)
        d.exchange.record([], str(i) * 15000)
        history = d.exchange.history("responses", "", str)
    assert len(json.dumps(history)) <= PAST_CHARS
    made = [m["call_id"] for m in history if m["type"] == "function_call"]
    assert made == [m["call_id"] for m in history if m["type"] == "function_call_output"]
    assert len(set(made)) == len(made) == 3 and "77777" in history[-1]["output"]


def test_only_direction_waits_long():
    async def ask(images, prompt):
        return ""

    assert Guide(ask)._timeout_s == Guide(ask, planning=True)._timeout_s == TIMEOUT_S == 45
    assert Guide(ask, directing=True)._timeout_s == DIRECT_S == 240
    assert Guide(ask, timeout_s=300, directing=True)._timeout_s == 300


def acting(result, then):
    """One edit that ends in ``result``; what the guide is told next goes to ``then``."""
    seen = []
    edit = dict(name="edit", args=dict(path="out.txt", old="a", new="b"))

    async def ask(images, prompt):
        seen.append(prompt)
        if len(seen) == 1:
            return json.dumps(dict(decision="assign", item="report", objective="fix", until="saved",
                                   deliverables={"report": "out.txt"}, tool=edit))
        return json.dumps(then(len(seen), prompt, edit))

    return seen, directing(ask)


@pytest.mark.parametrize("error", ["old text must match exactly once", "Permission denied (os error 13)"])
def test_failed_edit_is_corrected_instead_of_ending_the_task(error):
    def then(n, prompt, edit):
        if n == 2:
            assert error in prompt and "client_error" in prompt
            return dict(decision="assign", item="report", objective="fix", until="saved",
                        tool=dict(edit, args=dict(edit["args"], old="aa")))
        return dict(decision="blocked", reason="end")

    seen, options = acting(error, then)

    async def script(show, gw, agents):
        await begin(show, gw, ("read", "edit"))
        await answer(gw, {"error": error})
        assert (await answer(gw, {"verified": True}))["args"]["old"] == "aa"
        assert (await answer(gw, {"text": "b"}))["name"] == "read"
        assert (await gw.recv("escalate"))["reason"] == "end"
        await gw.recv("turn_done")

    play(Script(), script, **options)
    assert len(seen) == 3


def test_unclear_write_must_be_inspected_first():
    def then(n, prompt, edit):
        again = dict(decision="assign", item="report", objective="fix", until="saved", tool=edit)
        if n == 2:
            return again
        if n == 3:
            assert "timeout_inspection" in prompt
            return dict(again, tool=dict(name="read", args=dict(path="out.txt")))
        return again if n == 4 else dict(decision="blocked", reason="end")

    seen, options = acting("workspace task failed", then)

    async def script(show, gw, agents):
        await begin(show, gw, ("read", "edit"))
        names = [(await answer(gw, r))["name"] for r in (
            {"error": "workspace task failed"}, {"text": "a"}, {"verified": True}, {"text": "b"})]
        assert names == ["edit", "read", "edit", "read"]
        await gw.recv("escalate")
        await gw.recv("turn_done")

    play(Script(), script, **options)


@pytest.mark.parametrize("error", [*REFUSALS, "declined by the user"])
def test_refusal_still_ends_the_task_at_once(error):
    seen, options = acting(error, None)

    async def script(show, gw, agents):
        await begin(show, gw, ("read", "edit"))
        await answer(gw, {"error": error})
        assert "declined" in (await gw.recv("escalate"))["reason"]
        await gw.recv("turn_done")

    play(Script(), script, **options)
    assert len(seen) == 1


def test_guide_token_limit_reaches_the_server():
    bodies = []

    async def post(url, headers, body):
        bodies.append(body)
        return 200, chat(call("a", "read", path="x"))

    ask = text_model("http://test", "big", post=post, api="chat", max_tokens=16000)
    asyncio.run(ask.workspace_model.guide_turn([b""], "go", [dict(name="read")]))
    assert bodies[0]["max_tokens"] == 16000
