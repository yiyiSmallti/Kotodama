#!/usr/bin/env python3
"""Smoke-test prebuilt Kotodama binaries using only Python's standard library.

From the repository root, run python3 packaging/test_collaboration.py
or pass --gateway PATH --client PATH to check an unpacked distribution.
Token limits are checked on every run. Add --check-budget for a real one-minute timeout.
"""

import argparse
import base64
import io
import json
import os
import queue
import secrets
import select
import socket
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


HOST = "127.0.0.1"
TIMEOUT = 20
CLICK = {"type": "click", "at": {"x": 88, "y": 55}, "button": "left", "count": 1}
MARK = {
    "kind": "arrow",
    "id": "target",
    "points": [{"x": 20, "y": 25}, CLICK["at"]],
    "color": "#3399FF",
    "ttl_ms": 5000,
}


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def receive(items, description, timeout=TIMEOUT):
    try:
        return items.get(timeout=max(0, timeout))
    except queue.Empty:
        raise TimeoutError(f"Timed out waiting for {description}") from None


class Completions(BaseHTTPRequestHandler):
    """Let the test choose when each outstanding HTTP request completes."""

    def log_message(self, *args):
        pass

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        answer = queue.Queue()
        self.server.calls.put((self.path, self.headers, body, answer))
        reply, billed = answer.get(timeout=2 * TIMEOUT)
        message = {"role": "assistant", "content": json.dumps(reply)}
        finish = "stop"
        if isinstance(reply, tuple):
            name, arguments = reply
            message["content"] = None
            message["tool_calls"] = [{
                "type": "function", "id": "call-test",
                "function": {"name": name, "arguments": json.dumps(arguments)},
            }]
            finish = "tool_calls"
        response = {"choices": [{"message": message, "finish_reason": finish}]}
        if billed:
            response["usage"] = {"total_tokens": billed}
        data = json.dumps(response).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class Model(ThreadingHTTPServer):
    def __init__(self):
        super().__init__((HOST, 0), Completions)
        self.calls = queue.Queue()

    def choose_application(self, goal, application):
        path, headers, raw, answer = receive(self.calls, "bound application tool")
        check(path == "/v1/chat/completions" and "Authorization" not in headers, "Unexpected endpoint")
        body = json.loads(raw)
        names = [t["function"]["name"] for t in body["tools"]]
        check(names == ["open_application"] and body["tool_choice"] == "auto", "Unbound launch")
        content = body["messages"][1]["content"]
        check(len(content) == 1 and content[0]["type"] == "text", "Launch sent the prior desktop")
        task = json.loads(content[0]["text"])
        check(task == {"goal": goal, "bound_application": application}, "Incorrect launch target")
        answer.put((("open_application", {}), 0))

    def request(self, goal, *, corrections=(), fast=False, progress=False, previous=None, teaching=None):
        path, headers, raw, answer = receive(self.calls, f"model request for {goal!r}")
        check(path == "/v1/chat/completions", f"Unexpected endpoint {path}")
        check("Authorization" not in headers, "Unexpected credentials on local HTTP")
        body = json.loads(raw)
        check(body["model"] == "smoke-vision" and not body["stream"], "Wrong model or stream")
        system = body["messages"][0]["content"]
        if sys.platform == "darwin" and "Teaching only." not in system:
            names = [t["function"]["name"] for t in body.get("tools", [])]
            expected_tools = ["click", "press_key", "type_text", "scroll", "wait"]
            task = json.loads(body["messages"][1]["content"][0]["text"])
            if task.get("browser_launch") == "foreground_confirmed":
                expected_tools.insert(0, "focus_address_bar")
                expected_tools.remove("type_text")
            check(body.get("tool_choice") == "auto" and names == expected_tools, f"Wrong tool set {names}")
            check("No callable tools" not in system and "response_format" not in body, "Conflicting tool protocol")
        else:
            check(body.get("tool_choice") == "none" and "tools" not in body, "Unexpected tool capability")
            check(body.get("response_format") == {"type": "json_object"}, "Missing structured response format")
        speed = body["max_tokens"], body["reasoning_effort"]
        expected = (512, "low") if fast else (2048, "high")
        check(speed == expected, f"Expected speed {expected}, got {speed}")
        system, user = body["messages"]
        check(system["role"] == "system" and user["role"] == "user", "Wrong chat roles")
        parts = {p["type"]: p for p in user["content"]}
        frame = parts["image_url"]["image_url"]["url"]
        prefix, _, encoded = frame.partition(",")
        check(prefix == "data:image/jpeg;base64", "Expected an inline JPEG")
        jpeg = base64.b64decode(encoded, validate=True)
        check(jpeg.startswith(b"\xff\xd8\xff") and jpeg.endswith(b"\xff\xd9"), "Invalid JPEG")
        task = json.loads(parts["text"]["text"])
        check((task["width"], task["height"]) == (320, 180), "Unexpected synthetic frame size")
        check(task["goal"] == goal, f"Expected {goal!r}, got {task['goal']!r}")
        check(task["corrections_oldest_first"] == list(corrections), f"Wrong corrections: {task}")
        if previous is not None:
            check(task["previous_turn_for_reference_only"] == previous, "Lost follow-up context")
        if teaching is not None:
            check(("Teaching only." in system["content"]) == teaching, "Wrong teaching state")
        if progress:
            check(task["recent_progress"], "Missing action feedback on the next observation")

        def respond(*, billed=0, **reply):
            answer.put((reply, billed))

        return respond


class Child:
    def __init__(self, process):
        self.process = process
        self.name = Path(process.args[0]).name
        self.lines = queue.Queue()
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for line in self.process.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def send(self, command, **fields):
        self.process.stdin.write(json.dumps({"type": command, **fields}) + "\n")
        self.process.stdin.flush()

    def expect(self, kind, timeout=TIMEOUT, **fields):
        deadline = time.monotonic() + timeout
        while True:
            line = receive(self.lines, f"{self.name} {kind}", deadline - time.monotonic())
            check(line, f"{self.name} exited before {kind}")
            event = json.loads(line)
            if event["type"] in ("permission", "working", "annotation"):
                continue
            # A budget pause can also repeat the mic-off notification.
            if kind != "mic" and event == {"type": "mic", "available": False, "on": False}:
                continue
            if event["type"] == "usage" and kind != "usage" and not event["paused"]:
                continue
            expected = {"type": kind, **fields}
            check(expected.items() <= event.items(),
                  f"{self.name}: expected {expected}, got {event}")
            return event

    def say(self, text):
        self.send("say", text=text)

    def done(self, text):
        self.expect("model_text", final=True, text=text)
        self.expect("turn_done")

    def confirmation(self):
        event = self.expect("confirm", action=CLICK)
        check(event["reason"] and event["action_id"], "Incomplete review prompt")
        return event["action_id"]


@contextmanager
def launch(binary, directory, env, *flags):
    args = [binary, "--config", directory / "smoke.toml", "--json", "--quit-on-eof", *flags]
    with subprocess.Popen(args, cwd=directory, env=env, encoding="utf-8",
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        child = Child(proc)
        try:
            child.expect("hello")
            yield child
            proc.stdin.close()
            end = child.expect("ended")
            check(not end.get("error") and proc.wait(timeout=TIMEOUT) == 0, f"{binary}: {end}")
        finally:
            if proc.poll() is None:
                proc.kill()


def relay(listener, port, downstream):
    # App JSON omits overlay events. Observe only the gateway-to-client bytes
    # while forwarding the real client's handshake, video and commands intact.
    with listener.accept()[0] as client, socket.create_connection((HOST, port)) as gateway:
        peers = {client: gateway, gateway: client}
        while True:
            for source in select.select(list(peers), [], [])[0]:
                chunk = source.recv(65536)
                if not chunk:
                    return
                if source is gateway:
                    downstream.extend(chunk)
                peers[source].sendall(chunk)


def check_wire(downstream, approved):
    # Tungstenite sends each control object in one unmasked WebSocket text frame.
    frames = io.BytesIO(downstream.partition(b"\r\n\r\n")[2])
    marks, actions, colors = [], [], []
    while header := frames.read(2):
        opcode, size = header
        check(size < 128, "Unexpected masked gateway frame")
        if size >= 126:
            size = int.from_bytes(frames.read(2 if size == 126 else 8), "big")
        data = frames.read(size)
        if opcode == 0x81:
            event = json.loads(data)
            if event["type"] == "annotation":
                marks.append(event["annotation"])
            elif event["type"] == "action":
                actions.append(event["action_id"])
            elif event["type"] == "caption_style":
                colors.append((event["text_color"], event["background"]))
    check(colors == [([255, 255, 255], [0, 0, 255]), (None, None)], f"Unexpected captions: {colors}")
    check(marks == [MARK, MARK, {"kind": "clear", "ttl_ms": 0}], f"Unexpected guidance: {marks}")
    # Also catch an unwanted action that the paused client would silently drop.
    check(actions == [approved], f"Expected only approved action {approved}, got {actions}")


def exercise(client, model, check_budget):
    def ask(goal, *, fast=False, **reply):
        client.say(goal)
        model.request(goal, fast=fast)(**reply)

    client.expect("token_usage", tokens=0, budget_tokens=10)
    client.expect("usage", budget_s=60, actions=0, paused=False)
    client.say("把字幕背景改成蓝色")
    client.done("已更新本次会话的字幕配色。")
    client.say("/caption reset")
    client.done("已恢复默认字幕配色。")
    # Even a misbehaving provider's click must not pass through teaching mode.
    ask("Show the target", fast=True, text="看这里", annotations=[MARK],
        action=CLICK, intent="send_message")
    client.done("看这里")
    # An unused intent may be explicitly null in a read-only vision response.
    ask("Point to the button", fast=True, text="已标出", annotations=[MARK],
        action=None, intent=None)
    client.done("已标出")
    client.say("/clear")
    client.expect("turn_done")
    client.say("/act")
    client.expect("cancelled", reason="mode_change")
    client.expect("preferences", teaching=False, model_speed="fast")
    client.expect("model_text", final=True)
    client.expect("turn_done")
    client.say("/speed thorough")
    client.expect("preferences", teaching=False, model_speed="thorough")
    client.expect("model_text", final=True)
    client.expect("turn_done")

    # The first review is triggered by model intent, the second by the user's goal.
    ask("Review draft A", action=CLICK, intent="send_message")
    if sys.platform == "darwin":
        client.expect("model_text", final=False, text="Preparing to click")
    denied = client.confirmation()
    client.send("confirm", action_id=denied, approved=False)
    client.expect("settled", action_id=denied)
    client.expect("turn_done")

    ask("Send draft B", action=CLICK, intent="navigate")
    if sys.platform == "darwin":
        client.expect("model_text", final=False, text="Preparing to click")
    approved = client.confirmation()
    check(approved != denied, "Reused the denied action ID")
    client.send("confirm", action_id=approved, approved=True)
    client.expect("settled", action_id=approved)
    client.expect("action", action_id=approved, action=CLICK)
    client.expect("action_result", action_id=approved, status="done")
    model.request("Send draft B", progress=True)(text="Checked the result")
    client.done("Checked the result")

    # Keep the first HTTP job open until the correction overtakes it.
    client.say("Find the control")
    stale = model.request("Find the control")
    client.say("Use the other one")
    client.expect("cancelled", reason="new_user_text")
    corrected = model.request("Find the control", corrections=["Use the other one"])
    # The charge proves the stale response reached the gateway before we release
    # the corrected response. Its text, mark and click must all be discarded.
    stale(billed=7, text="STALE", action=CLICK, annotations=[MARK])
    client.expect("token_usage", tokens=7, budget_tokens=10)
    corrected(text="Other control", action=CLICK, intent="submit_form")
    client.expect("model_text", final=False, text="Other control")
    pending = client.confirmation()
    client.send("stop")
    client.expect("settled", action_id=pending)
    client.expect("cancelled", reason="user_stop")
    client.send("confirm", action_id=pending, approved=True)

    if check_budget:
        ask("Check allowance", action=CLICK, intent="purchase")
        if sys.platform == "darwin":
            client.expect("model_text", final=False, text="Preparing to click")
        pending = client.confirmation()
        print("Waiting for the one-minute session limit...", flush=True)
        client.expect("settled", timeout=60 + TIMEOUT, action_id=pending)
        client.expect("cancelled", reason="budget")
        pause = client.expect("usage", paused=True, budget_s=60, actions=1)
        check(pause["elapsed_s"] >= 60, "Premature time limit")
        client.send("continue_budget")
        client.expect("token_usage", tokens=7, budget_tokens=10)
        client.expect("usage", paused=False, budget_s=pause["elapsed_s"] + 60, actions=1)
        model.request("Check allowance", progress=True)(text="Resumed")
        client.done("Resumed")

    # An action from a response that exhausts the allowance must never run.
    ask("Still there?", text="A blocked step must not appear as an answer.",
        action=CLICK, intent="navigate", billed=3)
    client.expect("token_usage", tokens=10, budget_tokens=10)
    client.expect("cancelled", reason="budget")
    pause = client.expect("usage", paused=True, actions=1)
    client.send("continue_budget")
    client.expect("token_usage", tokens=10, budget_tokens=20)
    client.expect("usage", paused=False, budget_s=pause["budget_s"], actions=1)
    model.request("Still there?", progress=True)(text="Ready")
    client.done("Ready")
    return approved


def smoke(args, directory, model):
    # Do not inherit user config, provider credentials, proxies or desktop settings.
    env = {key: os.environ[key] for key in ("SYSTEMROOT", "PATH") if key in os.environ}
    for key in ("HOME", "USERPROFILE", "XDG_CONFIG_HOME", "APPDATA", "TMPDIR", "TEMP", "TMP"):
        env[key] = str(directory)
    env.update(KOTODAMA_TOKEN=secrets.token_hex(24), RUST_LOG="warn")
    (directory / "smoke.toml").write_text(f"""\
[client]
screen = "synthetic"
live = false
mic = false
speaker = false
overlay = "off"
kill_switch = false
max_edge = 320
idle_fps = 3.0
[gateway]
listen = "{HOST}:0"
model = "direct"
api_base = "http://{HOST}:{model.server_port}/v1"
api_model = "smoke-vision"
""", encoding="utf-8")
    gateway_flags = [
        "--teaching", "--model-speed", "fast", "--budget-minutes", "1", "--budget-tokens", "10",
    ]
    with (
        launch(args.gateway, directory, env, *gateway_flags) as gateway,
        socket.create_server((HOST, 0)) as listener,
    ):
        host, port = gateway.expect("listening")["addr"].rsplit(":", 1)
        check(host == HOST, "Gateway must listen on IPv4 loopback")
        downstream = bytearray()
        link = threading.Thread(target=relay, args=(listener, int(port), downstream), daemon=True)
        link.start()
        client_flags = [
            "--gateway", f"ws://{HOST}:{listener.getsockname()[1]}",
            "--screen", "synthetic", "--dry-run", "--overlay", "off",
            "--no-speaker", "--no-kill-switch", "--action-speed", "fast",
        ]
        with launch(args.client, directory, env, *client_flags) as client:
            client.expect("mic", available=False, on=False)
            client.expect("speaker", available=False, on=False)
            session = client.expect("connected")["session_id"]
            gateway.expect("session_started", session_id=session)
            approved = exercise(client, model, args.check_budget)
        gateway.expect("session_ended", session_id=session)
        link.join(TIMEOUT)
        check(not link.is_alive(), "Loopback relay did not close")
        check_wire(downstream, approved)
    check(model.calls.empty(), "Unexpected extra model request")

    # A separate connection opts into halfway pauses. No new permissions or
    # quota should be granted simply because the user asks the next question.
    with launch(args.gateway, directory, env, "--model-speed", "fast",
                "--budget-tokens", "10", "--budget-checkpoints") as gateway:
        host, port = gateway.expect("listening")["addr"].rsplit(":", 1)
        check(host == HOST, "Expected local gateway")
        with launch(args.client, directory, env, "--gateway", f"ws://{HOST}:{int(port)}",
                    "--screen", "synthetic", "--dry-run", "--overlay", "off",
                    "--no-speaker", "--no-kill-switch") as client:
            client.expect("mic", available=False, on=False)
            client.expect("speaker", available=False, on=False)
            session = client.expect("connected")["session_id"]
            gateway.expect("session_started", session_id=session)
            client.expect("token_usage", tokens=0, budget_tokens=10)
            client.expect("usage", actions=0, paused=False)
            first, hint = "在哪里开启深色模式？", "打开外观设置"
            client.say(first)
            model.request(first, fast=True, teaching=True)(text=hint, action=CLICK, billed=3)
            client.expect("token_usage", tokens=3, budget_tokens=10)
            client.expect("budget_notice", tokens=True, percent=30)
            client.done(hint)

            follow = "能帮我打开吗？"
            client.say(follow)
            model.request(follow, fast=True, teaching=False, previous={"request": first, "answer": hint})(
                text="已找到设置", billed=2)
            client.expect("token_usage", tokens=5, budget_tokens=10)
            client.expect("cancelled", reason="budget")
            client.expect("usage", actions=0, paused=True)
            client.done("已找到设置")
            client.send("continue_budget")
            client.expect("token_usage", tokens=5, budget_tokens=10)
            client.expect("usage", actions=0, paused=False)
            client.say("Find the menu")
            model.request("Find the menu", fast=True)(text="Menu")
            client.done("Menu")

            if sys.platform == "darwin":
                # The dry-run driver has no real targets. The local first step
                # must precede any provider decision, even for a multiword name.
                for goal, app, more in [
                    ("打开日历", {"installed": "日历"}, False),
                    ("Open Pixel Editor and check the title", {"installed": "Pixel Editor"}, True),
                    ("打开图书馆网站，查看开放时间", "default_browser", True),
                ]:
                    client.say(goal)
                    step = client.expect("action", action={"type": "launch_app", "app": app})
                    check(step["action_id"].startswith("direct-check-open-"), "Missing launch guard")
                    client.expect("action_result", action_id=step["action_id"], status="done")
                    if more:
                        model.request(goal, fast=True, progress=True)(text="Checked")
                        client.done("Checked")
                    else:
                        client.done("已发出打开应用的指令。")
                        check(model.calls.empty(), "An app-only request called the model")

                # A text-only launch decision becomes exactly one local
                # action. Only a subsequent request may inspect the result.
                goal = "Use Pixel Editor to inspect the title"
                client.say(goal)
                model.choose_application(goal, "Pixel Editor")
                step = client.expect("action", action={"type": "launch_app", "app": {"installed": "Pixel Editor"}})
                check(step["action_id"].startswith("direct-check-open-"), "Missing tool launch guard")
                client.expect("action_result", action_id=step["action_id"], status="done")
                model.request(goal, fast=True, progress=True)(text="Title checked")
                client.done("Title checked")
                check(model.calls.empty(), "A tool repeated the launch")

                # A recognized localized commitment in a native call
                # must reach the same mandatory review before any input.
                client.say("Inspect the current page")
                _, _, raw, reply = receive(model.calls, "localized tool intent")
                names = [t["function"]["name"] for t in json.loads(raw)["tools"]]
                check("click" in names, "Click was not offered")
                reply.put((("click", {"x": 88, "y": 55, "intent": "提交填写内容"}), 0))
                client.expect("model_text", final=False, text="Preparing to click")
                review = client.expect("confirm", action=CLICK)
                check("submit a form" in review["reason"], "Lost localized form review")
                client.send("confirm", action_id=review["action_id"], approved=False)
                client.expect("settled", action_id=review["action_id"])
                client.expect("turn_done")

                # Focus the address bar without a guessed click. Only the
                # model can propose the actual input on the post-focus frame.
                # A subsequent form submission still needs review.
                goal = "Open the browser and search for cloud maps"
                client.say(goal)
                step = client.expect("action", action={"type": "launch_app", "app": "default_browser"})
                client.expect("action_result", action_id=step["action_id"], status="done")
                query = {"type": "type_text", "text": "cloud maps"}
                focus = {"type": "key", "combo": "cmd+l", "repeat": 1}
                enter = {"type": "key", "combo": "return", "repeat": 1}
                step = client.expect("action", action=focus)
                check(step["action_id"].startswith("direct-check-"), "Unprotected shortcut")
                client.expect("action_result", action_id=step["action_id"], status="done")
                for intent, expected in [("type_query", query), ("submit_search", enter)]:
                    if expected == enter:
                        # Reject the entire malformed response before asking
                        # about a new frame. Never replay the typed query.
                        model.request(goal, fast=True, progress=True)(unexpected_field=True)
                    caption = "提交搜索词" if expected == enter else "输入关键词"
                    model.request(goal, fast=True, progress=True)(text=caption, intent=intent, action=expected)
                    client.expect("model_text", final=False, text=caption)
                    step = client.expect("action", action=expected)
                    check(step["action_id"].startswith("direct-check-"), "Unprotected search action")
                    client.expect("action_result", action_id=step["action_id"], status="done")
                # A provider can use the offered tool spelling inside an
                # action envelope. It must still go through form review.
                model.request(goal, fast=True, progress=True)(
                    intent="submit_form", action={"type": "press_key", "combo": "return"})
                client.expect("model_text", final=False, text="Preparing a key press")
                review = client.expect("confirm", action=enter)
                client.send("confirm", action_id=review["action_id"], approved=False)
                client.expect("settled", action_id=review["action_id"])
                client.expect("turn_done")
        gateway.expect("session_ended", session_id=session)
    check(model.calls.empty(), "The gateway retried an already finished turn")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    binaries = Path(__file__).resolve().parents[1] / "target" / "debug"
    suffix = ".exe" if os.name == "nt" else ""
    parser.add_argument("--gateway", type=Path, default=binaries / ("kotodama-gateway" + suffix))
    parser.add_argument("--client", type=Path, default=binaries / ("kotodama" + suffix))
    parser.add_argument("--check-budget", action="store_true", help="check time limit (~60s)")
    args = parser.parse_args()
    args.gateway = args.gateway.resolve()
    args.client = args.client.resolve()
    for binary in (args.gateway, args.client):
        if not binary.is_file():
            parser.error(f"Missing prebuilt binary: {binary}")
    with tempfile.TemporaryDirectory(prefix="kotodama-smoke-") as temp, Model() as model:
        threading.Thread(target=model.serve_forever, daemon=True).start()
        try:
            smoke(args, Path(temp), model)
        finally:
            model.shutdown()
    budget = "token and time limits" if args.check_budget else "token limit"
    print(f"PASS: direct JPEG, guidance, captions, speed, approval/denial, correction, stop, "
          f"follow-up, halfway pause, {budget}")


if __name__ == "__main__":
    main()
