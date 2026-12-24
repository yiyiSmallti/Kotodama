"""File selection contracts, per-item review and incremental verified delivery."""

import asyncio
import io
import json
import shlex
import shutil
import subprocess
import zipfile

import pytest

from kotodama_model.director import Director
from kotodama_model.documents import scan_request
from kotodama_model.guide import Guide
from kotodama_model.selection import Selection
from kotodama_model.task import TaskState
from test_bridge_memory import Script, play, screen


def start():
    return dict(decision="assign", item="set", deliverables={"set": "selected files"}, collections=["set"],
                objective="compare originals", until="distinct approvals",
                rules={"a": "first approved", "b": "last approved"}, documents={"paths": ["in"]})


def choose(keys):
    return dict(decision="assign", item=keys[0], objective="deliver originals", until="verified",
                children={k: dict(parent="set", target="out/" + k, source="approved " + k) for k in keys},
                copies={k: "in/" + k for k in keys})


def opened():
    d = Director(TaskState())
    d.tools = {"bash", "ls", "read"}
    d.decide(start())
    d.observe_tool("bash", dict(exit_code=0, stdout="observed"), "observed")
    return d


def test_cannot_drop_requirements_or_close_with_a_partial_set():
    d = opened()
    with pytest.raises(ValueError, match="already fixed"):
        d.decide(dict(start(), rules={"a": "only"}))
    with pytest.raises(ValueError, match="declared rules"):
        d.decide(choose("c"), checks={"c": "extra"})
    d.decide(choose("a"), checks={"a": "ok"})
    d.observe_tool("bash", dict(exit_code=0, stdout="hash"), "result")
    d.state._accept("a", "verified")
    with pytest.raises(ValueError, match="review requires"):
        d.decide({"decision": "review"})
    with pytest.raises(ValueError, match="repeat"):
        d.decide(choose("a"), checks={"a": "ok"})
    assert Director(d.state.resumed()).selection.rules == start()["rules"]
    assert not Director(d.state.corrected("different goal")).selection.rules
    assert d.decide(choose("b"), checks={"b": "ok"}) == "assign"


@pytest.mark.parametrize("gaps", [{}, {"a": "overlap"}, {"c": "wrong ID"}, {"b": ""}])
def test_missing_or_overlapping_audit_cannot_authorize_a_write(gaps):
    d = opened()
    data = choose("ab")
    with pytest.raises(ValueError):
        d.selection.split(data, dict(decision="partial", checks={"a": "ok"}, inspect=gaps), d.proposals(data))
    assert data == choose("ab") and not d.tool and not d.state.inventory.children


def test_reserve_and_scan_timeout_do_not_disable_general_timeout_gate():
    d = opened()
    d.selection.started -= 390
    assert d.selection.phase()[0] == "deliver"
    with pytest.raises(ValueError, match="reserve"):
        d.decide(dict(start(), documents={"paths": ["in"], "recursive": True}))
    d.selection.started -= 150
    assert d.selection.phase()[0] == "correct"
    d.decide(start())
    d.observe_tool("bash", {"error": "command timed out"}, "")
    assert not d.inspect_timeout
    with pytest.raises(ValueError, match="replay"):
        d.decide(start())
    query = start()
    query.pop("documents")
    d.decide(dict(query, tool={"name": "bash", "args": {"command": "check"}}))
    d.observe_tool("bash", {"error": "command timed out"}, "")
    assert d.inspect_timeout
    with pytest.raises(ValueError, match="inspect actual"):
        d.decide(choose("a"), checks={"a": "ok"})
    assert Selection(0).phase() == ("explore", None)


@pytest.mark.skipif(not shutil.which("bash") or not shutil.which("python3"), reason="requires bash and python3")
def test_nested_docx_and_archive_index_with_masking(tmp_path):
    root = tmp_path / "in" / "nested"
    root.mkdir(parents=True)
    b = io.BytesIO()
    with zipfile.ZipFile(b, "w") as z:
        z.writestr("word/document.xml", "<doc><t>confidential</t><t>approved</t></doc>")
    with zipfile.ZipFile(root / "docs.zip", "w") as z:
        z.writestr("a.docx", b.getvalue())
    (tmp_path / "outside.txt").write_text("forbidden")
    (root / "link.txt").symlink_to(tmp_path / "outside.txt")
    spec = dict(paths=["in"], recursive=True)
    cmd = scan_request(spec, {"bash"})["args"]["command"]
    out = subprocess.run(["bash", "-c", cmd], cwd=tmp_path, text=True, capture_output=True, check=True)
    index = Selection()
    assert index.record("bash", {}, dict(exit_code=0, stdout=out.stdout), spec,
                        lambda s: s.replace("confidential", "***")) == 1
    assert "docs.zip::a.docx" in index.table() and "*** approved" in index.table()
    assert "confidential" not in index.table() and "forbidden" not in index.table()
    with pytest.raises(ValueError):
        scan_request(dict(paths=["."], recursive=True), {"bash"})


@pytest.mark.parametrize("second_fails", [False, True])
def test_partial_approval_and_per_item_reopen(second_fails):
    prompts = []

    async def ask(images, prompt):
        prompts.append(prompt)
        n = len(prompts)
        if n == 1:
            return json.dumps(start())
        if n == 2:
            assert "in/a" in prompt
            return json.dumps(choose("ab"))
        if n == 3:
            assert "approved document" in prompt and "first approved" in prompt
            if second_fails:
                return json.dumps(dict(decision="approve", checks={"a": "first", "b": "last"}))
            return json.dumps(dict(decision="partial", checks={"a": "first"}, inspect={"b": "compare dates"}))
        if second_fails:
            return json.dumps(dict(decision="blocked", reason="inspect conflict"))
        if n == 4:
            assert "compare dates" in prompt and "SHA-256" in prompt
            return json.dumps(choose("b"))
        if n == 5:
            return json.dumps(dict(decision="approve", checks={"b": "last"}))
        assert n == 6 and "independently review" in prompt
        targets = {"set": "selected files", "a": "out/a", "b": "out/b"}
        receipts = {k: dict(target=t, check="compared", matches=True, content="both approvals checked")
                    for k, t in targets.items()}
        return json.dumps(dict(decision="complete", receipts=receipts, reason="verified"))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="workspace_tools", tools=["bash"])
        await gw.send(type="user_text", text="deliver first and last approved", ts_us=1)
        req = await gw.recv("workspace_call")
        page = json.dumps(dict(rows=[["in/a", "approved document"]], next=None))
        await gw.send(type="workspace_result", req_id=req["req_id"], result=dict(exit_code=0, stdout=page))
        state = agents[0].state
        while state.min_frame < 2:
            await asyncio.sleep(.001)
        await show(screen())
        for i, k in enumerate("ab"):
            req = await gw.recv("workspace_call")
            assert json.loads(shlex.split(req["args"]["command"])[-1]) == [[k, "in/" + k, "out/" + k]]
            if i:
                assert "a" in state.inspected
            elif not second_fails:
                assert "b" not in state.deliverables
            digest = "a" * 64
            result = dict(exit_code=0, stdout=f"{k} {digest} {digest}\n")
            if i and second_fails:
                result = dict(exit_code=1, stdout="")
            await gw.send(type="workspace_result", req_id=req["req_id"], result=result)
            if not second_fails or i:
                while agents[0].guide.director.tool is not None:
                    await asyncio.sleep(.001)
                await show(screen())
        if second_fails:
            await gw.recv("escalate")
            assert set(state.inspected) == {"a"}
        else:
            assert (await gw.recv("text"))["text"] == "verified"
        await gw.recv("turn_done")

    play(Script(), script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))
