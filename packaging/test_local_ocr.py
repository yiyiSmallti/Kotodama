#!/usr/bin/env python3
"""Smoke-test the local gateway on synthetic Chinese and English screens with real macOS Vision.

Run from model_server with the Python dev extras installed. Nothing is captured or injected.
"""

import argparse
import asyncio
import inspect
import io
import os
import secrets
import tempfile
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont
from websockets.asyncio.client import connect

from test_collaboration import HOST, check, launch
from test_live_bridge import Client, Frame, Kind, PROTOCOL_VERSION, ROOT, encode

SIZE = {"width": 960, "height": 540}


class LocalClient(Client):
    async def receive(self, expected):
        event = await super().receive(expected)
        # Vision may load language resources on the first request. Accept just
        # this one progress message, never an unexpected action or other reply.
        if event == {"type": "assistant_text", "is_final": True,
                     "text": "正在本机识别画面文字。首次识别可能需要几十秒。"}:
            return await super().receive(expected)
        return event


def sheet(items):
    canvas = Image.new("RGB", (960, 540), "#fbfbff")
    draw = ImageDraw.Draw(canvas)
    font = ImageFont.truetype("/System/Library/Fonts/STHeiti Medium.ttc", 52)
    for x, y, text in items:
        draw.rounded_rectangle((x - 118, y - 56, x + 118, y + 56), 12, fill="#d2e1fc")
        draw.text((x, y), text, "#171d2b", font, anchor="mm")
    out = io.BytesIO()
    canvas.save(out, "JPEG", quality=95)
    return out.getvalue()


async def exercise(c):
    async def show(items):
        c.seq += 1
        await c.ws.send(encode(Kind.VIDEO, Frame(c.seq, 20_000 * c.seq, 960, 540, sheet(items))))

    async def mark(expected):
        response = (await c.expect("annotation"))["annotation"]
        check(response["kind"] == expected, f"Expected {expected}, got {response}")
        return response

    async def answer(phrase):
        text = (await c.expect("assistant_text", is_final=True))["text"]
        check(phrase in text, f"Expected {phrase}, got {text}")
        await c.expect("turn_done")

    async def find(text):
        await c.say(text)
        await mark("clear")
        return await mark("circle")

    async def confirm(x, y):
        question = await c.expect("confirm_action")
        point = question["action"]["at"]
        check(abs(point["x"] - x) < 18 and abs(point["y"] - y) < 18, f"Wrong target {point}")
        return question["action_id"]

    save = (240, 120, "保存")
    copy = (710, 390, "保存")
    single = [save, (710, 390, "Cancel")]
    await show(single)
    first = await find("圈出保存按钮")
    a, b = first["points"]
    check(a["x"] < 240 < b["x"] and a["y"] < 120 < b["y"], "Incorrect OCR box")
    await answer("标出")
    # Vision may take a while to load its language data on the first request.
    # The actual desktop client keeps sending idle frames at 1 fps.
    await show(single)
    await c.say("Highlight Cancel")
    await mark("clear")
    await mark("highlight")
    await answer("标出")

    # Re-evaluate a choice against the current frame and require approval.
    await show([save, copy])
    await c.say("点击“保存”")
    await mark("clear")
    for i in range(1, 3):
        await mark("highlight")
        check((await mark("note"))["text"] == str(i), "Missing disambiguation label")
    await answer("多个")
    await find("第二个")
    selected = await confirm(710, 390)
    # Changing the target during review invalidates even a matching approval.
    await show([save, (710, 390, "删除")])
    await c.send("confirm_reply", action_id=selected, approved=True)
    await answer("变化")

    await find('Click "保存"')
    approved = await confirm(240, 120)
    await c.send("confirm_reply", action_id=approved, approved=True)
    action = await c.expect("action", action_id=approved)
    check(action["action"]["type"] == "click", "Expected a click")
    await c.send("action_result", action_id=approved, status="done", ts_us=0)
    await answer("结果")

    # A click request is converted to a mark in explicit teaching mode.
    await c.say("/teach")
    await c.expect("cancel", reason="mode_change")
    await c.expect("preferences", teaching=True, model_speed="balanced")
    await answer("教学")
    await find("点击保存")
    await answer("未操作")
    await c.say("点击“导出”")
    await mark("clear")
    await answer("匹配")


async def smoke(binary, directory):
    token = secrets.token_hex(32)
    env = dict(PATH=os.environ["PATH"], HOME=str(directory), XDG_CONFIG_HOME=str(directory),
               KOTODAMA_TOKEN=token, RUST_LOG="warn")
    (directory / "smoke.toml").write_text("[gateway]\n", encoding="utf-8")
    options = {"proxy": None} if "proxy" in inspect.signature(connect).parameters else {}
    with launch(binary, directory, env, "--listen", f"{HOST}:0", "--model", "local") as gateway:
        host, port = gateway.expect("listening")["addr"].rsplit(":", 1)
        check(host == HOST, "Expected local gateway")
        async with connect(f"ws://{HOST}:{int(port)}", compression=None, **options,
                           additional_headers={"Authorization": f"Bearer {token}"}) as ws:
            client = LocalClient(ws, timeout=55)
            await client.send("hello", protocol=PROTOCOL_VERSION, stream={
                "geometry": {"screen": SIZE, "stream": SIZE}, "platform": "macos",
                "max_fps": 10, "idle_fps": 1,
            })
            session = (await client.expect("welcome", protocol=PROTOCOL_VERSION))["session_id"]
            gateway.expect("session_started", session_id=session)
            await exercise(client)
        await asyncio.to_thread(gateway.expect, "session_ended", session_id=session)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gateway", type=Path, default=ROOT / "target/debug/kotodama-gateway")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as temp:
        asyncio.run(smoke(args.gateway.resolve(), Path(temp)))
    print("PASS: macOS Vision, Chinese + English, duplicate targets, changed target, approval, teaching")
