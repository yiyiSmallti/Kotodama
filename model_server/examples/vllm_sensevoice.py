"""Bridge: a vision-language model (vLLM, SGLang, or a hosted OpenAI, Anthropic or
Gemini API) + SenseVoice ASR behind the Kotodama protocol.

    pip install -e ".[bridge]"           # httpx, funasr, numpy, pillow
    vllm serve <your-vl-model> --port 8000 --enable-auto-tool-choice --tool-call-parser <parser>
    python examples/vllm_sensevoice.py --llm http://127.0.0.1:8000/v1 --model <served-model-name>
    cargo run --release -p kotodama-gateway -- --model ws://127.0.0.1:9000 --record sessions

``<parser>`` depends on the model: ``hermes`` for Qwen3-VL, ``qwen4`` for Qwen4,
see vLLM's "Tool Calling" page. Without one the bridge describes the tool in
the prompt and reads the calls from the text itself.

Loop per user turn (speech -> SenseVoice, or typed text):

1. look at the newest frame, ask the model for its next ``computer_use`` calls;
2. run them in order, waiting for each result; the first that fails ends the batch;
3. for ``zoom``, fetch a 1:1 crop of that region from the client and ask again on
   the crop, then click in crop pixels (exact on 4K screens);
4. repeat on the frame that shows the effect until ``terminate``, a reply
   without calls, or a step limit.

Coordinates are 0..1000 of the image, or its pixels for models known to answer
in those (Claude, GLM-5, Qwen2.5-VL, UI-TARS-1.5, by name); ``--coords`` decides
for others. Barge-in, stop and physical takeover cancel the running turn.

Only the protocol plumbing of this file is covered by tests (with fake
models); the funasr / vLLM calls need checking against your models and versions.
"""

from __future__ import annotations

import argparse
import asyncio
import logging
import os
import sys
from collections import deque
from typing import Awaitable, Callable

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from kotodama_model import Audio, CropError, Frame, Session, run  # noqa: E402
from kotodama_model.computer_use import (  # noqa: E402
    Call,
    Reply,
    coordinates,
    parse_reply,
    region,
    to_action,
    uses_pixels,
)
from kotodama_model.llm import APIS, Model  # noqa: E402

log = logging.getLogger("vllm_sensevoice")

# (label, jpeg) images + prompt -> the model's reply, parsed or as text
Brain = Callable[[list[tuple[str, bytes]], str], Awaitable["Reply | str"]]
# 16 kHz mono s16le -> transcript
Asr = Callable[[bytes], str]

SYSTEM = """You operate a computer for the user by looking at screenshots and calling computer_use.
Call it several times in one reply for steps that do not depend on what the screen shows in between.
Keep any text to one short sentence: it is shown to the user. When the goal is reached, call terminate
with status success. If you cannot go on without the user, say why and terminate with status failure."""

ZOOM = """This is a full-resolution crop of the screen. Find: {target}
Click on it with computer_use, in coordinates of THIS image. If it is not there, say so without a call."""


class VisionAgent(Session):
    brain: Brain
    asr: Asr | None = None
    max_steps = 8
    pixel_coords = False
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

    async def ask(self, label: str, image: Frame, prompt: str) -> Reply:
        units = coordinates(image.width, image.height, self.pixel_coords)
        r = await self.brain([(label, image.jpeg)], f"{prompt}\n{units}")
        return parse_reply(r) if isinstance(r, str) else r

    async def task(self, goal: str) -> None:
        history: list[str] = []
        self._cursor: dict | None = None
        for _ in range(self.max_steps):
            frame = await self.wait_frame()
            if frame is None:
                await self.say("I can't see the screen yet.")
                break
            prompt = f"{SYSTEM}\n\nUser goal: {goal}\n"
            if self.instructions:
                prompt += f"Standing instructions: {self.instructions}\n"
            if history:
                prompt += "So far (steps marked done have been carried out, do not repeat them):\n"
                prompt += "\n".join(f"- {h}" for h in history[-6:]) + "\n"
            reply = await self.ask("screen", frame, prompt)
            if reply.text:
                await self.say(reply.text)
            over = not reply.calls and not reply.error and bool(reply.text)  # a plain answer
            for call in reply.calls:
                if call.action in ("terminate", "answer"):
                    over = True
                    if call.action == "answer" and call.args.get("text"):
                        await self.say(str(call.args["text"]))
                    if call.args.get("status") == "failure":
                        why = reply.text or str(call.args.get("text") or "the model gave up")
                        await self.escalate(why, {"goal": goal, "history": history, "frame_seq": frame.seq})
                    break
                if not await self.run_call(call, frame, history):
                    break
            else:
                if reply.error or not (reply.calls or reply.text):
                    history.append(f"(your reply was not used: {reply.error or 'it was empty'})")
            if over:
                break
        await self.turn_done()

    async def run_call(self, call: Call, frame: Frame, history: list[str]) -> bool:
        try:
            if call.action == "zoom":
                return await self.zoom_click(call, frame, history)
            action = to_action(call, lambda x, y: self.to_px(x, y, *self.frame_size), self._cursor)
        except ValueError as e:
            history.append(f"{call}: not run ({e})")
            return False
        self._cursor = action.get("at") or action.get("to") or self._cursor
        return await self.finish(await self.act(action, frame_seq=frame.seq), str(call), history)

    def to_px(self, x: float, y: float, w: int, h: int) -> tuple[int, int]:
        """The model's coordinates in an image of ``w`` x ``h`` -> its pixels."""
        right, bottom = (w, h) if self.pixel_coords else (1000, 1000)
        if not (0 <= x <= right and 0 <= y <= bottom):
            # Clicking on the nearest edge instead would hit something nobody meant.
            raise ValueError(f"({x:g}, {y:g}) is outside 0..{right}, 0..{bottom}")
        x, y = x * w / right, y * h / bottom
        return min(max(int(x), 0), w - 1), min(max(int(y), 0), h - 1)

    async def zoom_click(self, call: Call, frame: Frame, history: list[str]) -> bool:
        x1, y1, x2, y2 = region(call)
        x, y = self.to_px(x1, y1, *self.frame_size)
        right, bottom = self.to_px(x2, y2, *self.frame_size)
        target = str(call.args.get("text") or "the target")
        try:
            crop = await self.request_crop(x, y, max(right - x, 8), max(bottom - y, 8))
        except CropError as e:
            history.append(f"zoom failed: {e}")
            return False
        reply = await self.ask("zoom", crop.frame, ZOOM.format(target=target))
        click = reply.calls[0] if reply.calls else None
        if click is None or not click.action.endswith("_click"):
            history.append(f"zoom: {target} not found")
            return False
        # A bad coordinate ends up in the history like any other: see run_call.
        action = to_action(click, lambda x, y: self.to_px(x, y, crop.frame.width, crop.frame.height))
        self._cursor = None  # known in pixels of the crop only
        what = f"{call}: found it in the crop and did {click.action} on it"
        return await self.finish(await self.act(action, frame_seq=frame.seq, crop=crop), what, history)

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


def vllm_brain(base_url: str, model: str, max_tokens: int = 4096, tools: str = "auto", **options) -> Brain:
    """A brain from :class:`kotodama_model.llm.Model`, which has the other options."""
    llm = Model(base_url, model, max_tokens=max_tokens, tools=tools, **options)

    async def brain(images: list[tuple[str, bytes]], prompt: str) -> Reply:
        return await llm([jpeg for _, jpeg in images], prompt)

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
    ap.add_argument("--llm", default="http://127.0.0.1:8000/v1", help="base URL of the model's API")
    ap.add_argument("--api", choices=["auto", *APIS], default="auto",
                    help="what the server speaks; auto: by the address, else OpenAI's chat completions")
    ap.add_argument("--model", required=True, help="served model name")
    ap.add_argument("--tools", choices=["auto", "api", "prompt"], default="auto",
                    help="how the model learns of computer_use: from the server, or in the prompt")
    ap.add_argument("--coords", choices=["auto", "1000", "pixel"], default="auto",
                    help="what the model's coordinates are: 0..1000, or pixels of the image; auto: by its name")
    ap.add_argument("--max-tokens", type=int, default=4096, help="per reply, thinking included")
    ap.add_argument("--reasoning-effort", help="passed on to the server; less thinking acts sooner")
    ap.add_argument("--asr", default="iic/SenseVoiceSmall", help="SenseVoice model id/path; 'none' to disable")
    ap.add_argument("--asr-device", default="cuda:0")
    a = ap.parse_args()

    pixels = uses_pixels(a.model) if a.coords == "auto" else a.coords == "pixel"

    class Agent(VisionAgent):
        pixel_coords = pixels
        brain = staticmethod(
            vllm_brain(a.llm, a.model, a.max_tokens, a.tools, api=a.api,
                       reasoning_effort=a.reasoning_effort, pixel_coords=pixels)
        )
        asr = staticmethod(sensevoice_asr(a.asr, a.asr_device)) if a.asr != "none" else None

    run(Agent, a.host, a.port)
