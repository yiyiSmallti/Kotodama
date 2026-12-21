"""Bridge: a vLLM-served vision-language model + SenseVoice ASR behind the
Kotodama protocol.

    pip install -e ".[bridge]"           # openai, funasr, numpy, pillow
    vllm serve <your-vl-model> --port 8000 ...
    python examples/vllm_sensevoice.py --llm http://127.0.0.1:8000/v1 --model <served-model-name>
    cargo run --release -p kotodama-gateway -- --model ws://127.0.0.1:9000 --record sessions

Loop per user turn (speech -> SenseVoice, or typed text):

1. look at the newest frame, ask the model for the next step as JSON;
2. if it asks to ``zoom``, fetch a 1:1 crop of that region from the client and
   ask again on the crop, then click in crop pixels (exact on 4K screens);
3. run the actions, wait for their results and the frame that shows the
   effect, repeat until ``done`` / ``escalate`` / a step limit.

The model is prompted for 0..1000 normalised coordinates (Qwen-VL / UI-TARS
convention). Barge-in, stop and physical takeover cancel the running turn.

Only the protocol plumbing of this file is covered by tests (with fake
models); prompts and the funasr / vLLM calls need checking against your
models and versions.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import json
import os
import re
import sys
from collections import deque
from typing import Awaitable, Callable

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from kotodama_model import Audio, CropError, Frame, Session, run  # noqa: E402

# (label, jpeg) images + prompt -> model text
Brain = Callable[[list[tuple[str, bytes]], str], Awaitable[str]]
# 16 kHz mono s16le -> transcript
Asr = Callable[[bytes], str]

SYSTEM = """You operate a computer for the user by looking at screenshots.
Coordinates are integers 0..1000 relative to the image you are given (x right, y down).
Reply with ONE JSON object and nothing else:
{"say": "<short spoken reply or empty>",
 "zoom": {"x":..,"y":..,"w":..,"h":..,"target":"<what to find>"} or null,
 "actions": [ {"type":"click","x":..,"y":..,"button":"left","count":1}
            | {"type":"type","text":"..."} | {"type":"key","combo":"ctrl+s"}
            | {"type":"scroll","x":..,"y":..,"direction":"down","amount":3}
            | {"type":"drag","x1":..,"y1":..,"x2":..,"y2":..} | {"type":"wait","ms":500} ],
 "done": true|false,
 "escalate": "<why a stronger planner or the human must take over>" or null}
Use "zoom" instead of guessing when the target is small (icons, small text): you will get the
region at full resolution and answer {"x":..,"y":..} inside it. Keep each step short."""

ZOOM = """This is a full-resolution crop. Find: {target}
Reply with ONE JSON object: {{"x":..,"y":..}} (0..1000 within THIS image) or {{"x":null,"y":null}} if absent."""


def parse_json(text: str) -> dict:
    """First JSON object in a model reply (tolerates code fences and chatter)."""
    m = re.search(r"\{.*\}", text, re.S)
    if not m:
        return {}
    try:
        v = json.loads(m.group(0))
    except json.JSONDecodeError:
        return {}
    return v if isinstance(v, dict) else {}


class VisionAgent(Session):
    brain: Brain
    asr: Asr | None = None
    max_steps = 8
    preroll_ms = 300

    def __init__(self, ws, start):
        super().__init__(ws, start)
        self._speaking = False
        self._speech = bytearray()
        self._preroll: deque[bytes] = deque(maxlen=self.preroll_ms // 20)
        self._results: dict[str, asyncio.Future] = {}
        self._new_frame = asyncio.Event()

    # ---------------------------------------------------------------- input

    async def on_frame(self, frame: Frame) -> None:
        self._new_frame.set()

    async def on_audio(self, audio: Audio) -> None:
        if self._speaking:
            self._speech += audio.pcm
        else:
            self._preroll.append(audio.pcm)

    async def on_speech_start(self, ts_us: int) -> None:
        self._speaking = True
        self._speech = bytearray(b"".join(self._preroll))

    async def on_speech_end(self, ts_us: int) -> None:
        self._speaking = False
        pcm, self._speech = bytes(self._speech), bytearray()
        if self.asr is not None:
            self.start_turn(self.from_speech(pcm))

    async def on_text(self, text: str) -> None:
        self.start_turn(self.task(text))

    async def on_action_result(self, result: dict) -> None:
        fut = self._results.pop(result["action_id"], None)
        if fut and not fut.done():
            fut.set_result(result)

    # ---------------------------------------------------------------- turn

    async def from_speech(self, pcm: bytes) -> None:
        text = (await asyncio.to_thread(self.asr, pcm)).strip()
        if not text:
            await self.turn_done()
            return
        await self.transcript(text)
        await self.task(text)

    async def task(self, goal: str) -> None:
        history: list[str] = []
        for _ in range(self.max_steps):
            frame = await self.wait_frame()
            if frame is None:
                await self.say("I can't see the screen yet.")
                break
            prompt = f"{SYSTEM}\n\nUser goal: {goal}\n"
            if self.instructions:
                prompt += f"Standing instructions: {self.instructions}\n"
            if history:
                prompt += "So far:\n" + "\n".join(f"- {h}" for h in history[-6:]) + "\n"
            step = parse_json(await self.brain([("screen", frame.jpeg)], prompt))
            if not step:
                history.append("(unparseable reply)")
                continue
            if step.get("say"):
                await self.say(step["say"])
            if step.get("escalate"):
                await self.escalate(step["escalate"], {"goal": goal, "history": history, "frame_seq": frame.seq})
                break
            ok = True
            if step.get("zoom"):
                ok = await self.zoom_click(step["zoom"], frame, history)
            for a in step.get("actions") or []:
                if not ok:
                    break
                ok = await self.run_action(a, frame, history)
            if step.get("done"):
                break
        await self.turn_done()

    async def zoom_click(self, z: dict, frame: Frame, history: list[str]) -> bool:
        w, h = self.frame_size
        x, y = self.norm_to_stream(z.get("x", 0), z.get("y", 0))
        cw, ch = max(int(z.get("w", 100) * w / 1000), 8), max(int(z.get("h", 100) * h / 1000), 8)
        try:
            crop = await self.request_crop(x, y, cw, ch)
        except CropError as e:
            history.append(f"zoom failed: {e}")
            return False
        reply = parse_json(await self.brain([("zoom", crop.frame.jpeg)], ZOOM.format(target=z.get("target", "the target"))))
        if reply.get("x") is None or reply.get("y") is None:
            history.append(f"zoom: {z.get('target')} not found")
            return False
        px = min(max(int(reply["x"] * crop.frame.width / 1000), 0), crop.frame.width - 1)
        py = min(max(int(reply["y"] * crop.frame.height / 1000), 0), crop.frame.height - 1)
        action = {"type": "click", "at": {"x": px, "y": py}}
        return await self.finish(await self.act(action, frame_seq=frame.seq, crop=crop), f"zoom-click {z.get('target')}", history)

    async def run_action(self, a: dict, frame: Frame, history: list[str]) -> bool:
        pt = lambda kx, ky: dict(zip("xy", self.norm_to_stream(a.get(kx, 0), a.get(ky, 0))))  # noqa: E731
        t = a.get("type")
        if t == "click":
            action = {"type": "click", "at": pt("x", "y"), "button": a.get("button", "left"), "count": int(a.get("count", 1))}
        elif t == "type":
            action = {"type": "type_text", "text": str(a.get("text", ""))}
        elif t == "key":
            action = {"type": "key", "combo": str(a.get("combo", ""))}
        elif t == "scroll":
            action = {"type": "scroll", "at": pt("x", "y"), "direction": a.get("direction", "down"), "amount": int(a.get("amount", 3))}
        elif t == "drag":
            action = {"type": "drag", "from": pt("x1", "y1"), "to": pt("x2", "y2")}
        elif t == "wait":
            action = {"type": "wait", "duration_ms": int(a.get("ms", 500))}
        else:
            history.append(f"unknown action {t!r}")
            return False
        return await self.finish(await self.act(action, frame_seq=frame.seq), json.dumps(action), history)

    async def finish(self, action_id: str, what: str, history: list[str]) -> bool:
        """Waits for the action's result and the first frame showing its effect."""
        fut = asyncio.get_running_loop().create_future()
        self._results[action_id] = fut
        try:
            r = await asyncio.wait_for(fut, 10)
        except asyncio.TimeoutError:
            history.append(f"{what}: no result")
            return False
        history.append(f"{what}: {r['status']}" + (f" ({r['error']})" if r.get("error") else ""))
        if r["status"] == "done" and r.get("after_frame_seq") is not None:
            await self.wait_frame(min_seq=r["after_frame_seq"])
        return r["status"] == "done"

    async def wait_frame(self, min_seq: int = 0, timeout: float = 2.0) -> Frame | None:
        loop = asyncio.get_running_loop()
        end = loop.time() + timeout
        while self.latest_frame is None or self.latest_frame.seq < min_seq:
            self._new_frame.clear()
            try:
                await asyncio.wait_for(self._new_frame.wait(), max(end - loop.time(), 0))
            except asyncio.TimeoutError:
                break
        return self.latest_frame


def vllm_brain(base_url: str, model: str, max_tokens: int = 512) -> Brain:
    from openai import AsyncOpenAI

    client = AsyncOpenAI(base_url=base_url, api_key=os.environ.get("OPENAI_API_KEY", "EMPTY"))

    async def brain(images: list[tuple[str, bytes]], prompt: str) -> str:
        content = [
            {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64," + base64.b64encode(jpg).decode()}}
            for _, jpg in images
        ]
        content.append({"type": "text", "text": prompt})
        r = await client.chat.completions.create(
            model=model,
            messages=[{"role": "user", "content": content}],
            max_tokens=max_tokens,
            temperature=0,
        )
        return r.choices[0].message.content or ""

    return brain


def sensevoice_asr(model_dir: str = "iic/SenseVoiceSmall", device: str = "cuda:0") -> Asr:
    import numpy as np
    from funasr import AutoModel
    from funasr.utils.postprocess_utils import rich_transcription_postprocess

    m = AutoModel(model=model_dir, device=device, disable_update=True)

    def asr(pcm: bytes) -> str:
        if len(pcm) < 3200:  # < 100 ms
            return ""
        wav = np.frombuffer(pcm, dtype=np.int16).astype(np.float32) / 32768.0
        res = m.generate(input=wav, cache={}, language="auto", use_itn=True)
        return rich_transcription_postprocess(res[0]["text"]) if res else ""

    return asr


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=9000)
    ap.add_argument("--llm", default="http://127.0.0.1:8000/v1", help="vLLM OpenAI-compatible base URL")
    ap.add_argument("--model", required=True, help="served model name")
    ap.add_argument("--asr", default="iic/SenseVoiceSmall", help="SenseVoice model id/path; 'none' to disable")
    ap.add_argument("--asr-device", default="cuda:0")
    a = ap.parse_args()

    class Agent(VisionAgent):
        brain = staticmethod(vllm_brain(a.llm, a.model))
        asr = staticmethod(sensevoice_asr(a.asr, a.asr_device)) if a.asr != "none" else None

    run(Agent, a.host, a.port)
