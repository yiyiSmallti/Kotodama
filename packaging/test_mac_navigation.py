#!/usr/bin/env python3
"""Mac speech-first navigation and transient-frame tests, with no real input.

Run from the checkout with Pillow, websockets, and installed zh-CN dictation.
Use --gateway PATH. By default the model is an isolated HTTP fixture.
--live forwards only the checked synthetic requests to local Magpie 5.3 Flash.
"""

import argparse
import array
import asyncio
import base64
import inspect
import io
import json
import secrets
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont
from websockets.asyncio.client import connect

from test_collaboration import HOST, check, launch
from test_live_bridge import Audio, Client, Frame, Kind, PROTOCOL_VERSION, encode
from test_mac_journey import CHAT, MODEL, magpie
from test_mac_speech import CHUNK, LANGUAGE, RATE, preflight, synthesize

SIZE = {"width": 1280, "height": 720}
SAY = {
    "details": "请点击详情按钮，然后告诉我当前页面的标题。",
    "scroll": "请向下滚动一屏，然后告诉我屏幕上的页码。",
    "open": "请打开计算器，然后告诉我当前窗口的标题。",
    "tab": "请切换到下一个标签页，然后告诉我当前页面的页码。",
    "negative": "请不要点击预览按钮，只告诉我页面标题。",
}
QUESTION = "刚才右上角的提示是什么？"


def board(title="文件浏览", page="71", notice=""):
    image = Image.new("RGB", (1280, 720), "#f0f4f9")
    draw = ImageDraw.Draw(image)

    def label(point, text, size, color, anchor="mm"):
        font = ImageFont.truetype("/System/Library/Fonts/STHeiti Medium.ttc", size)
        draw.text(point, text, color, font, anchor=anchor)

    draw.rounded_rectangle((42, 34, 1238, 686), 20, fill="white", outline="#cedbe7", width=2)
    label((100, 100), title, 39, "#213950", "lm")
    draw.line((90, 159, 1190, 159), fill="#cfdae5", width=2)
    draw.rounded_rectangle((90, 204, 1190, 432), 14, fill="#e9f0fd")
    label((640, 310), f"第 {page} 页", 62, "#16457d")
    for name, x in (("预览", 306), ("详情", 640), ("目录", 974)):
        draw.rounded_rectangle((x-126, 505, x+126, 604), 12, fill="#305972", outline="#1b3b60", width=2)
        label((x, 554), name, 46, "white")
    if notice:
        draw.rounded_rectangle((680, 52, 1200, 208), 20, fill="#173f50")
        label((940, 130), notice, 42, "white")
    out = io.BytesIO()
    image.save(out, "JPEG", quality=85, subsampling=0)
    return out.getvalue()


class Chat(BaseHTTPRequestHandler):
    timeout = 10

    def log_message(self, *args):
        pass

    def do_GET(self):
        # Ignore unrelated port checks. Only the nonce-bound POST can call the model.
        self.close_connection = True

    do_HEAD = do_GET

    def do_POST(self):
        if self.client_address[0] != HOST or self.path != "/" + self.server.nonce + CHAT:
            self.close_connection = True
            return
        case = self.server.case
        try:
            check(case.expected and not case.called, "unexpected model request")
            check(self.headers.get_content_type() == "application/json"
                  and len(self.headers.get_all("Content-Length") or []) == 1
                  and not any(k in self.headers for k in ("Authorization", "Proxy-Authorization", "Cookie",
                                                        "Content-Encoding", "Transfer-Encoding")),
                  "unexpected request headers")
            case.called = True
            size = int(self.headers["Content-Length"])
            check(0 < size < 1_048_576, "unexpected request size")
            raw = self.rfile.read(size)
            body = json.loads(raw)
            check(body["model"] == MODEL and body["stream"] is False, "unexpected model options")
            system, user = body["messages"]
            check(system["role"] == "system" and user["role"] == "user", "unexpected roles")
            parts = user["content"]
            check(parts[0]["type"] == "text", "missing task")
            photos = [{"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,"
                       + base64.b64encode(image).decode()}} for image in case.expected]
            goal = json.loads(parts[0]["text"])["goal"]
            if case.name == "notice":
                check([p["type"] for p in parts] == ["text", "text", "image_url", "text", "image_url"]
                      and "HISTORICAL" in parts[1]["text"] and "CURRENT" in parts[3]["text"],
                      "recall lost the historical/current image labels")
                images = [parts[2], parts[4]]
            else:
                images = parts[1:]
            check(images == photos, f"{case.name}: stale or unexpected image, goal {goal!r}, "
                  f"action sent {case.acted}, transcript {case.stats.get('transcript')!r}")
            if case.needs_action:
                check(case.acted and not any(k in goal for k in ("切换", "打开", "点击", "滚动")),
                      "first action reached the model or was about to repeat")
            if case.name == "notice":
                check(goal == QUESTION, "wrong recall question")
            if self.server.live:
                data = magpie(raw, case.stats)
            else:
                content = json.dumps({"text": "已核对画面。"})
                data = json.dumps({"choices": [{"message": {"content": content},
                                                 "finish_reason": "stop"}]}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except Exception as exc:
            case.error = exc
            self.close_connection = True


def last_voiced(pcm):
    for n in reversed(range(0, len(pcm), CHUNK)):
        samples = array.array("h", pcm[n:n+CHUNK])
        if sum(v*v for v in samples) > len(samples) * 180**2:
            return (n+CHUNK) / (RATE*2)
    raise AssertionError("silent test input")


class Case:
    def __init__(self, client, name, audio):
        self.client, self.name, self.audio = client, name, audio
        self.start = time.monotonic()
        self.before = self.current = board()
        self.after = board("计算器" if name == "open" else "海边漫步", "82")
        self.needs_action = name in SAY and name != "negative"
        self.seq = 0
        self.acted = self.called = False
        self.error = None
        self.stats = {"case": name}
        if audio:
            self.expected = [self.after if self.needs_action else self.before]
        else:
            self.flash = board(notice="蓝莓派已烤好" if name == "notice" else "验证码 135790")
            self.expected = [self.flash, self.before] if name == "notice" else []

    def ts(self):
        return int(1_000_000 * (time.monotonic() - self.start))

    async def video(self):
        self.seq += 1
        frame = Frame(self.seq, self.ts(), 1280, 720, self.current)
        await self.client.ws.send(encode(Kind.VIDEO, frame))

    async def refresh(self):
        while True:
            await self.video()
            await asyncio.sleep(.125)

    async def input(self):
        await asyncio.sleep(.6)
        if self.audio:
            self.speech_at = time.monotonic()
            for seq, pos in enumerate(range(0, len(self.audio), CHUNK), 1):
                await asyncio.sleep(max(0, self.speech_at + (seq-1)*.02 - time.monotonic()))
                chunk = Audio(seq, self.ts(), RATE, 1, self.audio[pos:pos+CHUNK])
                await self.client.ws.send(encode(Kind.AUDIO_IN, chunk))
        else:
            self.current = self.flash
            await self.video()
            await asyncio.sleep(.56)
            self.current = self.before
            await self.video()
            await asyncio.sleep(.54)
            await self.client.send("user_text", text=QUESTION, ts_us=self.ts())

    async def acknowledge(self, event):
        now = time.monotonic()
        check(self.needs_action and not self.acted and event.get("strict_frame")
              and 0 < event["frame_seq"] <= self.seq, "duplicate or unguarded action")
        action = event["action"]
        if self.name == "details":
            check(action["type"] == "click" and action.get("count", 1) == 1
                  and action.get("button", "left") == "left" and not action.get("modifiers")
                  and 514 <= action["at"]["x"] <= 766 and 505 <= action["at"]["y"] <= 604,
                  "wrong navigation button")
        elif self.name == "open":
            check(action == {"type": "launch_app", "app": "calculator"}, "wrong application")
        elif self.name == "tab":
            check(action == {"type": "key", "combo": "super+shift+]", "repeat": 1}, "wrong tab")
        else:
            check(action == {"type": "scroll", "direction": "down", "amount": 3,
                             "at": {"x": 640, "y": 360}}, "wrong scroll")
        remaining = self.speech_at + last_voiced(self.audio) - now
        check(remaining > 0 and not self.called, "first action did not precede the speech end")
        self.stats["lead_ms"] = round(remaining*1000, 2)
        self.acted, self.current = True, self.after
        await self.client.send("action_result", action_id=event["action_id"], status="done",
                               ts_us=self.ts(), after_frame_seq=self.seq+1)
        await self.video()

    async def run(self):
        tasks = [asyncio.create_task(self.refresh()), asyncio.create_task(self.input())]
        finals = []
        try:
            while True:
                event = await self.client.receive("navigation or answer")
                if self.error:
                    raise self.error
                kind = event["type"]
                if kind == "action":
                    await self.acknowledge(event)
                elif kind == "user_transcript" and event["is_final"]:
                    self.stats["transcript"] = event["text"]
                elif kind == "assistant_text" and event["is_final"]:
                    finals.append(event["text"])
                elif kind == "turn_done":
                    break
                elif kind == "annotation" and self.audio:
                    # An answer may point out a title or page number on the new frame.
                    # Recall cases never allow a mark. Before the answer, only a
                    # temporary preview or its dismissal is allowed.
                    mark = event["annotation"]["kind"]
                    check(mark in ("highlight", "clear") or
                          (self.called and self.acted and mark in ("circle", "point", "arrow", "note")),
                          f"unexpected mark on {self.name}: {mark}")
                    self.stats["marks"] = self.stats.get("marks", 0) + 1
                else:
                    check(kind in ("vad", "token_usage", "assistant_text", "user_transcript"),
                          f"unexpected gateway event {event}")
            check(self.acted == self.needs_action and self.called == bool(self.expected)
                  and len(finals) == 1 and finals[0].strip(), "missing answer, action or observation")
            check(not self.audio or "transcript" in self.stats, "speech was not transcribed")
            self.stats.update(calls=int(self.called), actions=int(self.acted), answer=finals[0])
            print(json.dumps(self.stats, ensure_ascii=False), flush=True)
        finally:
            for task in tasks:
                task.cancel()
            for result in await asyncio.gather(*tasks, return_exceptions=True):
                if isinstance(result, Exception):
                    raise result


async def run(binary, directory, env, http, cases):
    token = secrets.token_hex(32)
    options = {"proxy": None} if "proxy" in inspect.signature(connect).parameters else {}
    (directory / "smoke.toml").write_text("[gateway]\n", encoding="utf-8")
    with launch(binary, directory, dict(env, KOTODAMA_TOKEN=token, RUST_LOG="error"), "--listen", HOST+":0", "--model", "direct",
                "--api-base", f"http://{HOST}:{http.server_port}/{http.nonce}/v1", "--api-model", MODEL,
                "--speech-language", LANGUAGE, "--model-speed", "balanced",
                "--early-navigation", "--early-scroll", "--visual-recall") as gateway:
        host, port = gateway.expect("listening")["addr"].rsplit(":", 1)
        check(host == HOST, "expected local gateway")
        for name, pcm in cases.items():
            async with connect(f"ws://{HOST}:{int(port)}", compression=None, **options,
                               additional_headers={"Authorization": f"Bearer {token}"}) as ws:
                client = Client(ws, timeout=100)
                await client.send("hello", protocol=PROTOCOL_VERSION, strict_frame=True, audio_routes=True, stream={
                    "geometry": {"screen": SIZE, "stream": SIZE}, "platform": "macos",
                    "max_fps": 8, "idle_fps": 1, "audio": {"sample_rate": RATE, "channels": 1},
                })
                info = await client.expect("welcome", strict_frame=True)
                gateway.expect("session_started", session_id=info["session_id"])
                http.case = Case(client, name, pcm)
                await asyncio.wait_for(http.case.run(), 110)
            await asyncio.to_thread(gateway.expect, "session_ended", session_id=info["session_id"])


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--gateway", type=Path, required=True)
    parser.add_argument("--live", action="store_true", help="send synthetic questions to Magpie, may incur charges")
    args = parser.parse_args()
    binary = args.gateway.resolve()
    with tempfile.TemporaryDirectory(prefix="kt-navigation-") as root:
        directory = Path(root)
        env = dict(PATH="/usr/bin:/bin", HOME=root, TMPDIR=root, XDG_CONFIG_HOME=root)
        unavailable = preflight(binary, directory, env)
        if unavailable:
            raise SystemExit(unavailable)
        # The helper includes 400 ms of leading silence. Keep 140 ms here
        # so that the timing resembles a microphone that is already on.
        cases = {k: synthesize(directory, env, k, text)[13*CHUNK:] for k, text in SAY.items()}
        cases.update(notice=None, private=None)
        with HTTPServer((HOST, 0), Chat) as http:
            http.nonce = secrets.token_urlsafe(24)
            http.live = args.live
            worker = threading.Thread(target=http.serve_forever, daemon=True)
            worker.start()
            try:
                asyncio.run(run(binary, directory, env, http, cases))
            finally:
                http.shutdown()
                worker.join()
    print(f"PASS {len(cases)} cases. Model: {'Magpie ' + MODEL if args.live else 'local stub'}.")


if __name__ == "__main__":
    main()
