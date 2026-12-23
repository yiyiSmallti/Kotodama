"""Plays Realtime-Bench episodes through the Kotodama gateway.

`tide run` starts this once per episode. It starts a model server (player.py, or yours with
--model) and a gateway, and is the desktop client between the gateway and the benchmark:

    tide  <- HTTP: look, act, cancel ->  play.py  <- client protocol ->  gateway  <->  model

It stands in for the `kotodama` client: the benchmark's screen comes as PNG over HTTP, and the
actions go back the same way, so there is no real desktop here to capture or click. What the client
promises the model holds here too: actions run one after the other, crops are 1:1, and an action
planned before a big change of the screen comes back `stale`.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import io
import json
import os
import shutil
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from collections import OrderedDict, deque
from dataclasses import dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parents[1]))

from PIL import Image  # noqa: E402
from websockets.asyncio.client import connect  # noqa: E402
from websockets.exceptions import ConnectionClosed  # noqa: E402

from kotodama_model import Frame, Kind, encode  # noqa: E402

TIDE_PROTOCOL = "0.3.0"
MAX_EDGE = 1280  # long edge of stream frames and crops, as in the client
STALE_FRACTION = 0.3  # as `stale_threshold` of the client
MAX_ACTION_S = 10.0  # the longest wait or hold the benchmark takes
ARROWS = {"up": "ArrowUp", "down": "ArrowDown", "left": "ArrowLeft", "right": "ArrowRight"}


class Unsupported(ValueError):
    """An action the benchmark has no counterpart for."""


# ------------------------------------------------------------------ benchmark


class Tide:
    """One episode's HTTP interface."""

    def __init__(self, address: str, token: str):
        self.address = address.rstrip("/")
        self.headers = {
            "Authorization": f"Bearer {token}",
            "Realtime-Protocol-Version": TIDE_PROTOCOL,
            "Content-Type": "application/json",
        }
        self.opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))  # it is local

    def _call(self, path: str, body: dict | None) -> dict:
        data = None if body is None else json.dumps(body).encode()
        with self.opener.open(urllib.request.Request(self.address + path, data, self.headers)) as r:
            return json.load(r)

    async def call(self, path: str, body: dict | None = None) -> dict:
        return await asyncio.to_thread(self._call, path, body)


def to_tide(action: dict, to_screen) -> dict:
    """A Kotodama action as the benchmark's; ``to_screen`` maps a point to desktop pixels."""
    a, t, p = action, action["type"], {}

    def at(key: str = "at") -> dict:
        if a.get(key) is None:
            return {}
        x, y = to_screen(a[key])
        return {"x": x, "y": y}

    if a.get("modifiers"):
        p["modifier"] = "+".join(a["modifiers"])
    if t == "click":
        count, button = a.get("count", 1), a.get("button", "left")
        if count == 1:
            return {"type": "click", "parameters": {**at(), "button": button, **p}}
        if count in (2, 3) and button == "left":
            return {"type": ("double_click", "triple_click")[count - 2], "parameters": {**at(), **p}}
        raise Unsupported(f"{count} clicks with the {button} button")
    if t == "mouse_move":
        return {"type": "move", "parameters": at("to")}
    if t in ("mouse_down", "mouse_up"):
        return {"type": t, "parameters": {"button": a.get("button", "left")}}
    if t == "drag":
        (x1, y1), (x2, y2) = to_screen(a["from"]), to_screen(a["to"])
        return {"type": "drag", "parameters": {"x1": x1, "y1": y1, "x2": x2, "y2": y2, **p}}
    if t == "scroll":
        n = a["amount"]
        dx, dy = {"up": (0, n), "down": (0, -n), "left": (-n, 0), "right": (n, 0)}[a["direction"]]
        return {"type": "scroll", "parameters": {**at(), "dx": dx, "dy": dy}}
    if t == "type_text":
        return {"type": "type", "parameters": {"text": a["text"]}}
    if t in ("key", "hold_key"):
        key = "+".join(ARROWS.get(k.strip().lower(), k.strip()) for k in a["combo"].split("+"))
        if t == "key":
            return {"type": "key", "parameters": {"key": key, "repeat": a.get("repeat", 1)}}
        return {"type": "hold_key", "parameters": {"key": key, "duration": seconds(a)}}
    if t == "wait":
        return {"type": "wait", "parameters": {"duration": seconds(a)}}
    raise Unsupported(f"action {t!r}")


def seconds(action: dict) -> float:
    s = action["duration_ms"] / 1000
    if s > MAX_ACTION_S:
        raise Unsupported(f"{s:g} s is longer than the {MAX_ACTION_S:g} s the benchmark takes")
    return s


# --------------------------------------------------------------------- client


@dataclass
class Shown:
    """The newest frame: the benchmark's id for it and its full-resolution picture."""

    frame_id: str
    image: Image.Image


def fit(w: int, h: int) -> tuple[int, int, float]:
    s = min(MAX_EDGE / max(w, h), 1.0)
    return max(int(w * s), 1), max(int(h * s), 1), s


def jpeg(image: Image.Image, quality: int) -> bytes:
    b = io.BytesIO()
    image.save(b, "JPEG", quality=quality)
    return b.getvalue()


class Desktop:
    """The client's side of one session: the benchmark's screen and hands, for the gateway."""

    def __init__(self, tide, ws, sheet: dict):
        self.tide, self.ws, self.sheet = tide, ws, sheet
        self.screen = (sheet["screen"]["width"], sheet["screen"]["height"])
        self.stream = fit(*self.screen)[:2]
        self.shown: Shown | None = None
        self.next_seq = 1
        self.frame_ids: OrderedDict[int, str] = OrderedDict()  # stream frame -> benchmark frame
        self.big_change = 0  # the first frame after the last big change of the screen
        self.look_signature: bytes | None = None
        self.crops: OrderedDict[str, dict] = OrderedDict()
        self.queue: deque[dict] = deque()
        self.queued = asyncio.Event()
        self.running: str | None = None
        self.settled: dict[str, asyncio.Future] = {}
        self.ready = asyncio.Event()  # the model said something: it is up
        self.ended = asyncio.Event()
        self.model_error: str | None = None
        self.counts: dict[str, int] = {}

    async def send(self, **m) -> None:
        await self.ws.send(json.dumps(m, ensure_ascii=False))

    async def hello(self) -> None:
        w, h = self.screen
        rules = [f"The episode ends by itself after {self.sheet['time_limit_s']:g} s. Nobody can answer questions."]
        if self.sheet.get("keys"):
            rules.append("The only keys that work: " + ", ".join(self.sheet["keys"]) + ".")
        await self.send(
            type="hello",
            protocol=1,
            stream={
                "geometry": {
                    "screen": {"width": w, "height": h},
                    "stream": {"width": self.stream[0], "height": self.stream[1]},
                },
                "max_fps": self.sheet["input_fps"],
                "idle_fps": self.sheet["input_fps"],
                "platform": "Realtime-Bench, Linux desktop",
            },
            instructions=" ".join(rules),
        )

    # ---- the eyes

    async def watch(self) -> None:
        """Looks until the episode ends. The first look starts its clock."""
        look = await self.tide.call("/look", {})
        await self.see(look)
        await self.send(type="user_text", text=self.sheet["goal"], ts_us=0)
        while not self.ended.is_set():
            await self.see(await self.tide.call("/look", {"newer_than": self.shown.frame_id}))

    async def see(self, look: dict) -> None:
        if look["kind"] == "ended":
            print(f"ended: {look.get('cause')}", flush=True)
            self.ended.set()
            return
        if self.shown is None or look["frame_id"] != self.shown.frame_id:
            await self.show(look)
        for r in look.get("results") or ():
            self.settle(r["action_id"], r["execution"])
        for m in look.get("user_messages") or ():
            await self.send(type="user_text", text=m["text"], ts_us=self.ts(look))

    @staticmethod
    def ts(look: dict) -> int:
        return max(int(look["captured_at"]["seconds"] * 1e6), 0)

    async def show(self, look: dict) -> None:
        def picture():
            image = Image.open(io.BytesIO(base64.urlsafe_b64decode(look["screenshot"]["data"]))).convert("RGB")
            small = image if image.size == self.stream else image.resize(self.stream, Image.LANCZOS)
            # The client's change detector: the mean brightness of cells of 32 px.
            cells = image.convert("L").resize(
                (max(image.width // 32, 1), max(image.height // 32, 1)), Image.BOX
            )
            return image, jpeg(small, 80), cells.tobytes()

        image, data, signature = await asyncio.to_thread(picture)
        seq, self.next_seq = self.next_seq, self.next_seq + 1
        if self.look_signature is not None:
            moved = sum(abs(a - b) > 6 for a, b in zip(signature, self.look_signature))
            if moved / len(signature) >= STALE_FRACTION:
                self.big_change = seq
        self.look_signature = signature
        self.shown = Shown(look["frame_id"], image)
        self.frame_ids[seq] = look["frame_id"]
        while len(self.frame_ids) > 256:
            self.frame_ids.popitem(last=False)
        await self.ws.send(encode(Kind.VIDEO, Frame(seq, self.ts(look), *self.stream, data)))

    # ---- the hands

    async def act(self) -> None:
        """Runs the queued actions, one after the other: the benchmark would drop one that waits
        when a newer one comes."""
        while True:
            while not self.queue:
                self.queued.clear()
                await self.queued.wait()
            m = self.queue.popleft()
            self.running = m["action_id"]
            status, error = await self.run(m)
            self.running = None
            await self.report(m["action_id"], status, error)

    async def run(self, m: dict) -> tuple[str, str | None]:
        seq = m.get("frame_seq")
        if seq is not None and seq < self.big_change:
            return "stale", f"screen changed substantially at frame {self.big_change}, after frame {seq}"
        try:
            action = to_tide(m["action"], self.mapper(m.get("crop")))
        except Unsupported as e:
            return "failed", str(e)
        settled = self.settled[m["action_id"]] = asyncio.get_running_loop().create_future()
        try:
            receipt = await self.tide.call(
                "/act",
                {
                    "action_id": m["action_id"],
                    "action": action,
                    "seat_id": self.sheet["seat_id"],
                    "basis_frame_id": self.frame_ids.get(seq) or self.shown.frame_id,
                },
            )
            if receipt["kind"] == "ended":
                return "cancelled", "the episode ended"
            if receipt["kind"] == "rejected":
                return "failed", receipt["error"]["reason"]
            if receipt["kind"] == "settled":
                self.settle(m["action_id"], receipt["execution"])
            done = await settled
        except urllib.error.HTTPError as e:  # it does not take the action as it is
            return "failed", e.read().decode()[:300]
        finally:
            self.settled.pop(m["action_id"], None)
        if done["status"] in ("applied", "wait"):
            return "done", None
        cancelled = done["status"] in ("cancelled", "superseded") or done["status"].startswith("not_applied")
        return "cancelled" if cancelled else "failed", done.get("detail") or done["status"]

    def mapper(self, crop_id: str | None):
        if crop_id is None:
            (ox, oy), sx, sy = (0, 0), self.screen[0] / self.stream[0], self.screen[1] / self.stream[1]
        elif crop_id in self.crops:
            c = self.crops[crop_id]
            r = c["screen_rect"]
            (ox, oy), sx, sy = (r["x"], r["y"]), 1 / c["scale"], 1 / c["scale"]
        else:
            raise Unsupported(f"unknown crop {crop_id}")
        w, h = self.screen
        return lambda p: (
            min(max(round(ox + p["x"] * sx), 0), w - 1),
            min(max(round(oy + p["y"] * sy), 0), h - 1),
        )

    def settle(self, action_id: str, execution: dict) -> None:
        f = self.settled.get(action_id)
        if f and not f.done():
            f.set_result(execution)

    async def report(self, action_id: str, status: str, error: str | None = None) -> None:
        self.counts[status] = self.counts.get(status, 0) + 1
        print(f"{action_id}: {status}" + (f" ({error})" if error else ""), flush=True)
        m = {"type": "action_result", "action_id": action_id, "status": status, "ts_us": 0}
        if error:
            m["error"] = error
        if status == "done":
            m["after_frame_seq"] = self.next_seq
        await self.send(**m)

    async def cancel(self, ids: list[str]) -> None:
        """Drops queued actions (all without ``ids``); one the benchmark has is called back."""
        dropped = [m for m in self.queue if not ids or m["action_id"] in ids]
        for m in dropped:
            self.queue.remove(m)
        for m in dropped:
            await self.report(m["action_id"], "cancelled")
        if self.running and (not ids or self.running in ids):
            await self.tide.call("/cancel", {"action_ids": [self.running]})

    async def crop(self, m: dict) -> None:
        if self.shown is None:
            return await self.send(type="crop_failed", req_id=m["req_id"], error="no frame yet")
        image, seq = self.shown.image, self.next_seq - 1
        r, (w, h) = m["rect"], self.screen
        sx, sy = w / self.stream[0], h / self.stream[1]
        x0, y0 = max(int(r["x"] * sx), 0), max(int(r["y"] * sy), 0)
        x1, y1 = min(round((r["x"] + r["w"]) * sx), w), min(round((r["y"] + r["h"]) * sy), h)
        if x1 <= x0 or y1 <= y0:
            return await self.send(type="crop_failed", req_id=m["req_id"], error="outside the screen")
        cut = image.crop((x0, y0, x1, y1))
        cw, ch, scale = fit(*cut.size)
        if scale < 1:
            cut = cut.resize((cw, ch), Image.LANCZOS)
        info = {
            "req_id": m["req_id"],
            "crop_seq": len(self.crops),
            "rect": r,
            "screen_rect": {"x": x0, "y": y0, "w": x1 - x0, "h": y1 - y0},
            "width": cw,
            "height": ch,
            "scale": scale,
            "frame_seq": seq,
            "changed_since_request": (m.get("frame_seq") or seq) < self.big_change,
            "ts_us": 0,
        }
        self.crops[m["req_id"]] = info
        await self.send(type="crop", **info)
        await self.ws.send(encode(Kind.CROP, Frame(info["crop_seq"], 0, cw, ch, jpeg(cut, 90))))

    # ---- the gateway's messages

    async def listen(self) -> None:
        async for raw in self.ws:
            if isinstance(raw, bytes):
                continue  # the model's voice: nobody listens
            m = json.loads(raw)
            t = m["type"]
            if t == "action":
                self.queue.append(m)
                self.queued.set()
            elif t == "cancel":
                await self.cancel(m["action_ids"])
            elif t == "request_crop":
                await self.crop(m)
            elif t == "confirm_action":
                # Nobody sits here to be asked, and the desktop is a sandbox made for the task.
                print(f"{m['action_id']}: approved without a human ({m['reason']})", flush=True)
                await self.send(type="confirm_reply", action_id=m["action_id"], approved=True)
            elif t == "assistant_text":
                print(f"model: {m['text']}", flush=True)
                self.ready.set()
            elif t == "escalate":
                print(f"model gives up: {m['reason']}", flush=True)
            elif t == "error":
                print(f"gateway: {m['message']}", flush=True)
                self.model_error = m["message"]
                self.ready.set()


async def episode(tide, gateway_url: str, wait_ready_s: float) -> dict[str, int]:
    """Plays one episode; returns how many actions came to which end."""
    sheet = await tide.call("/sheet")  # reading it starts nothing
    if sheet["rules"] != "streaming":
        raise SystemExit("run the benchmark with --ak interaction_mode=streaming")
    async with connect(gateway_url, max_size=None, compression=None, proxy=None) as ws:
        d = Desktop(tide, ws, sheet)
        await d.hello()
        jobs = [asyncio.create_task(d.listen())]
        try:
            if wait_ready_s:
                # Before the first look: a slow start or a wrong key costs no time of the episode.
                await asyncio.wait_for(d.ready.wait(), wait_ready_s)
                if d.model_error:
                    raise SystemExit(f"the model is not up: {d.model_error}")
            jobs += [asyncio.create_task(d.act()), asyncio.create_task(d.watch())]
            await asyncio.wait(jobs, return_when=asyncio.FIRST_COMPLETED)
            if not d.ended.is_set():
                for j in jobs:
                    if j.done():
                        j.result()
                raise SystemExit("the gateway closed the connection before the end")
            return d.counts
        finally:
            for j in jobs:
                j.cancel()
            await asyncio.gather(*jobs, return_exceptions=True)


# ------------------------------------------------------------------- launcher


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


async def wait_port(port: int, process: subprocess.Popen, what: str) -> None:
    end = time.monotonic() + 30
    while time.monotonic() < end:
        if process.poll() is not None:
            raise SystemExit(f"{what} exited with code {process.returncode}, see its log")
        try:
            _, w = await asyncio.open_connection("127.0.0.1", port)
            w.close()
            return
        except OSError:
            await asyncio.sleep(0.05)
    raise SystemExit(f"{what} does not listen")


async def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0], allow_abbrev=False)
    ap.add_argument("--env", required=True, help="the episode's address ({address})")
    ap.add_argument("--token", required=True, help="the episode's token ({token})")
    ap.add_argument("--gateway", default=shutil.which("kotodama-gateway"), help="the kotodama-gateway binary")
    ap.add_argument("--model", help="ws:// URL of a model server of yours, instead of player.py")
    ap.add_argument("--logs", type=Path, default=Path("."), help="where logs and the recording go ({agent_dir})")
    ap.add_argument("--record", action="store_true", help="record the session for kotodama-train")
    a, player_args = ap.parse_known_args()  # the rest is player.py's
    if not a.gateway:
        ap.error("kotodama-gateway is not on PATH: give --gateway")
    a.logs.mkdir(parents=True, exist_ok=True)

    children: list[subprocess.Popen] = []

    def launch(name: str, argv: list[str]) -> subprocess.Popen:
        with (a.logs / f"{name}.log").open("wb") as log:
            p = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)
        children.append(p)
        return p

    try:
        model = a.model
        if model is None:
            port = free_port()
            p = launch("player", [sys.executable, str(HERE / "player.py"), "--port", str(port), *player_args])
            await wait_port(port, p, "player.py")
            model = f"ws://127.0.0.1:{port}"
        port = free_port()
        argv = [os.path.abspath(a.gateway), "--listen", f"127.0.0.1:{port}", "--model", model]
        if a.record:
            argv += ["--record", str((a.logs / "sessions").resolve())]
        await wait_port(port, launch("gateway", argv), "the gateway")
        try:
            counts = await episode(Tide(a.env, a.token), f"ws://127.0.0.1:{port}", 0 if a.model else 60)
        except ConnectionClosed as e:
            raise SystemExit(f"the gateway hung up: {e}") from None
        print(f"actions: {json.dumps(counts)}", flush=True)
    finally:
        for p in reversed(children):
            p.terminate()
        for p in children:
            try:
                p.wait(5)
            except subprocess.TimeoutExpired:
                p.kill()


if __name__ == "__main__":
    asyncio.run(main())
