import io
import os
import subprocess
import sys

import pytest
from conftest import ROOT
from PIL import Image

from kotodama_model.memory import main
from kotodama_model.notes import NoteStore
from kotodama_model.skills import Skill, SkillStore, Step


@pytest.fixture
def root(tmp_path):
    root = tmp_path / "memory"
    NoteStore(root).add("Wait for the\x1b[2J street door.", "Press the button", "linux", "s1")
    click = {"type": "click", "button": "left", "count": 1}
    steps = [
        Step(click, "1.png", (8, 6), (40, 12), "2.png"),
        Step({"type": "type_text", "text": "{file}"}),
        Step({"type": "key", "combo": "enter"}),
    ]
    skill = Skill("export-pdf", "Exports the document.", {"file": "the file's name"}, "linux", (1280, 720),
                  "export as {file}", steps=steps, created="2026-12-23")
    SkillStore(root).save(skill, {f: Image.new("RGB", (96, 48), "red") for f in ("1.png", "2.png")})
    return root


@pytest.fixture
def run(root, capsys):
    def run(*args):
        code = main(["--dir", str(root), *args])
        out = capsys.readouterr()
        return code, out.out, out.err

    return run


def test_list(run):
    code, out, _ = run("list")
    assert code == 0
    skill, note = out.splitlines()
    assert skill.startswith("export-pdf  [candidate]  3 steps, used 0 times") and "Exports the document." in skill
    assert note.startswith("n-0001  [in use]") and "street door." in note
    assert "\x1b" not in out  # nothing a model wrote controls the terminal


def test_an_empty_memory(tmp_path, capsys, monkeypatch):
    monkeypatch.setenv("KOTODAMA_MEMORY", str(tmp_path / "none"))
    assert main(["list"]) == 0
    assert str(tmp_path / "none") in capsys.readouterr().out
    assert not (tmp_path / "none").exists()


def test_show(run, root):
    code, out, _ = run("show", "n-0001")
    assert code == 0 and "learned from: Press the button" in out and "sessions: s1" in out
    code, out, _ = run("show", "export-pdf")
    assert code == 0
    for part in ("state: candidate", "parameter {file}: the file's name", "1. left click, 8 px right and 6 px down",
                 str(root / "skills" / "export-pdf" / "anchors" / "1.png"), "{file}", "3. press enter", "up to 3 s"):
        assert part in out


def test_approve(run, root):
    code, out, _ = run("approve", "export-pdf")
    assert code == 0 and "approved" in out and "state: trusted" in out and "3. press enter" in out
    assert SkillStore(root).get("export-pdf").state == "trusted"
    code, _, err = run("approve", "n-0001")
    assert code == 1 and "only skills" in err


def test_disable(run, root):
    assert run("disable", "n-0001")[0] == run("disable", "export-pdf")[0] == 0
    assert NoteStore(root).all()[0].disabled and SkillStore(root).get("export-pdf").state == "disabled"


def test_forget(run, root):
    code, out, _ = run("forget", "n-0001")
    assert code == 0 and "deleted n-0001" in out and "street door" in out
    assert run("forget", "export-pdf")[:2] == (0, "deleted the skill export-pdf and its pictures\n")
    assert SkillStore(root).all() == [] and NoteStore(root).all() == []


def test_a_damaged_skill_can_be_forgotten(run, root):
    folder = root / "skills" / "export-pdf"
    (folder / "skill.json").write_text("{")
    assert run("show", "export-pdf")[0] == 1
    assert run("forget", "export-pdf")[0] == 0
    assert not folder.exists()


@pytest.mark.parametrize("command", ["show", "approve", "disable", "forget"])
@pytest.mark.parametrize("name", ["n-0099", "nothing", ""])
def test_unknown_names(run, root, command, name):
    code, out, err = run(command, name)
    assert code == 1 and not out and err.endswith("\n")
    assert len(NoteStore(root).all()) == len(SkillStore(root).all()) == 1


def test_a_path_is_not_a_name(run, tmp_path):
    beside = tmp_path / "beside"
    beside.mkdir()
    assert run("show", "../../beside")[0] == run("forget", "../../beside")[0] == 1
    assert beside.is_dir()


def test_as_a_command(root):
    r = subprocess.run([sys.executable, "-m", "kotodama_model.memory", "--dir", str(root), "show", "n-0001"], cwd=ROOT,
                       capture_output=True, text=True, env=os.environ | {"PYTHONIOENCODING": "utf-8"})
    assert r.returncode == 0 and "street door" in r.stdout


def test_a_console_without_chinese(root, monkeypatch):
    NoteStore(root).add("先点输入框。", "导出文档", "linux", "s1")
    monkeypatch.setattr(sys, "stdout", io.TextIOWrapper(io.BytesIO(), encoding="ascii"))
    assert main(["--dir", str(root), "list"]) == 0
