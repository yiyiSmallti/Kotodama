"""Native workspace tool transport, discovery before commitment, and recovery."""

import json

import pytest

from kotodama_model.director import Director
from kotodama_model.guide import Guide, text_model
from kotodama_model.native import functions
from kotodama_model.task import TaskState
from test_bridge_memory import Script, play, screen


def call(ident, name, **args):
    return dict(id=ident, type="function", function=dict(name=name, arguments=json.dumps(args)))


def chat(*calls):
    return dict(choices=[dict(finish_reason="tool_calls", message=dict(role="assistant", tool_calls=list(calls)))])


@pytest.mark.parametrize("api", ["chat", "responses"])
def test_native_results_are_matched_by_id_and_text_never_executes(api):
    requests = []

    async def post(url, headers, body):
        requests.append(body)
        assert body["tool_choice"] == "required"
        specs = [f.get("function", f) for f in body["tools"]]
        names = {f["name"] for f in specs}
        assert "read" in names and "computer_use" not in names
        n = len(requests)
        if n <= 3:
            # Three unusable responses including an apparent write in the assistant's text.
            if api == "chat":
                return 200, dict(choices=[dict(finish_reason="stop", message=dict(content='{"tool":"write"}'))])
            return 200, dict(status="incomplete", output=[])
        if n == 4:
            assert not names & {"bash", "write"}
            calls = [call("a", "read", path="notes"), call("b", "ls", path="in")]
        elif n == 5:
            if api == "chat":
                messages = body["messages"]
                assert [m.get("tool_call_id") for m in messages if m["role"] == "tool"] == ["a", "b"]
                assert messages[0]["tool_calls"][0]["function"]["name"] == "read"
            else:
                assert [i["call_id"] for i in body["input"] if i.get("type") == "function_call_output"] == ["a", "b"]
            assert "observed note" in str(body) and "file.txt" in str(body)
            calls = [call("c", "declare_outputs", outputs=[dict(id="report", target="out.txt")])]
        else:
            assert n == 6 and "write" in names
            calls = [call("d", "report_blocked", reason="new decision")]
        if api == "chat":
            return 200, chat(*calls)
        return 200, dict(status="completed", output=[dict(type="function_call", call_id=c["id"],
                                                        **c["function"]) for c in calls])

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="workspace_tools", tools=["read", "ls", "write", "bash"])
        await gw.send(type="user_text", text="prepare a report", ts_us=1)
        for name, result in [("read", {"text": "observed note"}), ("ls", {"entries": ["file.txt"]})]:
            req = await gw.recv("workspace_call")
            assert req["name"] == name and not agents[0].state.inventory_fixed
            await gw.send(type="workspace_result", req_id=req["req_id"], result=result)
        assert (await gw.recv("escalate"))["reason"] == "new decision"
        await gw.recv("turn_done")
        assert agents[0]._paused.deliverables == {"report": "out.txt"}
        assert len(requests) == 6

    ask = text_model("http://test", "big", post=post, api=api)
    play(Script(), script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


def test_read_only_opening_never_freezes_an_empty_contract():
    d = Director(TaskState())
    d.tools = {"read", "write", "bash"}
    for name, args in [("write", dict(path="out", content="x")), ("bash", dict(command="echo x"))]:
        with pytest.raises(ValueError):
            d.decide(dict(decision="assign", tool=dict(name=name, args=args)))
    assert d.decide(dict(decision="assign", tool=dict(name="read", args={"path": "in"}))) == "assign"
    assert not d.state.inventory_fixed
    d.observe_tool("read", {"text": "hello"}, "hello")
    assert d.decide(dict(decision="declare", deliverables={"set": "approved files"},
                         collections=["set"], rules={"first": "earliest"})) == "declare"
    copy = call("i", "copy_file", id="first", target="out/a", parent="set", basis="earliest", source="a")
    data = d.exchange.decision([copy], functions(d), d)
    assert d.proposals(data)["first"]["source_path"] == "a"
    with pytest.raises(ValueError, match="source check"):
        d.decide(data)
    assert not d.state.inventory.children


@pytest.mark.parametrize("bad", [
    [call("a", "read", path="a"), call("a", "read", path="b")],
    [call("a", "read", path="a"), call("b", "bash", command="false")],
    [call("a", "read", path="x", offset=True)],
    [call("a", "read", path="x", extra=True)],
    [call("a", "read", path="x"), call("b", "report_blocked", reason="halt")],
    [dict(id="a", type="function", function=dict(name="read", arguments='{"path":"a","path":"b"}'))],
])
def test_malformed_or_unavailable_native_batch_is_never_dispatched(bad):
    d = Director(TaskState())
    d.tools = {"read"}
    with pytest.raises(ValueError):
        d.exchange.decision(bad, functions(d), d)
    assert not d.tool_plan and not d.state.inventory_fixed


def test_read_files_aggregates_results_and_preserves_order():
    d = Director(TaskState())
    d.tools = {"read"}
    data = d.exchange.decision([call("two", "read_files", paths=["in/a", "in/b"])], functions(d), d)
    d.decide(data)
    assert d.tool_plan == [("read", {"path": "in/a"}), ("read", {"path": "in/b"})]
    for result in ("first note", "second note"):
        d.exchange.record([], result)
    history = d.exchange.history("chat", "", str)
    assert history[1]["tool_call_id"] == "two" and len(history) == 2
    assert history[1]["content"].strip() == "first note\nsecond note"


def test_empty_scope_feedback_and_declaration_recovery():
    d = Director(TaskState())
    d.tools = {"bash", "read"}
    empty = {"exit_code": 0, "stdout": json.dumps(dict(total=0, rows=[], next=None))}
    for name in ["in/a", "in/b"]:
        spec = dict(paths=[name])
        d.selection.record("bash", {}, empty, spec, str)
        with pytest.raises(ValueError, match="no supported files"):
            d.decide(dict(decision="assign", documents=dict(spec, terms=["new"])))
        d.selection.check_scan(dict(spec, recursive=True))
    assert "in/a" in d.selection.guidance()
    assert "documents" not in functions(d) and "read" in functions(d)
    d.decide(dict(decision="declare", deliverables={"group": "selected"}, collections=["group"]))
    assert "documents" in functions(d)
    assert d.decide(dict(decision="assign", item="group", objective="inspect", until="indexed",
                         documents=dict(paths=["in"], recursive=True))) == "assign"

def test_refusal_has_guidance_without_private_content(caplog):
    from kotodama_model.feedback import Rejection
    d = Director(TaskState())
    with caplog.at_level("INFO"):
        d.reject("selection", Rejection("source_gap", "Inspect the conflicting dates.", "private client A"))
        assert "private client A" in d.context()
        assert "source_gap" in d.context()
        assert "source_gap" in caplog.text and "Inspect the conflicting dates." in caplog.text
        assert "private client A" not in caplog.text


def test_declared_inspection_and_batched_choices():
    d = Director(TaskState())
    d.tools = {"bash", "ls", "read", "find"}
    register = call("reg", "declare_outputs", outputs=[dict(id="group", target="reports", collection=True)],
                    rules=[dict(id=k, criterion=k + " authorized") for k in ("a", "b")], input_paths=["input"])
    assert d.decide(d.exchange.decision([register], functions(d), d)) == "assign"
    assert d.documents == dict(paths=["input"], recursive=True)
    d.observe_tool("bash", {"exit_code": 0, "stdout": "observed"}, "observed")
    assert "request_review" not in functions(d)
    proposal = call("p", "copy_files", files=[
        dict(id=k, target="out/" + k, basis="approved", source="input/" + k) for k in ("a", "b")])
    decision = d.exchange.decision([proposal], functions(d), d)
    proposed = d.proposals(decision)
    assert set(proposed) == {"a", "b"}
    assert d.decide(decision, checks={"a": "approved a", "b": "approved b"}) == "assign"
    assert len(d.tool_plan) == 2
    d.exchange.record(["a"], "one verified")
    d.exchange.record(["b"], "two verified")
    assert "two verified" in d.exchange.history("chat", "", str)[1]["content"]
    d.observe_tool("bash", {"exit_code": 0, "stdout": "matched"}, "matched")
    d.state._accept("a", "verified")
    d.selection.rows["in"] = []
    d.selection.started -= 400
    names = functions(d)
    assert not {"ls", "find", "copy_files"} & names.keys()
    assert names["copy_file"]["parameters"]["properties"]["id"]["enum"] == ["b"]
    data = d.exchange.decision([call("r", "read", path="input/b")], names, d)
    assert data == {"decision": "assign", "tool": {"name": "read", "args": {"path": "input/b"}}}
    assert d.decide(data) == "assign" and d.item == "b"


def test_combined_scan_preflight_is_atomic_and_timeout_cannot_be_bypassed():
    d = Director(TaskState())
    d.tools = {"bash", "read"}
    with pytest.raises(ValueError):
        d.decide(dict(decision="declare", deliverables={"doc": "out"}, documents={"paths": ["../other"]}))
    assert not d.state.inventory_fixed and not d.tool_plan
    with pytest.raises(ValueError):
        d.decide(dict(decision="assign", tool={"name": "bash", "args": {"command": "false"}}))
    d.inspect_timeout = True
    with pytest.raises(ValueError):
        d.decide(dict(decision="declare", deliverables={"doc": "out"}, documents={"paths": ["in"]}))
    assert not d.state.inventory_fixed


def test_bad_argument_reports_exact_field_to_the_next_call(caplog):
    d = Director(TaskState())
    d.tools = {"read"}
    with caplog.at_level("INFO"):
        with pytest.raises(ValueError) as exc:
            d.exchange.decision([call("bad", "read", path="private source", offset="oops")], functions(d), d)
        d.reject("decision", exc.value)
    assert "read.offset" in d.feedback and "integer" in d.feedback
    assert "argument_type" in caplog.text and "private source" not in caplog.text
    assert not d.tool_plan


def test_native_tool_selection_does_not_unlock_mixed_arguments():
    d = Director(TaskState())
    d.tools = {"read", "bash"}
    with pytest.raises(ValueError):
        d.decide(dict(decision="assign", tool={"name": "read", "args": {"path": "notes"}},
                      operations=[{"action": "key", "keys": ["a"]}]))
    assert not d.active and not d.tool_plan


def test_gui_exposes_current_targets_and_recovers_without_guessing_actions():
    d = Director(TaskState())
    d.tools = {"read", "bash"}
    d.decide(dict(decision="declare", deliverables={"reports": "selected files"}, collections=["reports"],
                  rules={"first": "earliest", "last": "latest"}))
    allowed = functions(d)
    props = allowed["delegate_gui"]["parameters"]["properties"]
    assert props["item"]["enum"] == ["reports"]
    actions = props["operations"]["items"]["properties"]["action"]["enum"]
    assert "left_click" in actions and "click" not in actions
    request = dict(reason="visual_only", objective="inspect", until="visible",
                   operations=[{"action": "click", "target": "first row"}])
    with pytest.raises(ValueError, match="left_click") as exc:
        d.exchange.decision([call("gui", "delegate_gui", **request)], allowed, d)
    d.reject("decision", exc.value)
    assert "gui_action" in d.feedback and "left_click" in d.feedback
    request["operations"][0]["action"] = "left_click"
    data = d.exchange.decision([call("fixed", "delegate_gui", **request)], allowed, d)
    assert data["item"] == "reports"
    assert d.decide(data) == "assign" and d.active


def test_native_gui_count_matches_contract_and_correction():
    d = Director(TaskState())
    d.tools = {"read"}
    d.decide(dict(decision="declare", deliverables={"out": "report"}))
    allowed = functions(d)
    schema = allowed["delegate_gui"]["parameters"]["properties"]["operations"]
    assert (schema["minItems"], schema["maxItems"]) == (1, 4)
    assert "1..4" in allowed["delegate_gui"]["description"]
    for count in (0, 5, 4):
        req = call("gui", "delegate_gui", reason="visual_only", objective="inspect", until="visible",
                   operations=[dict(action="left_click", target=f"row {i}") for i in range(count)])
        data = d.exchange.decision([req], allowed, d)
        if count == 4:
            assert d.decide(data) == "assign" and len(d.operations) == 4
        else:
            with pytest.raises(ValueError, match=r"1\.\.4") as exc:
                d.decide(data)
            d.reject("contract", exc.value)
            assert "operation_count" in d.feedback and not d.active
