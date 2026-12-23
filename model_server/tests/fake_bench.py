"""A stand-in for an episode of Realtime-Bench: the same MCP tools, with the same words, and a small game.

    python tests/fake_bench.py --gateway ws://127.0.0.1:7878

plays it with the model behind that gateway, through ``examples/realtime_bench.py``,
to try both before a real episode. Standard library and Pillow only.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import io
import json
import logging
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from PIL import Image, ImageDraw

SIZE = (1280, 720)
TOKEN = "0123abcd"


class Buttons:
    """Click each green button while it is there, and never a red one."""

    goal = (
        "Coloured buttons appear on the grey screen one after another, each for a few seconds and each "
        "somewhere else. Click every green button once while it is there. Never click a red one. "
        "The game is won when three green buttons have been clicked."
    )
    half = (90, 45)

    def __init__(self, shown_s: float = 9.0, gap_s: float = 1.5):
        self.shown_s, self.period = shown_s, shown_s + gap_s
        self.gap_s = gap_s
        self.places = [
            ((300, 200), "green"), ((950, 520), "green"), ((640, 360), "red"),
            ((1000, 160), "green"), ((250, 560), "green"), ((640, 200), "green"),
        ]  # fmt: skip
        self.hit: set[int] = set()
        self.verdict: str | None = None
        self.log: list[tuple[float, str]] = []

    def button(self, t: float) -> int | None:
        i, within = divmod(t, self.period)
        return int(i) if i < len(self.places) and within >= self.gap_s and i not in self.hit else None

    def draw(self, t: float) -> Image.Image:
        image = Image.new("RGB", SIZE, (90, 90, 90))
        d = ImageDraw.Draw(image)
        d.text((560, 20), f"clicked: {len(self.hit)} of 3", fill="white")
        if (i := self.button(t)) is not None:
            (x, y), color = self.places[i]
            (w, h) = self.half
            d.rectangle((x - w, y - h, x + w, y + h), fill={"green": (0, 170, 0), "red": (210, 0, 0)}[color])
        return image

    def do(self, t: float, action: dict) -> None:
        if action["action"] not in ("click", "double_click", "triple_click") or "x" not in action:
            return
        i = self.button(t)
        if i is None:
            self.log.append((t, "clicked nothing"))
            return
        (x, y), color = self.places[i]
        if abs(action["x"] - x) > self.half[0] or abs(action["y"] - y) > self.half[1]:
            self.log.append((t, f"missed {color}"))
        elif color == "red":
            self.verdict = "lost"
        else:
            self.hit.add(i)
            self.log.append((t, "hit"))
            if len(self.hit) == 3:
                self.verdict = "won"


class FakeBench:
    """One episode under the streaming rules. A context manager; ``address`` is its server's."""

    def __init__(self, game=None, *, seconds=65.0, fps=4.0, takes_s=0.1, streaming=True, messages=()):
        self.game = game or Buttons()
        self.seconds, self.fps, self.takes_s = seconds, fps, takes_s
        self.streaming = streaming
        self.messages = sorted(messages)  # (second, text)
        self.news = threading.Condition()
        self.started: float | None = None
        self.newest: tuple[float, bytes] | None = None  # when, PNG
        self.given: dict[int, float] = {}  # FRAME number -> when it was captured
        self.actions: dict[str, dict] = {}
        self.waiting: str | None = None
        self.untold: list[str] = []
        self.statuses: dict[str, str] = {}
        self.calls: list[tuple[str, dict]] = []
        self.ended: str | None = None

    # ---- the world

    def now(self) -> float:
        return time.monotonic() - self.started

    def begin(self) -> None:
        self.started = time.monotonic()
        self.capture()
        for part in (self.film, self.execute):
            threading.Thread(target=part, daemon=True).start()

    def capture(self) -> None:
        t, out = self.now(), io.BytesIO()
        self.game.draw(t).save(out, "PNG")
        with self.news:
            self.newest = (t, out.getvalue())
            while self.messages and self.messages[0][0] <= t:
                self.untold.append(f"MESSAGE FROM THE USER ({t:.1f} s into the episode): {self.messages.pop(0)[1]}")
            if self.game.verdict:
                self.ended = "the task is over"
            elif t >= self.seconds:
                self.ended = "the time limit was reached"
            self.news.notify_all()

    def film(self) -> None:
        while not self.ended:
            time.sleep(1 / self.fps)
            self.capture()

    def execute(self) -> None:
        while True:
            with self.news:
                self.news.wait_for(lambda: self.waiting or self.ended)
                if self.ended:
                    return
                name, self.waiting = self.waiting, None
            time.sleep(self.takes_s)
            self.game.do(self.now(), self.actions[name])
            with self.news:
                self.settle(name, "applied")

    def settle(self, name: str, status: str) -> None:
        self.statuses[name] = status
        said = json.dumps(self.actions[name], sort_keys=True)
        self.untold.append(f"Result of action {name} {said}: {status}.")
        self.news.notify_all()

    # ---- the tools: text, image, is it an error

    def tools(self) -> list[str]:
        return ["task", "look", "gui_action"] + ["cancel"] * self.streaming

    def task(self) -> tuple[str, bytes | None, bool]:
        return (
            f"GOAL\n{self.game.goal}\n\nRULES\nStreaming: the game runs on while you think.\n"
            f"Clock: real time. The episode lasts {self.seconds:g} s from your first look, and the world keeps "
            "moving while you think.\nThe referee ends the episode, not you.\n\n"
            "SCREEN: a 1920x1080 desktop, sent scaled down. Coordinates are pixels of the frame image the "
            "action names, from its top-left corner.\nKEYS the task declares: ArrowLeft, Space.",
            None,
            False,
        )  # fmt: skip

    def look(self, newer_than: int | None = None) -> tuple[str, bytes | None, bool]:
        if self.started is None:
            self.begin()
        with self.news:
            if newer_than is not None:
                since = self.given[newer_than]
                self.news.wait_for(lambda: self.newest[0] > since or self.untold or self.ended)
            if self.ended:
                return self.end()
            t, png = self.newest
            number = len(self.given)
            if self.given.get(number) != t:
                number += 1
                self.given[number] = t
            left = max(0.0, self.seconds - t)
            lines, self.untold = self.untold, []
            lines.append(f"FRAME {number}: {SIZE[0]}x{SIZE[1]} screenshot, {left:.1f} s left.")
            return "\n".join(lines), png, False

    def gui_action(self, **action) -> tuple[str, bytes | None, bool]:
        with self.news:
            if self.ended:
                return self.end()
            if action["frame"] not in self.given:
                return f"Not executed: there is no FRAME {action['frame']}; look first.", None, True
            name = f"mcp-{len(self.actions) + 1}"
            self.actions[name] = action
            if self.waiting:
                self.settle(self.waiting, "superseded, a newer action replaced it")
            self.waiting = name
            self.news.notify_all()
            said = f"Received: action {name}, on FRAME {action['frame']}. Its result comes with a later look."
            return said, None, False

    def cancel(self, action_ids: list[str]) -> tuple[str, bytes | None, bool]:
        with self.news:
            gone = [i for i in action_ids if i == self.waiting]
            for i in gone:
                self.waiting = None
                self.settle(i, "cancelled: cancelled_call")
            kept = [i for i in action_ids if i not in gone]
            text = f"Cancelled: {', '.join(gone) or 'none'}. Started or done already, so kept: "
            return text + f"{', '.join(kept) or 'none'}.", None, False

    def end(self) -> tuple[str, bytes | None, bool]:
        lines, self.untold = self.untold, []
        lines.append(f"The episode has ended: {self.ended}. Stop now; do not call any more tools.")
        return "\n".join(lines), None, False

    # ---- MCP

    def answer(self, method: str, params: dict) -> dict:
        if method == "initialize":
            info = {"name": "fake", "version": "1"}
            return {"protocolVersion": params["protocolVersion"], "capabilities": {"tools": {}}, "serverInfo": info}
        if method == "tools/list":
            return {"tools": [{"name": n, "inputSchema": {"type": "object"}} for n in self.tools()]}
        name, arguments = params["name"], params["arguments"]
        self.calls.append((name, arguments))
        text, png, error = getattr(self, name)(**arguments)
        content = [{"type": "text", "text": text}]
        if png:
            content.append({"type": "image", "data": base64.b64encode(png).decode(), "mimeType": "image/png"})
        return {"content": content, "isError": error}

    def __enter__(self) -> FakeBench:
        bench = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            disable_nagle_algorithm = True

            def do_POST(self) -> None:
                msg = json.loads(self.rfile.read(int(self.headers["content-length"])))
                status, body = 202, b""
                if self.headers["authorization"] != f"Bearer {TOKEN}" or self.path != "/mcp":
                    status = 401
                elif "id" in msg:
                    result = bench.answer(msg["method"], msg.get("params") or {})
                    status, body = 200, json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}).encode()
                self.send_response(status)
                self.send_header("content-type", "application/json")
                self.send_header("mcp-session-id", "s1")
                self.send_header("content-length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_) -> None:
                pass

        self.http = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.http.daemon_threads = True
        self.address = f"http://127.0.0.1:{self.http.server_port}"
        threading.Thread(target=self.http.serve_forever, daemon=True).start()
        return self

    def __exit__(self, *_) -> None:
        with self.news:
            self.ended = self.ended or "the run was stopped"
            self.news.notify_all()
        self.http.shutdown()
        self.http.server_close()


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--gateway", default="ws://127.0.0.1:7878")
    ap.add_argument("--fps", type=float, default=4.0, help="frames a second, as with --ak fps= in the benchmark")
    a = ap.parse_args()
    sys.path.insert(0, str(Path(__file__).parents[1] / "examples"))
    import realtime_bench

    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(message)s", stream=sys.stdout)
    logging.getLogger("httpx").setLevel(logging.WARNING)
    with FakeBench(fps=a.fps) as bench:
        asyncio.run(realtime_bench.play(bench.address, TOKEN, a.gateway))
    game = bench.game
    print(f"{game.verdict or 'not finished'}: {len(game.hit)} of 3 buttons; {game.log}", flush=True)
    return 0 if game.verdict == "won" else 1


if __name__ == "__main__":
    sys.exit(main())
