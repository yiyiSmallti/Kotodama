"""The default step limit of the bridge's command line, by guide mode."""

import runpy
import sys
from pathlib import Path

import pytest

import kotodama_model

SCRIPT = Path(__file__).parent.parent / "examples" / "vllm_sensevoice.py"
GUIDE = ["--guide-model", "large"]
DIRECTOR = [*GUIDE, "--guide-mode", "director"]


@pytest.mark.parametrize("args, steps", [
    ([], 50),
    (GUIDE, 50),
    (DIRECTOR, 200),
    ([*DIRECTOR, "--delivery-seconds", "0"], 200),
    ([*DIRECTOR, "--max-steps", "0"], 0),
    ([*DIRECTOR, "--max-steps", "7"], 7),
    (["--max-steps", "0"], 0),
])
def test_director_gets_more_steps_unless_told_otherwise(monkeypatch, args, steps):
    started = []
    monkeypatch.setattr(kotodama_model, "run", lambda agent, host, port: started.append(agent.max_steps))
    monkeypatch.setattr(sys, "argv", [str(SCRIPT), "--model", "small", "--asr", "none", *args])
    runpy.run_path(str(SCRIPT), run_name="__main__")
    assert started == [steps]
