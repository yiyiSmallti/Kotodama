#!/usr/bin/env python3
"""Verify packaged, on-device zh-CN dictation with synthetic audio and a loopback chat stub.

From the repository root, with Pillow and websockets >= 13 installed:
python -B packaging/test_mac_speech.py --gateway PATH/TO/kotodama-gateway --require-language
The adjacent kotodama-speech must use an already installed language. No audio is played.
"""

import argparse
import asyncio
import base64
import inspect
import json
import os
import secrets
import subprocess
import sys
import tempfile
import threading
import wave
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

from test_collaboration import HOST, check, launch

LANGUAGE = "zh-CN"
QUESTION = "请告诉我，保存草稿的按钮在哪里？用圈标出来，不要点击。"
STOP = "停手。"
ANSWER = "保存草稿按钮在左边。"
CHAT = "/v1/chat/completions"
RATE = 16_000
CHUNK = RATE * 2 // 50  # 20 ms of mono s16le
VAD_END_MS = 1000  # Keep Tingting's mid-sentence punctuation within a single turn.


def command(args, directory, env, *, required=True):
    result = subprocess.run(args, cwd=directory, env=env, stdin=subprocess.DEVNULL,
                            capture_output=True, text=True, timeout=30)
    if required and result.returncode:
        raise RuntimeError(f"{args[0]} failed ({result.returncode}): {result.stderr or result.stdout}")
    return result


def preflight(binary, directory, env):
    if sys.platform != "darwin":
        return "macOS is required for on-device speech recognition"
    helper = binary.with_name("kotodama-speech")
    check(not helper.is_symlink(), f"Gateway rejects a symlinked speech helper: {helper}")
    for tool in (binary, helper):
        check(tool.is_file() and os.access(tool, os.X_OK), f"Missing executable: {tool}")
        version = command([tool, "--version"], directory, env).stdout.strip()
        check(version, f"Missing version from {tool}")
        print(version, flush=True)
    # Match the gateway's empty helper environment. --check must never install resources.
    probe = command([helper, "--check", LANGUAGE], directory, {}, required=False)
    event = json.loads(probe.stdout)
    if probe.returncode and event.get("event") == "error" and event.get("text") in ("unsupported", "language"):
        return f"kotodama-speech --check {LANGUAGE}: {event['text']} (macOS 26+ and installed zh-CN required)"
    check(probe.returncode == 0 and event.get("event") == "ready"
          and event["text"].lower().startswith("zh"), f"Speech check failed: {event} {probe.stderr}")
    print(f"Local speech ready: {event['text']}", flush=True)
    return None


def synthesize(directory, env, name, text):
    aiff, wav = directory / f"{name}.aiff", directory / f"{name}.wav"
    command(["/usr/bin/say", "-v", "Tingting", "-r", "173", "-o", aiff, text], directory, env)
    command(["/usr/bin/afconvert", "-f", "WAVE", "-d", "LEI16@16000", "-c", "1", aiff, wav],
            directory, env)
    with wave.open(str(wav), "rb") as audio:
        check((audio.getframerate(), audio.getnchannels(), audio.getsampwidth(), audio.getcomptype())
              == (RATE, 1, 2, "NONE"), f"Unexpected PCM format: {audio.getparams()}")
        pcm = audio.readframes(audio.getnframes())
    check(any(pcm), f"Tingting produced silent audio for {name}")
    tail = (VAD_END_MS // 20 + 15) * CHUNK
    return bytes(20 * CHUNK) + pcm + bytes((-len(pcm)) % CHUNK + tail)


class Chat(BaseHTTPRequestHandler):
    """Only the completed question may make one request. Retain no audio payloads."""

    timeout = 5

    def log_message(self, *args):
        pass

    def do_POST(self):
        self.server.paths.append(self.path)
        if self.server.paths != [CHAT] or "Authorization" in self.headers:
            print(f"Unexpected model request: {self.server.paths}", file=sys.stderr, flush=True)
            self.send_error(400)
            return
        raw = self.rfile.read(int(self.headers["Content-Length"]))
        self.server.request_body = json.loads(raw)
        reply = json.dumps({"text": ANSWER, "action": None})
        data = json.dumps({"choices": [{"message": {"role": "assistant", "content": reply},
                                       "finish_reason": "stop"}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def check_request(http, final, jpeg):
    check(http.paths == [CHAT], f"Expected one local chat and no transcription HTTP, got {http.paths}")
    body = http.request_body
    check(body["model"] == "synthetic" and not body["stream"], "Unexpected model request")
    parts = body["messages"][-1]["content"]
    check([p["type"] for p in parts] == ["text", "image_url"], "Expected only text and a synthetic JPEG")
    goal = json.loads(parts[0]["text"])["goal"]
    check(goal == final, f"Chat goal {goal!r} differs from final transcript {final!r}")
    expected = "data:image/jpeg;base64," + base64.b64encode(jpeg).decode("ascii")
    check(parts[1]["image_url"]["url"] == expected, "Chat did not receive the synthetic frame")


async def stream(client, jpeg, pcm):
    from test_live_bridge import Frame, Kind, encode
    from test_local_ocr import SIZE

    loop = asyncio.get_running_loop()
    start = loop.time()
    for i, offset in enumerate(range(0, len(pcm), CHUNK)):
        await asyncio.sleep(max(0, start + i * 0.020 - loop.time()))
        if i % 50 == 0:
            frame = Frame(client.seq + 1, client.seq * 20_000, SIZE["width"], SIZE["height"], jpeg)
            await client.ws.send(encode(Kind.VIDEO, frame))
        await client.audio(pcm[offset:offset + CHUNK], 1)


async def listen(client, phrase):
    started = ended = False
    final = answer = None
    partials = live = marks = 0
    while True:
        event = await client.receive(f"local speech for {phrase!r}")
        kind = event["type"]
        if kind == "vad":
            if event["speaking"]:
                check(not started, f"Speech split into multiple segments: {phrase}")
                started = True
            else:
                check(started and not ended, f"Unmatched VAD end: {event}")
                ended = True
        elif kind == "annotation":
            marks += 1  # Optional local Vision hints and their clear events.
        elif kind == "user_transcript":
            text = event["text"].strip()
            check(started and text and final is None, f"Out-of-order transcript: {event}")
            if event["is_final"]:
                print(f"{phrase!r}: final={text!r}, partials={partials}, live={live}, "
                      f"annotations_before_final={marks}", flush=True)
                check(ended and partials, "Final must follow a partial and VAD end")
                final = text
                words = "".join(text.split())
                if phrase == QUESTION:
                    check(live > 0, "No partial arrived while the question was being spoken")
                    check("保存草稿" in words, f"Missing target in transcript: {text}")
                elif words.rstrip("。！!.,，") != "停手":
                    # Keep recognition quality visible even if the local stop guard succeeds.
                    print(f"WARNING: zh-CN recognized {STOP!r} as {text!r}", flush=True)
            else:
                partials += 1
                live += int(not ended)
        elif kind == "assistant_text":
            check(final and answer is None and event["is_final"], f"Unexpected reply: {event}")
            answer = event["text"]
            expected = ANSWER if phrase == QUESTION else "已停手。"
            check(answer == expected, f"Transcript {final!r}: expected {expected!r}, got {answer!r}")
        elif kind == "turn_done":
            check(answer, f"Turn finished before the answer to {phrase!r}, final={final!r}")
            return final
        else:
            # Reject actions, approval prompts, tool calls, errors and unexpected interruptions.
            raise AssertionError(f"Unexpected event during {phrase!r}: {event}")


async def exercise(client, http, jpeg, clips):
    for phrase, pcm in clips:
        # Receive concurrently so a live partial cannot be mistaken for a post-VAD result.
        tasks = [asyncio.create_task(stream(client, jpeg, pcm)), asyncio.create_task(listen(client, phrase))]
        try:
            _, final = await asyncio.wait_for(asyncio.gather(*tasks), len(pcm) / (RATE * 2) + 20)
        finally:
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)
        # Include any late action or duplicate transcript queued before the last silence.
        await client.send("ping", ts_us=client.seq * 20_000)
        await client.expect("pong", ts_us=client.seq * 20_000)
        if phrase == QUESTION:
            check_request(http, final, jpeg)
        else:
            check(http.paths == [CHAT], f"Stop {final!r} reached the model: {http.paths}")


async def smoke(binary, directory, env, http, clips):
    from websockets.asyncio.client import connect
    from test_live_bridge import Client, PROTOCOL_VERSION
    from test_local_ocr import SIZE, sheet

    jpeg = sheet([(260, 230, "保存草稿"), (710, 230, "取消")])
    token = secrets.token_urlsafe(32)
    (directory / "smoke.toml").write_text("[gateway]\n", encoding="utf-8")
    options = {"proxy": None} if "proxy" in inspect.signature(connect).parameters else {}
    with launch(binary, directory, dict(env, KOTODAMA_TOKEN=token, RUST_LOG="warn"),
                "--listen", f"{HOST}:0", "--model", "direct", "--speech-language", LANGUAGE,
                "--api-base", f"http://{HOST}:{http.server_port}/v1", "--api-model", "synthetic",
                "--vad-end-ms", str(VAD_END_MS)) as gateway:
        host, port = gateway.expect("listening")["addr"].rsplit(":", 1)
        check(host == HOST, "Expected an IPv4 loopback gateway")
        async with connect(f"ws://{HOST}:{int(port)}", compression=None, **options,
                           additional_headers={"Authorization": f"Bearer {token}"}) as ws:
            client = Client(ws, timeout=15)
            await client.send("hello", protocol=PROTOCOL_VERSION, stream={
                "geometry": {"screen": SIZE, "stream": SIZE}, "platform": "macos",
                "max_fps": 10, "idle_fps": 1, "audio": {"sample_rate": RATE, "channels": 1},
            })
            session = (await client.expect("welcome", protocol=PROTOCOL_VERSION))["session_id"]
            gateway.expect("session_started", session_id=session)
            await exercise(client, http, jpeg, clips)
        await asyncio.to_thread(gateway.expect, "session_ended", session_id=session)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--gateway", type=Path, required=True)
    parser.add_argument("--require-language", action="store_true",
                        help="fail instead of skipping when installed zh-CN dictation is unavailable")
    args = parser.parse_args()
    binary = args.gateway.resolve()
    with tempfile.TemporaryDirectory(prefix="kotodama-speech-") as temp:
        directory = Path(temp)
        env = dict(PATH="/usr/bin:/bin", HOME=temp, TMPDIR=temp, XDG_CONFIG_HOME=temp)
        unavailable = preflight(binary, directory, env)
        if unavailable:
            if args.require_language:
                raise SystemExit(f"FAIL: {unavailable}")
            print(f"SKIP: {unavailable}")
            return
        clips = [(text, synthesize(directory, env, name, text))
                 for name, text in (("question", QUESTION), ("stop", STOP))]
        with HTTPServer((HOST, 0), Chat) as http:
            http.paths = []
            worker = threading.Thread(target=http.serve_forever, daemon=True)
            worker.start()
            try:
                asyncio.run(smoke(binary, directory, env, http, clips))
            finally:
                http.shutdown()
                worker.join()
            check(http.paths == [CHAT], f"Unexpected HTTP requests: {http.paths}")
    print("PASS: local zh-CN partials and finals, one chat, local stop, no audio upload or actions")


if __name__ == "__main__":
    main()
