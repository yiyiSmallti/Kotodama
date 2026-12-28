#!/usr/bin/env python3
"""Verify packaged, on-device zh-CN dictation with synthetic audio and a loopback chat stub.

From the repository root, with Pillow and websockets >= 13 installed:
python -B packaging/test_mac_speech.py --gateway PATH/TO/kotodama-gateway --require-language
Add --require-preview to check a delayed Vision highlight handoff and interrupt a spoken reply.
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
import time
import wave
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

from test_collaboration import HOST, check, launch

LANGUAGE = "zh-CN"
QUESTION = "请告诉我，保存草稿的按钮在哪里？用圈标出来，不要点击。"
WARM_QUESTION = "请找到保存草稿的按钮，告诉我它在屏幕上的具体位置。"
PREVIEW_ID = "kotodama-speech-preview"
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
    """Allow one loopback chat per question and none for stop or transcription."""

    timeout = 5

    def log_message(self, *args):
        pass

    def do_POST(self):
        self.server.paths.append(self.path)
        if self.server.paths != self.server.expected_paths or "Authorization" in self.headers:
            print(f"Unexpected model request: {self.server.paths}", file=sys.stderr, flush=True)
            self.send_error(400)
            return
        raw = self.rfile.read(int(self.headers["Content-Length"]))
        self.server.request_body = json.loads(raw)
        if len(self.server.paths) > 1:
            time.sleep(3.2)  # Longer than a preview TTL. The same image stays on screen.
        reply = json.dumps({"text": ANSWER, "action": None})
        data = json.dumps({"choices": [{"message": {"role": "assistant", "content": reply},
                                       "finish_reason": "stop"}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def check_request(http, final, jpeg):
    check(http.paths == http.expected_paths, f"Expected one local chat per question, got {http.paths}")
    body = http.request_body
    check(body["model"] == "synthetic" and not body["stream"], "Unexpected model request")
    parts = body["messages"][-1]["content"]
    check([p["type"] for p in parts] == ["text", "image_url"], "Expected only text and a synthetic JPEG")
    goal = json.loads(parts[0]["text"])["goal"]
    check(goal == final, f"Chat goal {goal!r} differs from final transcript {final!r}")
    expected = "data:image/jpeg;base64," + base64.b64encode(jpeg).decode("ascii")
    check(parts[1]["image_url"]["url"] == expected, "Chat did not receive the synthetic frame")


async def stream(client, jpeg, pcm, wait_for_vad, listening, interrupt, stop_audio):
    from test_live_bridge import Frame, Kind, encode
    from test_local_ocr import SIZE

    loop = asyncio.get_running_loop()
    start = loop.time()
    i = offset = 0
    while offset < len(pcm) or not listening.done():
        await asyncio.sleep(max(0, start + i * 0.020 - loop.time()))
        # Keep sending fresh frames and continuous input during the answer.
        if i % 50 == 0 and (wait_for_vad is None or wait_for_vad.is_set()):
            frame = Frame(client.seq + 1, client.seq * 20_000, SIZE["width"], SIZE["height"], jpeg)
            await client.ws.send(encode(Kind.VIDEO, frame))
        if interrupt.is_set() and stop_audio:
            pcm, offset, stop_audio = stop_audio, 0, None
        await client.audio(pcm[offset:offset + CHUNK] or bytes(CHUNK), 1)
        offset += CHUNK
        i += 1


def check_highlight(mark, target):
    check(mark["kind"] == "highlight" and mark["ttl_ms"] > 0 and not mark.get("text")
          and len(mark.get("points", [])) == 2, f"Invalid temporary highlight: {mark}")
    a, b = mark["points"]
    x, y = target
    # Allow 20 px of Vision padding around the 236 x 112 synthetic button.
    check(x - 138 <= a["x"] < x < b["x"] <= x + 138 and y - 76 <= a["y"] < y < b["y"] <= y + 76,
          f"Highlight missed the button at {target}: {mark}")


async def listen(client, phrase, target, started, interrupt):
    from kotodama_model import Kind, decode

    ended = False
    final = answer = None
    warm = phrase == WARM_QUESTION
    interrupted_question = None
    expires = final_at = 0
    audio_packets = 0
    voiced = False
    partials = live = highlights = clears = 0
    visible = False
    latest = ""
    while True:
        raw = await asyncio.wait_for(client.ws.recv(), client.timeout)
        now = asyncio.get_running_loop().time()
        if warm and visible and ended:
            check(now < expires, "Warm highlight expired before the replacement arrived")
        if isinstance(raw, bytes):
            packet = decode(raw)
            check(packet.kind == Kind.AUDIO_OUT and phrase != STOP and answer == ANSWER,
                  "Unexpected audio or speech before the approved answer")
            audio = packet.body
            check(audio.channels == 1 and 0 < audio.duration_s <= 0.041, "Bad speech framing")
            audio_packets += 1
            voiced |= any(audio.pcm)
            if warm and voiced and audio_packets >= 6:
                interrupt.set()
            continue
        event = json.loads(raw)
        if event["type"] == "usage" and not event["paused"]:
            continue
        kind = event["type"]
        if kind == "vad":
            if event["speaking"] and warm and interrupt.is_set():
                check(final and answer and ended, "Barge-in before the answer")
                await client.expect("cancel", action_ids=[], reason="barge_in")
                print(f"Interrupted local speech after {audio_packets} packets, highlights={highlights}", flush=True)
                # From this point any PCM, even if delayed until after the
                # next VAD end, is stale. Only one turn_done may arrive.
                interrupted_question, phrase, warm = final, STOP, False
                ended = False
                final = answer = None
                partials = live = highlights = clears = 0
            elif event["speaking"]:
                check(not started.is_set(), f"Speech split into multiple segments: {phrase}")
                started.set()
            else:
                check(started.is_set() and not ended, f"Unmatched VAD end: {event}")
                ended = True
                if warm:
                    check("保存草稿" in latest and visible,
                          f"Missing warm preview at VAD end: partial={latest!r}, highlights={highlights}, clears={clears}")
        elif kind == "annotation":
            mark = event["annotation"]
            if phrase == STOP:
                # The local stop command clears all overlays after its final transcript.
                check(final and answer is None and mark == {"kind": "clear", "ttl_ms": 0},
                      f"Unexpected stop annotation: {mark}")
                continue
            check(started.is_set() and answer is None and mark.get("id") == PREVIEW_ID,
                  f"Unexpected speech annotation: {mark}")
            if mark["kind"] == "clear":
                check(visible and mark == {"kind": "clear", "id": PREVIEW_ID, "ttl_ms": 0},
                      f"Invalid or unmatched preview clear: {mark}")
                if warm and ended:
                    check(final and now - final_at >= 3.0, "Warm highlight vanished during model wait")
                visible = False
                clears += 1
            else:
                check_highlight(mark, target)
                expires = now + mark["ttl_ms"] / 1000
                visible = True  # Same-ID refreshes replace the current highlight.
                highlights += 1
        elif kind == "user_transcript":
            text = event["text"].strip()
            check(started.is_set() and text and final is None, f"Out-of-order transcript: {event}")
            words = "".join(text.split())
            if event["is_final"]:
                print(f"{phrase!r}: final={text!r}, partials={partials}, live={live}, "
                      f"highlights={highlights}, clears={clears}", flush=True)
                check(ended and partials, "Final must follow a partial and VAD end")
                final_at = now
                if warm:
                    check(visible, "Warm highlight vanished at the final transcript")
                final = text
                if phrase != STOP:
                    check(live > 0, "No partial arrived while the question was being spoken")
                    check("保存草稿" in words, f"Missing target in transcript: {text}")
                elif words.rstrip("。！!.,，") != "停手":
                    # Keep recognition quality visible even if the local stop guard succeeds.
                    print(f"WARNING: zh-CN recognized {STOP!r} as {text!r}", flush=True)
            else:
                partials += 1
                live += int(not ended)
                latest = words
                # With cached OCR the replacement mark can precede its caption.
                if visible:
                    check("保存草稿" in words and "不要标" not in words, f"Stale preview for partial: {text!r}")
        elif kind == "assistant_text":
            check(final and answer is None and event["is_final"], f"Unexpected reply: {event}")
            check(not visible, "Temporary highlight outlived the final reply")
            answer = event["text"]
            expected = "已停手。" if phrase == STOP else ANSWER
            check(answer == expected, f"Transcript {final!r}: expected {expected!r}, got {answer!r}")
        elif kind == "turn_done":
            check(answer, f"Turn finished before the answer to {phrase!r}, final={final!r}")
            check(not warm, "Spoken answer finished before a live interruption")
            if phrase != STOP:
                check(voiced and audio_packets > 1, "Missing local PCM after the text answer")
                print(f"Voice reply: {audio_packets} PCM packets, highlights={highlights}, clears={clears}", flush=True)
            return interrupted_question or final
        else:
            # Reject actions, approval prompts, tool calls, errors and unexpected interruptions.
            raise AssertionError(f"Unexpected event during {phrase!r}: {event}")


async def exercise(client, http, target, clips, stop_audio):
    from test_local_ocr import sheet

    jpeg = sheet([(*target, "保存草稿"), (710, 230, "取消")])
    for phrase, pcm in clips:
        if phrase != STOP:
            http.expected_paths.append(CHAT)
        # Receive concurrently so a live partial cannot be mistaken for a post-VAD result.
        started = asyncio.Event()
        wait_for_vad = started if phrase == WARM_QUESTION else None
        interrupt = asyncio.Event()
        listening = asyncio.create_task(listen(client, phrase, target, started, interrupt))
        sending = stream(client, jpeg, pcm, wait_for_vad, listening, interrupt, stop_audio)
        tasks = [asyncio.create_task(sending), listening]
        try:
            _, final = await asyncio.wait_for(asyncio.gather(*tasks), len(pcm) / (RATE * 2) + 20)
        finally:
            for task in tasks:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)
        # Include any late action or duplicate transcript queued before the last silence.
        await client.send("ping", ts_us=client.seq * 20_000)
        await client.expect("pong", ts_us=client.seq * 20_000)
        if phrase != STOP:
            check_request(http, final, jpeg)
        else:
            check(http.paths == http.expected_paths, f"Stop {final!r} reached the model: {http.paths}")


async def smoke(binary, directory, env, http, rounds):
    from websockets.asyncio.client import connect
    from test_live_bridge import Client, PROTOCOL_VERSION
    from test_local_ocr import SIZE

    token = secrets.token_urlsafe(32)
    (directory / "smoke.toml").write_text("[gateway]\n", encoding="utf-8")
    options = {"proxy": None} if "proxy" in inspect.signature(connect).parameters else {}
    with launch(binary, directory, dict(env, KOTODAMA_TOKEN=token, RUST_LOG="warn"),
                "--listen", f"{HOST}:0", "--model", "direct", "--speech-language", LANGUAGE,
                "--api-base", f"http://{HOST}:{http.server_port}/v1", "--api-model", "synthetic",
                "--vad-end-ms", str(VAD_END_MS)) as gateway:
        host, port = gateway.expect("listening")["addr"].rsplit(":", 1)
        check(host == HOST, "Expected an IPv4 loopback gateway")
        # Keep Vision warm in the same process, but start with no previous frame.
        for target, clips in rounds:
            async with connect(f"ws://{HOST}:{int(port)}", compression=None, **options,
                               additional_headers={"Authorization": f"Bearer {token}"}) as ws:
                client = Client(ws, timeout=15)
                await client.send("hello", protocol=PROTOCOL_VERSION, voice_replies=True, stream={
                    "geometry": {"screen": SIZE, "stream": SIZE}, "platform": "macos",
                    "max_fps": 10, "idle_fps": 1, "audio": {"sample_rate": RATE, "channels": 1},
                })
                session = (await client.expect("welcome", protocol=PROTOCOL_VERSION))["session_id"]
                gateway.expect("session_started", session_id=session)
                await exercise(client, http, target, clips, dict(rounds[0][1])[STOP])
            await asyncio.to_thread(gateway.expect, "session_ended", session_id=session)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--gateway", type=Path, required=True)
    parser.add_argument("--require-language", action="store_true",
                        help="fail instead of skipping when installed zh-CN dictation is unavailable")
    parser.add_argument("--require-preview", action="store_true",
                        help="require installed zh-CN and a warm Vision highlight until the reply")
    args = parser.parse_args()
    binary = args.gateway.resolve()
    with tempfile.TemporaryDirectory(prefix="kotodama-speech-") as temp:
        directory = Path(temp)
        env = dict(PATH="/usr/bin:/bin", HOME=temp, TMPDIR=temp, XDG_CONFIG_HOME=temp)
        unavailable = preflight(binary, directory, env)
        if unavailable:
            if args.require_language or args.require_preview:
                raise SystemExit(f"FAIL: {unavailable}")
            print(f"SKIP: {unavailable}")
            return
        clips = [(text, synthesize(directory, env, name, text))
                 for name, text in (("question", QUESTION), ("stop", STOP))]
        rounds = [((260, 230), clips)]
        if args.require_preview:
            warm = synthesize(directory, env, "warm", WARM_QUESTION)
            rounds.append(((260, 390), [(WARM_QUESTION, warm)]))
        with HTTPServer((HOST, 0), Chat) as http:
            http.paths = []
            http.expected_paths = []
            worker = threading.Thread(target=http.serve_forever, daemon=True)
            worker.start()
            try:
                asyncio.run(smoke(binary, directory, env, http, rounds))
            finally:
                http.shutdown()
                worker.join()
            check(http.paths == [CHAT] * len(rounds), f"Unexpected HTTP requests: {http.paths}")
    chats = "two chats, continuous Vision preview and voice barge-in" if args.require_preview else "one chat"
    print(f"PASS: local zh-CN partials, finals and voice replies, {chats}, local stop, no audio upload or actions")


if __name__ == "__main__":
    main()
