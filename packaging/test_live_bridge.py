#!/usr/bin/env python3
"""Exercise the Rust gateway and SenseVoice bridge on loopback with synthetic media.

From model_server, with websockets and Pillow installed, run
python ../packaging/test_live_bridge.py --gateway ../target/debug/kotodama-gateway
Add --check-speech-stop to also stop mid-utterance and check the next turn.
"""

import argparse
import asyncio
import inspect
import io
import json
import os
import runpy
import secrets
import struct
import sys
import tempfile
from pathlib import Path
from unittest.mock import patch

from PIL import Image, ImageDraw
from websockets.asyncio.client import connect

from test_collaboration import HOST, check, launch

ROOT = Path(__file__).resolve().parents[1]
MODEL_SERVER = ROOT / "model_server"
sys.path.insert(0, str(MODEL_SERVER))  # prefer this checkout over an installed wheel

import kotodama_model  # noqa: E402
from kotodama_model import Audio, Frame, Kind, PROTOCOL_VERSION, encode, llm, server  # noqa: E402
from kotodama_model.computer_use import Call, Reply  # noqa: E402
from kotodama_model.live import STRIDE  # noqa: E402

SIZE = {"width": 320, "height": 180}
TIMEOUT = 5
VAD_END_MS = 100
SEARCH = "帮我指出搜索框"
WHERE = SEARCH + "在哪里"
CORRECTION = "不对，帮我圈出右边的筛选按钮"
EXPLANATION = "蓝色按钮就是筛选。"
MOVE = "请把鼠标移到搜索框"


def screen(color):
    image = Image.new("RGB", (SIZE["width"], SIZE["height"]), "white")
    draw = ImageDraw.Draw(image)
    draw.rectangle((32, 72, 128, 108), fill="gray")
    draw.rectangle((208, 72, 272, 108), fill=color)
    out = io.BytesIO()
    image.save(out, "JPEG")
    return out.getvalue()


def tone(level):
    # 20 ms at 16 kHz, mono s16le. Each amplitude stands for a different phrase.
    return (struct.pack("<h", level) * 8 + struct.pack("<h", -level) * 8) * 20


SILENCE = tone(0)
PCM = {SEARCH: tone(5000), WHERE: tone(6000), CORRECTION: tone(7000), MOVE: tone(8000)}
SPEECH = {packet: text for text, packet in PCM.items()}


def asr(pcm):
    # Decode the most recent voiced packet, even with VAD pre-roll and trailing silence.
    for end in range(len(pcm), 0, -len(SILENCE)):
        packet = pcm[end - len(SILENCE):end]
        if packet != SILENCE:
            return SPEECH[packet]
    return ""


class Vision:
    """Hold each fake inference until the client has checked its frame and prompt."""

    def __init__(self):
        self.calls = asyncio.Queue()

    async def __call__(self, images, prompt):
        answer = asyncio.get_running_loop().create_future()
        self.calls.put_nowait((images, prompt, answer))
        return await answer

    async def request(self, label, jpeg, *phrases, absent=()):
        try:
            images, prompt, answer = await asyncio.wait_for(self.calls.get(), TIMEOUT)
        except asyncio.TimeoutError:
            raise TimeoutError(f"Missing {label} inference for {phrases}") from None
        check(images == [(label, jpeg)], f"Expected the current JPEG for {label}")
        check(all(s in prompt for s in phrases), f"Missing {phrases} in prompt: {prompt}")
        check(not any(s in prompt for s in absent), f"Stale context in prompt: {prompt}")
        return answer


def live_agent(vision):
    # Capture the actual CLI's Agent before run() starts a second event loop.
    # Disable model loading and replace both inference functions before serving.
    argv = [str(MODEL_SERVER / "examples" / "vllm_sensevoice.py"), "--model", "synthetic",
            "--asr", "none", "--coords", "1000", "--stream-speech", "--early-move", "--live-vision"]
    with patch.object(sys, "argv", argv), patch.object(kotodama_model, "run") as run, patch.object(llm, "Model"):
        runpy.run_path(argv[0], run_name="__main__")
    agent, *_ = run.call_args.args
    agent.asr = staticmethod(asr)
    agent.brain = staticmethod(vision)
    agent.glance = None
    return agent


class Client:
    def __init__(self, ws, timeout=TIMEOUT):
        self.ws = ws
        self.seq = 0
        self.timeout = timeout

    async def send(self, kind, **fields):
        await self.ws.send(json.dumps({"type": kind, **fields}))

    async def receive(self, expected):
        loop = asyncio.get_running_loop()
        deadline = loop.time() + self.timeout
        while True:
            try:
                event = json.loads(await asyncio.wait_for(self.ws.recv(), deadline - loop.time()))
            except asyncio.TimeoutError:
                raise TimeoutError(f"Missing gateway event {expected}") from None
            if event["type"] == "usage" and not event["paused"]:
                continue
            return event

    async def expect(self, kind, **fields):
        # Never skip an unexpected action, stale answer or early turn boundary.
        expected = {"type": kind, **fields}
        event = await self.receive(expected)
        check(expected.items() <= event.items(), f"Expected {expected}, got {event}")
        return event

    async def show(self, seq, jpeg):
        frame = Frame(seq, self.seq * 20_000, SIZE["width"], SIZE["height"], jpeg)
        await self.ws.send(encode(Kind.VIDEO, frame))

    async def audio(self, packet, count):
        for _ in range(count):
            chunk = Audio(self.seq, self.seq * 20_000, 16000, 1, packet)
            await self.ws.send(encode(Kind.AUDIO_IN, chunk))
            self.seq += 1

    async def phrase(self, text, *, start=False, repeat=False):
        packet = PCM[text]
        if start:
            await self.audio(packet, 3)  # 60 ms opens the gateway VAD
            await self.expect("vad", speaking=True)
        await self.audio(packet, STRIDE // len(packet))
        if not repeat:
            await self.expect("user_transcript", text=text, is_final=False)

    async def finish(self, text):
        await self.audio(SILENCE, VAD_END_MS // 20)
        await self.expect("vad", speaking=False)
        await self.expect("user_transcript", text=text, is_final=True)

    async def say(self, text):
        await self.send("user_text", ts_us=self.seq * 20_000, text=text)

    async def stop(self, pending, *, speaking=False):
        await self.send("stop", ts_us=self.seq * 20_000)
        expected = {"cancel": {"action_ids": [], "reason": "user_stop"}}
        if speaking:
            # The gateway may close VAD immediately or when the silence reaches it.
            await self.audio(SILENCE, VAD_END_MS // 20)
            expected["vad"] = {"speaking": False}
        while expected:
            event = await self.receive(expected)
            fields = expected.pop(event["type"], None)
            check(fields and fields.items() <= event.items(), f"Unexpected event during stop: {event}")
        await asyncio.wait({pending}, timeout=TIMEOUT)
        check(pending.cancelled(), "Stopped inference is still running")


async def guidance(client, vision, current):
    first = screen("white")
    await client.show(1, first)
    await client.phrase(SEARCH, start=True)
    await client.phrase(WHERE)
    # Change the screen during inference. Only the replacement may reach the client.
    old = await vision.request("preview", first, SEARCH, "annotate", absent=[WHERE])
    await client.show(2, current)
    preview = await vision.request("preview", current, SEARCH, "annotate")
    check(old.cancelled(), "Old frame inference was not cancelled")
    target = {"kind": "point", "points": [[250, 500]]}
    preview.set_result(Reply(calls=[Call("annotate", {"annotation": target})]))
    point = (await client.expect("annotation"))["annotation"]
    check(point["kind"] == "point" and point["points"] == [{"x": 80, "y": 90}]
          and point["id"] and point["ttl_ms"] > 0, f"Bad speech preview: {point}")

    # Correct the target in the same utterance, still before sending any silence.
    await client.audio(PCM[CORRECTION], STRIDE // len(SILENCE))
    await client.expect("annotation", annotation={"kind": "clear", "id": point["id"], "ttl_ms": 0})
    await client.expect("user_transcript", text=CORRECTION, is_final=False)
    await client.finish(CORRECTION)
    answer = await vision.request("screen", current, CORRECTION, "annotate", absent=[SEARCH])
    mark = {"kind": "circle", "points": [[650, 400], [850, 600]], "id": "filter", "ttl_ms": 3000}
    answer.set_result(Reply(EXPLANATION, [Call("annotate", {"annotation": mark})]))
    await client.expect("annotation", annotation={**mark, "points": [{"x": 208, "y": 72}, {"x": 272, "y": 108}]})
    await client.expect("assistant_text", text=EXPLANATION, is_final=True)
    await client.expect("turn_done")

    follow = "那它左边那个呢？"
    await client.say(follow)
    answer = await vision.request("screen", current, CORRECTION, EXPLANATION, follow, absent=[SEARCH])
    # Teaching must turn even a click into a harmless pointer.
    answer.set_result(Reply("左边是搜索框。", [Call("left_click", {"coordinate": [250, 500]})]))
    await client.expect("annotation", annotation={"kind": "point", "points": point["points"], "ttl_ms": 0})
    await client.expect("assistant_text", text="左边是搜索框。", is_final=True)
    await client.expect("turn_done")


async def movement(client, vision, current, check_speech_stop):
    await client.say("/act")
    await client.expect("cancel", reason="mode_change")
    await client.expect("preferences", teaching=False, model_speed="balanced")
    await client.expect("assistant_text", is_final=True)
    await client.expect("turn_done")
    await client.phrase(MOVE, start=True)
    await client.phrase(MOVE, repeat=True)
    move = await vision.request("preview", current, MOVE, "mouse_move")
    move.set_result(Reply(calls=[Call("mouse_move", {"coordinate": [250, 500]})]))
    action = await client.expect("action", frame_seq=2, action={"type": "mouse_move", "to": {"x": 80, "y": 90}})
    await client.send("action_result", action_id=action["action_id"], status="done", ts_us=client.seq * 20_000)
    await client.finish(MOVE)
    await client.expect("turn_done")  # no replay of the acknowledged move

    follow = "然后呢？"
    await client.say(follow)
    pending = await vision.request("screen", current, MOVE, follow, absent=[CORRECTION])
    await client.stop(pending)
    if check_speech_stop:
        await client.phrase(MOVE, start=True)
        await client.phrase(MOVE, repeat=True)
        pending = await vision.request("preview", current, MOVE, "mouse_move")
        await client.stop(pending, speaking=True)

    # Stopping should leave both peers idle. A spurious new_user_text cancel
    # here means the gateway still considers the discarded speech a live turn.
    await client.say("现在能看到什么？")
    answer = await vision.request("screen", current, "现在能看到什么？", absent=[MOVE])
    answer.set_result(Reply("搜索框和筛选按钮。"))
    await client.expect("assistant_text", text="搜索框和筛选按钮。", is_final=True)
    await client.expect("turn_done")
    check(vision.calls.empty(), "Unexpected extra inference")


async def smoke(binary, directory, check_speech_stop):
    vision = Vision()
    token = secrets.token_hex(32)
    env = {k: os.environ[k] for k in ("SYSTEMROOT", "PATH") if k in os.environ}
    env.update(HOME=str(directory), USERPROFILE=str(directory), XDG_CONFIG_HOME=str(directory),
               KOTODAMA_TOKEN=token, RUST_LOG="warn")
    (directory / "smoke.toml").write_text("[gateway]\n", encoding="utf-8")
    # websockets 15+ consults system proxies by default.
    options = {"proxy": None} if "proxy" in inspect.signature(connect).parameters else {}
    async with server(live_agent(vision), HOST, 0) as model:
        url = f"ws://{HOST}:{model.sockets[0].getsockname()[1]}"
        with launch(binary, directory, env, "--listen", f"{HOST}:0", "--model", url,
                    "--teaching", "--vad-end-ms", str(VAD_END_MS)) as gateway:
            host, port = gateway.expect("listening")["addr"].rsplit(":", 1)
            check(host == HOST, "Gateway must listen on IPv4 loopback")
            async with connect(f"ws://{HOST}:{int(port)}", compression=None, **options,
                               additional_headers={"Authorization": f"Bearer {token}"}) as ws:
                client = Client(ws)
                await client.send("hello", protocol=PROTOCOL_VERSION, stream={
                    "geometry": {"screen": SIZE, "stream": SIZE}, "platform": "synthetic",
                    "max_fps": 10, "idle_fps": 1, "audio": {"sample_rate": 16000, "channels": 1},
                })
                session = (await client.expect("welcome", protocol=PROTOCOL_VERSION))["session_id"]
                gateway.expect("session_started", session_id=session)
                current = screen("blue")
                await guidance(client, vision, current)
                await movement(client, vision, current, check_speech_stop)
            await asyncio.to_thread(gateway.expect, "session_ended", session_id=session)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    name = "kotodama-gateway.exe" if os.name == "nt" else "kotodama-gateway"
    parser.add_argument("--gateway", type=Path, default=ROOT / "target" / "debug" / name)
    parser.add_argument("--check-speech-stop", action="store_true", help="also stop during a live speech preview")
    args = parser.parse_args()
    binary = args.gateway.resolve()
    if not binary.is_file():
        parser.error(f"Missing prebuilt gateway: {binary}")
    with tempfile.TemporaryDirectory(prefix="kotodama-live-") as temp:
        asyncio.run(smoke(binary, Path(temp), args.check_speech_stop))
    print("PASS: VAD, partial speech, live frames, correction, teaching, follow-up, early move, stop and recovery")


if __name__ == "__main__":
    main()
