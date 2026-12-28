#!/usr/bin/env python3
"""Smoke-test Mac direct voice streaming against a gated loopback provider.

From the repository root with Python 3.10+, Pillow and websockets >= 13:
python -B packaging/test_mac_stream.py --gateway target/debug/kotodama-gateway --require-language

Requires the adjacent kotodama-speech, installed zh-CN dictation and Tingting.
Only synthetic media is used. Nothing is captured, played or installed.
"""

import argparse
import asyncio
import base64
import inspect
import json
import secrets
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

from test_collaboration import HOST, check, launch
from test_mac_speech import CHAT, LANGUAGE, RATE, STOP, VAD_END_MS, preflight, stream, synthesize

MODEL = "GLM-5.3-Flash"
QUESTION = "请简单解释一下什么是草稿？"
FIRST = "这是一个草稿。"
REST = "你可以稍后继续编辑。"
ANSWER = FIRST + REST
PREFIX = '{"action":null,"text":"' + FIRST
SUFFIX = REST + '"}'
TOKENS = 17


def encode_json(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode()


def delta(content, finish=None):
    choice = {"index": 0, "delta": {"content": content}, "finish_reason": finish}
    return b"data: " + encode_json({"choices": [choice]}) + b"\n\n"


def response_parts():
    check(json.loads(PREFIX + SUFFIX) == {"action": None, "text": ANSWER}, "Invalid reply fixture")
    # End the first HTTP write inside the JSON string, even before its closing quote.
    head = delta(PREFIX[:-1]) + delta(PREFIX[-1:])
    usage = {"choices": [], "usage": {"total_tokens": TOKENS}}
    tail = delta(SUFFIX) + delta("", "stop") + b"data: " + encode_json(usage) + b"\n\ndata: [DONE]\n\n"
    return head, tail


def no_audio(value):
    if isinstance(value, dict):
        return all("audio" not in key.lower() and key.lower() not in {"pcm", "recording", "wav"}
                   and no_audio(v) for key, v in value.items())
    if isinstance(value, list):
        return all(no_audio(v) for v in value)
    return not isinstance(value, str) or "data:audio/" not in value.lower()


def check_request(body, jpeg, streaming):
    check(body["model"] == MODEL and body["stream"] is streaming,
          f"Expected {MODEL} stream={streaming}, got {body['model']} stream={body.get('stream')}")
    check(body.get("response_format") == {"type": "json_object"}, "Missing structured response format")
    check(body.get("stream_options") == ({"include_usage": True} if streaming else None),
          "Wrong stream_options")
    system, user = body["messages"]
    check(system["role"] == "system" and "Teaching only." in system["content"]
          and user["role"] == "user", "Expected a teaching-only vision request")
    text, frame = user["content"]
    expected = "data:image/jpeg;base64," + base64.b64encode(jpeg).decode("ascii")
    check(text["type"] == "text" and set(text) == {"type", "text"}
          and frame == {"type": "image_url", "image_url": {"url": expected}},
          "Expected only the transcript prompt and synthetic JPEG")
    task = json.loads(text["text"])
    # Check embedded JSON too, before accepting any provider request.
    check(no_audio(body) and no_audio(task), "Raw audio in provider request")
    return task["goal"]


class Chat(BaseHTTPRequestHandler):
    timeout = 5

    def log_message(self, *args):
        pass

    def do_GET(self):
        # macOS developer tools sometimes probe a newly opened loopback port.
        # The provider never uses GET. Ignore only an empty root health probe.
        if (self.path == "/" and "Authorization" not in self.headers
                and "Transfer-Encoding" not in self.headers
                and self.headers.get("Content-Length", "0") == "0"):
            self.send_response(404)
            self.end_headers()
            return
        self.send_error(405)

    def send_error(self, code, *args):
        # Also flag unexpected HTTP methods, even if the caller ignores the response.
        self.server.error = AssertionError(f"Unexpected HTTP request: {self.requestline!r}")
        super().send_error(code, *args)

    def do_POST(self):
        http = self.server
        try:
            check(self.path == CHAT and "Authorization" not in self.headers
                  and self.headers.get_content_type() == "application/json",
                  f"Unexpected endpoint, credentials or media type on {self.path}")
            index = len(http.goals)
            check(index == 0 or (http.case == "legacy" and index == 1),
                  f"Extra provider request in {http.case}")
            size = int(self.headers["Content-Length"])
            check(0 < size <= 1024 * 1024, f"Unexpected synthetic request length: {size}")
            request = json.loads(self.rfile.read(size))
            http.goals.append(check_request(request, http.jpeg, streaming=index == 0))
            if http.case == "legacy":
                if index == 0:
                    self.reply(400, {"error": {"param": "stream", "message": "unsupported parameter"}})
                else:
                    message = {"role": "assistant", "content": PREFIX + SUFFIX}
                    self.reply(200, {"choices": [{"message": message, "finish_reason": "stop"}],
                                     "usage": {"total_tokens": TOKENS}})
                return
            head, tail = response_parts()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(head) + len(tail)))
            self.end_headers()
            http.started.set()
            self.wfile.write(head)
            self.wfile.flush()
            check(http.release.wait(35), f"{http.case}: timed out holding the unfinished reply")
            try:
                self.wfile.write(tail)
                self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError):
                if http.case != "interrupt":
                    raise
        except Exception as exc:
            http.error = exc
            self.close_connection = True
        finally:
            if http.case != "legacy" or len(http.goals) == 2:
                http.finished.set()

    def reply(self, status, body):
        data = encode_json(body)
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class Fixture(HTTPServer):
    def __init__(self, case, jpeg):
        super().__init__((HOST, 0), Chat)
        self.case = case
        self.jpeg = jpeg
        self.goals = []
        self.error = None
        self.started = threading.Event()
        self.release = threading.Event()
        self.finished = threading.Event()


async def transcript(client):
    ended = False
    while True:
        event = await client.receive("local dictation")
        if event["type"] == "vad" and not event["speaking"] and not ended:
            ended = True
            continue
        check(event["type"] == "user_transcript" and event["text"].strip(),
              f"Unexpected event during dictation: {event}")
        if event["is_final"]:
            check(ended, "Final transcript before VAD end")
            return event["text"].strip()


async def listen(client, http, interrupt):
    from kotodama_model import Kind, decode

    await client.expect("vad", speaking=True)
    final = await transcript(client)
    check("草稿" in "".join(final.split()), f"Unexpected question transcript: {final!r}")
    packets = 0
    voiced = 0.0
    caption = ""
    answered = billed = False
    route_lost = route_ack = False
    while True:
        try:
            raw = await asyncio.wait_for(client.ws.recv(), client.timeout)
        except asyncio.TimeoutError:
            raise TimeoutError(f"{http.case}: missing voice or completion, packets={packets}, "
                               f"provider started={http.started.is_set()}, released={http.release.is_set()}") from None
        if isinstance(raw, bytes):
            check(not route_ack, "Old voice bytes reached the new output after route_ack")
            packet = decode(raw)
            audio = packet.body
            check(packet.kind == Kind.AUDIO_OUT and audio.channels == 1 and audio.seq == packets
                  and 8000 <= audio.sample_rate <= 96000 and 0 < audio.duration_s <= 0.041,
                  f"Invalid or repeated PCM packet at {packets}")
            packets += 1
            if http.case == "legacy":
                check(answered, "Legacy speech before final text")
            else:
                check(http.started.is_set(), "Speech before model output")
            if any(audio.pcm):
                voiced += audio.duration_s
                if http.case != "legacy" and not http.release.is_set() and not interrupt.is_set():
                    check(not http.finished.is_set(), "First voiced PCM arrived after completion")
                    print(f"{http.case}: voiced PCM while JSON is open, packet {packets}", flush=True)
                    if http.case == "interrupt":
                        interrupt.set()  # Substitute the synthetic stop clip on the next input tick.
                    elif http.case == "route":
                        if not route_lost:
                            route_lost = True
                            # Reopen immediately, without waiting for a round trip.
                            await client.send("audio_route", output=False)
                            await client.send("audio_route", output=True)
                    else:
                        http.release.set()
            continue
        event = json.loads(raw)
        kind = event["type"]
        if kind == "usage" and not event["paused"]:
            continue
        if kind == "audio_route_ack":
            check(route_lost and not route_ack and not http.release.is_set(),
                  f"Unsolicited or duplicate output acknowledgement: {event}")
            route_ack = True
            http.release.set()  # Let the second sentence arrive after the switch.
            continue
        if kind == "vad" and event["speaking"] and interrupt.is_set():
            check(not http.release.is_set() and not http.finished.is_set(), "Late interruption")
            await client.expect("cancel", reason="barge_in", action_ids=[])
            stopped = await transcript(client)
            event = await client.receive("local stop reply")
            if event["type"] == "annotation":
                check(event["annotation"] == {"kind": "clear", "ttl_ms": 0}, "Unexpected stop annotation")
                event = await client.receive("local stop reply")
            check(event == {"type": "assistant_text", "text": "已停手。", "is_final": True},
                  f"Expected local stop after {stopped!r}, got {event}")
            await client.expect("turn_done")
            # Only now can the stale provider send the rest, including [DONE].
            http.release.set()
            print(f"Interrupted after {packets} packets with {stopped!r}", flush=True)
            return final, voiced
        if kind == "token_usage":
            check(not billed and event["tokens"] == TOKENS
                  and (http.case == "legacy" or http.release.is_set()), f"Wrong or repeated usage: {event}")
            billed = True
        elif kind == "assistant_text":
            text = event["text"]
            available = ANSWER if http.case == "legacy" or http.release.is_set() else FIRST
            check(not answered and text and available.startswith(text) and text.startswith(caption)
                  and (event["is_final"] or text != caption),
                  f"Unexpected or duplicate caption: {event}")
            caption = text
            if event["is_final"]:
                check(text == ANSWER and (http.case == "legacy" or http.release.is_set()),
                      f"Premature or incomplete final caption: {event}")
                answered = True
        elif kind == "turn_done":
            check(route_ack == (http.case == "route"), "Missing output-loss acknowledgement")
            check(http.case != "interrupt" and answered and billed and voiced
                  and (packets > 1 or route_ack),
                  f"Early turn_done: caption={caption!r}, billed={billed}, packets={packets}")
            print(f"{http.case}: {final!r} -> {caption!r}, {packets} packets, {voiced:.2f}s voiced", flush=True)
            return final, voiced
        else:
            raise AssertionError(f"Unexpected event in {http.case}: {event}")


async def exercise(client, http, question, stop):
    interrupt = asyncio.Event()
    listening = asyncio.create_task(listen(client, http, interrupt))
    sending = asyncio.create_task(stream(client, http.jpeg, question, None, listening, interrupt, stop))
    try:
        (final, voiced), _ = await asyncio.wait_for(asyncio.gather(listening, sending), 45)
        check(await asyncio.to_thread(http.finished.wait, 5), "Provider did not finish")
        check(http.goals == [final] * (2 if http.case == "legacy" else 1),
              f"Wrong chat count or transcript: {http.goals!r} for {final!r}")
        # Drain late output after the cancelled HTTP worker has been unblocked.
        # A provider charge may still be accounted for after cancellation.
        await asyncio.sleep(0.5)
        timestamp = client.seq * 20_000
        await client.send("ping", ts_us=timestamp)
        event = await client.receive("pong")
        if http.case == "interrupt" and event["type"] == "token_usage":
            check(event["tokens"] == TOKENS, f"Wrong late usage: {event}")
            event = await client.receive("pong")
        check(event == {"type": "pong", "ts_us": timestamp}, f"Unexpected event after turn_done: {event}")
        return voiced
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise AssertionError(f"{http.case}: stray PCM or malformed JSON while expecting a control event") from exc
    finally:
        for task in (listening, sending):
            task.cancel()
        await asyncio.gather(listening, sending, return_exceptions=True)


async def smoke(binary, directory, env, http, question, stop):
    from websockets.asyncio.client import connect
    from test_live_bridge import Client, PROTOCOL_VERSION
    from test_local_ocr import SIZE

    token = secrets.token_urlsafe(32)
    options = {"proxy": None} if "proxy" in inspect.signature(connect).parameters else {}
    with launch(binary, directory, dict(env, KOTODAMA_TOKEN=token, RUST_LOG="warn"),
                "--listen", f"{HOST}:0", "--model", "direct", "--teaching",
                "--speech-language", LANGUAGE, "--vad-end-ms", str(VAD_END_MS),
                "--api-base", f"http://{HOST}:{http.server_port}/v1", "--api-model", MODEL) as gateway:
        host, port = gateway.expect("listening")["addr"].rsplit(":", 1)
        check(host == HOST, "Gateway must listen on IPv4 loopback")
        async with connect(f"ws://{HOST}:{int(port)}", compression=None, **options,
                           additional_headers={"Authorization": f"Bearer {token}"}) as ws:
            client = Client(ws, timeout=15)
            capabilities = {"audio_routes": True} if http.case == "route" else {}
            await client.send("hello", protocol=PROTOCOL_VERSION, voice_replies=True, strict_frame=True,
                              **capabilities, stream={
                "geometry": {"screen": SIZE, "stream": SIZE}, "platform": "macos",
                "max_fps": 10, "idle_fps": 1, "audio": {"sample_rate": RATE, "channels": 1},
            })
            welcome = await client.expect("welcome", protocol=PROTOCOL_VERSION)
            check(welcome.get("audio_routes", False) == bool(capabilities), "Wrong route negotiation")
            session = welcome["session_id"]
            gateway.expect("session_started", session_id=session)
            voiced = await exercise(client, http, question, stop)
        await asyncio.to_thread(gateway.expect, "session_ended", session_id=session)
    return voiced


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--gateway", type=Path, required=True)
    parser.add_argument("--require-language", action="store_true",
                        help="fail instead of skipping if installed zh-CN dictation is unavailable")
    args = parser.parse_args()
    binary = args.gateway.resolve()
    with tempfile.TemporaryDirectory(prefix="kotodama-stream-") as temp:
        directory = Path(temp)
        env = dict(PATH="/usr/bin:/bin", HOME=temp, TMPDIR=temp, XDG_CONFIG_HOME=temp)
        unavailable = preflight(binary, directory, env)
        if unavailable:
            if args.require_language:
                raise SystemExit(f"FAIL: {unavailable}")
            print(f"SKIP: {unavailable}")
            return
        from test_local_ocr import sheet

        (directory / "smoke.toml").write_text("[gateway]\n", encoding="utf-8")
        jpeg = sheet([(260, 230, "草稿")])
        question = synthesize(directory, env, "question", QUESTION)
        stop = synthesize(directory, env, "stop", STOP)
        durations = {}
        for case in ("stream", "interrupt", "route", "legacy"):
            with Fixture(case, jpeg) as http:
                worker = threading.Thread(target=http.serve_forever, daemon=True)
                worker.start()
                try:
                    durations[case] = asyncio.run(smoke(binary, directory, env, http, question, stop))
                finally:
                    http.release.set()
                    http.shutdown()
                    worker.join()
                    if http.error:
                        raise http.error
        # Same local voice and words. Allow for different sentence pauses, but
        # catch reading the whole answer again after its first sentence, or losing the tail.
        ratio = durations["stream"] / durations["legacy"]
        check(0.75 <= ratio <= 1.25, f"Possible missing or repeated speech: {durations}")
    print("PASS: early PCM, single complete answer, voice stop, legacy JSON retry, no audio upload or actions")


if __name__ == "__main__":
    main()
