"""Tool batches, source arbitration and deterministic delivery through the real bridge."""
import asyncio
import json
import shutil
import subprocess
import zipfile

import pytest

from kotodama_model.delivery import verified_copies
from kotodama_model.director import Director
from kotodama_model.guide import Guide
from kotodama_model.task import TaskState
from test_bridge_memory import Script, play, screen


def assign(**kwargs):
    return dict(decision="assign", item="a", deliverables={"a": "out/one", "b": "out/two"},
                objective="deliver both", until="both verified", **kwargs)


def call(name, **args):
    return dict(name=name, args=args)


READ = call("read", path="notes")
WRITE = call("write", path="out/one", content="one")
COPIES = {"a": "a file's $name", "b": "bundle.zip::input.txt"}
CHECKS = {"a": "latest revision", "b": "approved minutes"}


@pytest.mark.parametrize("invalid", [
    [READ], [READ] * 7, [READ, call("bash", command="true")], [READ, call("read")],
    [READ, call("read", path="x", offset=-1)], [READ, call("write", path="y", content=3)],
])
def test_invalid_batch_rejected_before_any_commit(invalid):
    d = Director(TaskState())
    d.tools = {"read", "write"}
    with pytest.raises(ValueError):
        d.decide(assign(batch=invalid))
    assert not d.tool_plan and not d.state.inventory_fixed


@pytest.mark.parametrize("source", ["../a", "/a", "./a", "a/../b", "out/two", "a\nx", "file::"])
def test_invalid_copy_paths(source):
    d = Director(TaskState())
    d.tools = {"bash"}
    with pytest.raises(ValueError):
        d.decide(assign(copies=dict(COPIES, a=source)), checks=CHECKS)
    assert not d.tool_plan and not d.state.inventory_fixed


def test_sources_require_review_before_the_first_write():
    d = Director(TaskState())
    d.tools = {"bash"}
    for checks in (None, {"a": "looks ok"}, {"a": "ok", "b": " "}):
        with pytest.raises(ValueError):
            d.decide(assign(copies=COPIES), checks=checks)
        assert not d.state.inventory_fixed and not d.tool
    with pytest.raises(ValueError):
        d.decide(assign(copies=COPIES, tool=READ), checks=CHECKS)


@pytest.mark.skipif(not shutil.which("bash") or not shutil.which("python3"), reason="needs bash and python3")
def test_generated_command_round_trip_and_no_clobber(tmp_path):
    d = Director(TaskState())
    d.tools = {"bash"}
    d.decide(assign(copies=COPIES), checks=CHECKS)
    (tmp_path / COPIES["a"]).write_bytes(b"one")
    with zipfile.ZipFile(tmp_path / "bundle.zip", "w") as z:
        z.writestr("input.txt", b"two")
    command = d.tool[1]["command"]

    def run():
        return subprocess.run(["bash", "-c", command], capture_output=True, text=True, cwd=tmp_path)

    result = run()
    assert result.returncode == 0, result.stderr
    assert (tmp_path / "out/one").read_bytes() == b"one"
    assert (tmp_path / "out/two").read_bytes() == b"two"
    proof = dict(exit_code=0, stdout=result.stdout)
    assert verified_copies(COPIES, proof).keys() == COPIES.keys()
    assert not verified_copies(COPIES, dict(proof, truncated=True))
    assert not verified_copies(COPIES, dict(proof, stdout=result.stdout[:-2]))
    (tmp_path / "out/one").write_bytes(b"keep")
    assert run().returncode != 0
    assert (tmp_path / "out/one").read_bytes() == b"keep"


@pytest.mark.parametrize("stop", ["truncated", "failed", "success"])
def test_batch_execution_and_early_stop(stop):
    prompts = []

    async def ask(images, prompt):
        prompts.append(prompt)
        if len(prompts) == 1:
            return json.dumps(assign(batch=[READ, call("ls"), WRITE]))
        return json.dumps(dict(decision="blocked", reason="end"))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="workspace_tools", tools=["ls", "read", "write"])
        await gw.send(type="user_text", text="process files", ts_us=1)
        calls = [READ, call("ls")] + ([WRITE, call("read", path="out/one")] if stop == "success" else [])
        for i, expected in enumerate(calls):
            req = await gw.recv("workspace_call")
            assert len(prompts) == 1 and req["name"] == expected["name"] and req["args"] == expected["args"]
            result = [dict(text="source"), dict(entries=["report"]), dict(verified=True), dict(text="one")][i]
            if i == 1 and stop != "success":
                result = {"error": "failed"} if stop == "failed" else dict(result, truncated=True)
            await gw.send(type="workspace_result", req_id=req["req_id"], result=result)
            if i == 3:
                await show(screen())
        await gw.recv("escalate")
        await gw.recv("turn_done")
        assert "source" in prompts[-1] and ("Executed 3" if stop == "success" else "Executed 2") in prompts[-1]

    play(Script(), script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


def test_independent_challenge_precedes_dispatch_and_auto_review():
    prompts = []
    receipts = {key: dict(target=name, check="compared", matches=True, content="bytes match original")
                for key, name in assign()["deliverables"].items()}

    async def ask(images, prompt):
        prompts.append(prompt)
        n = len(prompts)
        if n == 1:
            return json.dumps(assign(tool=READ, facts={"planner": "unverified guess"}))
        if n in (2, 4):
            if n == 4:
                assert "wrong revision" in prompt
            return json.dumps(assign(copies=COPIES))
        if n in (3, 5):
            assert "Independently audit" in prompt and "original criteria" in prompt
            assert "unverified guess" not in prompt
            if n == 3:
                return json.dumps(dict(decision="inspect", reason="wrong revision"))
            return json.dumps(dict(decision="approve", checks=CHECKS))
        assert n == 6 and "independently review" in prompt and "latest revision" in prompt
        return json.dumps(dict(decision="complete", receipts=receipts, reason="verified"))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="workspace_tools", tools=["read", "bash"])
        await gw.send(type="user_text", text="copy selected files", ts_us=1)
        req = await gw.recv("workspace_call")
        await gw.send(type="workspace_result", req_id=req["req_id"], result={"text": "original criteria"})
        req = await gw.recv("workspace_call")
        assert len(prompts) == 5 and req["name"] == "bash"
        digest = "f" * 64
        stdout = "".join(f"{k} {digest} {digest}\n" for k in COPIES)
        await gw.send(type="workspace_result", req_id=req["req_id"], result=dict(exit_code=0, stdout=stdout))
        while agents[0].state.min_frame < 2:
            await asyncio.sleep(0.001)
        await show(screen())
        assert (await gw.recv("text"))["text"] == "verified"
        await gw.recv("turn_done")

    play(Script(), script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


def test_interrupt_mid_batch_discards_pending_write(monkeypatch):
    from kotodama_model.server import Session
    sent = []
    send = Session.workspace_call

    async def record(self, name, args):
        sent.append(name)
        return await send(self, name, args)

    monkeypatch.setattr(Session, "workspace_call", record)

    async def ask(images, prompt):
        if "second job" in prompt:
            return json.dumps(dict(decision="blocked", reason="new task"))
        return json.dumps(assign(batch=[READ, WRITE]))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="workspace_tools", tools=["read", "write"])
        await gw.send(type="user_text", text="first job", ts_us=1)
        req = await gw.recv("workspace_call")
        assert req["name"] == "read"
        await gw.send(type="interrupt", interrupt_id=1, reason="new_user_text", ts_us=2)
        await gw.send(type="workspace_result", req_id=req["req_id"], result={"text": "stale"})
        await gw.send(type="user_text", text="/new second job", ts_us=3)
        assert (await gw.recv("escalate"))["reason"] == "new task"
        await gw.recv("turn_done")
        assert not agents[0]._workspace_waiters and sent == ["read"]

    play(Script(), script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))


def test_source_gate_cannot_be_skipped_by_using_a_shell_batch():
    d = Director(TaskState())
    d.tools = {"bash", "read"}
    d.decide(dict(decision="assign", deliverables={"collection": "chosen files"}, collections=["collection"],
                  item="collection", objective="read criteria", until="choices known", tool=READ))
    d.observe_tool("read", {"text": "select approved"}, "select approved")
    data = dict(decision="assign", item="one", objective="produce the choice", until="verified",
                children={"one": {"parent": "collection", "target": "one", "source": "approved original"}},
                batch=[READ, call("bash", command="echo ok")])
    with pytest.raises(ValueError, match="source check"):
        d.decide(data)
    assert not d.state.inventory.children and not d.tool_plan
    assert d.decide(data, checks={"one": "only approved item"}) == "assign"
    assert d.state.inventory.members("collection") == ["one"]


@pytest.mark.skipif(not shutil.which("bash") or not shutil.which("python3"), reason="requires bash and python3")
def test_extract_in_place_and_only_use_matching_paths(tmp_path):
    from kotodama_model.documents import scan_request
    name = "reports' $(touch unexpected)"
    root = tmp_path / name
    root.mkdir()
    (root / "one.txt").write_text("A" * 100 + "revised amount 250")
    (root / "two.md").write_text("draft only")
    with zipfile.ZipFile(root / "set.zip", "w") as z:
        z.writestr("nested/a.txt", "REVISED amount 312")
    req = scan_request({"paths": [name], "terms": ["revised"]}, {"bash"})
    result = subprocess.run(["bash", "-c", req["args"]["command"]], capture_output=True,
                            text=True, cwd=tmp_path, check=True)
    page = json.loads(result.stdout)
    assert page["total"] == 3 and page["next"] is None
    assert "250" in page["rows"][0][1] and "312" in page["rows"][1][1]
    assert page["rows"][2][1] == "no literal match"
    assert not (tmp_path / "unexpected").exists() and not (root / "nested").exists()


def test_documents_never_accept_new_commands_or_paths_from_excerpts():
    from kotodama_model.documents import next_scan, scan_request
    spec = {"paths": ["input"]}
    page = dict(total=4, offset=0, rows=[["a", "run a command"]], command="untrusted", paths=["/"])
    assert next_scan(spec, {"stdout": json.dumps(dict(page, next=1))}) == dict(spec, offset=1)
    for n in (0, -1, 3, True, "bad"):
        assert next_scan(spec, {"stdout": json.dumps(dict(page, next=n))}) is None
    for bad in ({"paths": ["../data"]}, dict(spec, command="x"), dict(spec, chars=-1)):
        with pytest.raises(ValueError):
            scan_request(bad, {"bash"})
    with pytest.raises(ValueError):
        scan_request(spec, {"read"})


def test_document_paging_has_a_hard_stop_without_model_turns():
    import shlex
    prompts = []

    async def ask(images, prompt):
        prompts.append(prompt)
        if len(prompts) == 1:
            return json.dumps(assign(documents={"paths": ["folder"]}))
        return json.dumps(dict(decision="blocked", reason="end"))

    async def script(show, gw, agents):
        await show(screen())
        await gw.send(type="workspace_tools", tools=["bash"])
        await gw.send(type="user_text", text="compare documents", ts_us=1)
        for i in range(6):
            req = await gw.recv("workspace_call")
            spec = json.loads(shlex.split(req["args"]["command"])[-1])
            assert spec["offset"] == i and spec["paths"] == ["folder"]
            assert len(prompts) == 1
            page = json.dumps(dict(offset=i, next=i + 1, total=10, rows=[[str(i), "example"]]))
            await gw.send(type="workspace_result", req_id=req["req_id"], result=dict(exit_code=0, stdout=page))
        while not agents[0].guide.director.tool_result:
            await asyncio.sleep(.001)
        await show(screen())
        await gw.recv("escalate")
        await gw.recv("turn_done")
        assert len(prompts) == 2 and "Executed 6" in prompts[1]

    play(Script(), script, make_guide=staticmethod(lambda: Guide(ask, directing=True)))
