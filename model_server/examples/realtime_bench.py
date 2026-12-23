"""Adapter: Kotodama plays an episode of Realtime-Bench (https://realtimeagents.org).

    pip install -e ".[llm]" pillow
    python examples/vllm_sensevoice.py --asr none --llm <url> --model <name>    # or any model server
    kotodama-gateway --unsafe-allow-all --model ws://127.0.0.1:9000             # the desktop is a sandbox
    uv run tide run -i <task> --agent-card <card> --ak interaction_mode=streaming \\
      --agent-command "python $PWD/examples/realtime_bench.py --env {address} --token {token}"

It takes the place of the desktop client: the gateway and the model behind it
see a desktop like any other. An episode's MCP server gives the screen and
takes the mouse and keyboard:

* ``look`` -> video frames. The number of a frame in the benchmark is its
  ``seq`` here, so that an action names the frame it was decided on in both.
* ``action`` -> ``gui_action``, one at a time: the benchmark lets a new action
  replace one that still waits, while Kotodama promises to run all in order.
* the goal -> ``user_text``. A model may end its turn before the episode is
  over; it is then given the goal again until the benchmark says that it ended.

The model gets nothing but the goal, the time left, the declared keys and the
screen. Not taken over from the real client: the check for a stale frame, and
crops in more detail than the frames have, which the benchmark does not offer.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import io
import itertools
import json
import logging
import os
import re
import statistics
import sys
import time
from collections import Counter, OrderedDict
from dataclasses import dataclass, field

import httpx
from PIL import Image
from websockets.asyncio.client import connect
from websockets.exceptions import ConnectionClosed, WebSocketException

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from kotodama_model import Frame, Kind, encode  # noqa: E402

log = logging.getLogger("realtime_bench")

MAX_S = 10.0  # what one gui_action may last
RESULT_S = 30.0  # longer than any action: then its result is lost
MAX_REPEAT = 100

INSTRUCTIONS = """This is a timed task on a live screen, and nobody is there to answer questions. The screen goes on \
changing while you think, so act quickly, and at the right moment: when you have to wait for something, wait \
briefly and look again. Go on until the goal is reached; you are told when the time is up."""


class Ended(Exception):
    """The benchmark ended the episode."""


class BenchError(Exception):
    """The episode cannot be played."""


class Gone(BenchError):
    """The benchmark's server does not answer."""


# ---------------------------------------------------------------- the benchmark's side


class Mcp:
    """The little of an MCP client (Streamable HTTP) that calling tools takes."""

    def __init__(self, url: str, token: str):
        self.url = url
        self.headers = {
            "authorization": f"Bearer {token}",
            "accept": "application/json, text/event-stream",
        }
        # A look may wait for as long as nothing happens on the screen.
        self.http = httpx.AsyncClient(timeout=httpx.Timeout(None, connect=10), trust_env=False)
        self._ids = itertools.count(1)

    async def _post(self, method: str, params: dict | None = None, *, reply: bool = True) -> dict:
        msg: dict = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        if reply:
            msg["id"] = next(self._ids)
        try:
            r = await self.http.post(self.url, json=msg, headers=self.headers)
        except httpx.TransportError as e:
            raise Gone(f"{method}: {e or type(e).__name__}") from None
        if r.status_code >= 300:
            raise Gone(f"{method}: HTTP {r.status_code} {r.text[:200]}")
        if session := r.headers.get("mcp-session-id"):
            self.headers["mcp-session-id"] = session
        if not reply:
            return {}
        if r.headers.get("content-type", "").startswith("text/event-stream"):
            events = re.split(r"\r?\n\r?\n", r.text)
            data = ["\n".join(x[5:].lstrip() for x in e.splitlines() if x.startswith("data:")) for e in events]
            answers = [json.loads(d) for d in data if d]
        else:
            answers = [r.json()]
        for a in answers:
            if a.get("id") == msg["id"]:
                if "error" in a:
                    raise BenchError(f"{method}: {a['error'].get('message')}")
                return a["result"]
        raise BenchError(f"{method}: no answer")

    async def open(self) -> set[str]:
        """Returns the names of the tools."""
        info = {"name": "kotodama", "version": "1"}
        r = await self._post(
            "initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": info}
        )
        self.headers["mcp-protocol-version"] = r["protocolVersion"]
        await self._post("notifications/initialized", reply=False)
        return {t["name"] for t in (await self._post("tools/list"))["tools"]}

    async def call(self, tool: str, **arguments) -> tuple[str, bytes | None, bool]:
        """The text of the answer, its image, and whether it is an error."""
        r = await self._post("tools/call", {"name": tool, "arguments": arguments})
        text = "\n".join(c["text"] for c in r["content"] if c["type"] == "text")
        image = next((base64.b64decode(c["data"]) for c in r["content"] if c["type"] == "image"), None)
        return text, image, bool(r.get("isError"))

    async def close(self) -> None:
        await self.http.aclose()


@dataclass
class Sheet:
    goal: str
    keys: str = ""
    width: int = 1280
    height: int = 720
    notes: list[str] = field(default_factory=list)


def read_sheet(text: str) -> Sheet:
    """The answer of ``task``: what of it concerns the model, and the size of the frames."""
    goal, _, rules = text.partition("GOAL\n")[2].rpartition("\n\nRULES\n")
    if not goal.strip():
        raise BenchError(f"no goal in the task: {text[:300]}")
    sheet = Sheet(goal.strip())
    if m := re.search(r"^KEYS the task declares: (.*)\.$", rules, re.M):
        sheet.keys = m[1]
    if m := re.search(r"^SCREEN: a (\d+)x(\d+) desktop", rules, re.M):
        w, h = int(m[1]), int(m[2])
        scale = min(1.0, 1280 / max(w, h))
        sheet.width, sheet.height = max(1, round(w * scale)), max(1, round(h * scale))
    if m := re.search(r"The episode lasts ([\d.]+) s", rules):
        sheet.notes.append(f"The task lasts {m[1]} s.")
    if m := re.search(r"ends after (\d+) actions", rules):
        sheet.notes.append(f"It also ends after {m[1]} actions.")
    return sheet


_NEWS = r"(?=^Result of action |^MESSAGE FROM THE USER |^FRAME \d+: |^Received: |^The episode has ended: |\Z)"
_RESULT = re.compile(r"^Result of action (\S+) ", re.M)
_MESSAGE = re.compile(rf"^MESSAGE FROM THE USER \([\d.]+ s into the episode\): (.*?)\s*{_NEWS}", re.M | re.S)
_FRAME = re.compile(r"^FRAME (\d+): \d+x\d+ screenshot(?:, ([\d.]+) s left)?\.", re.M)
_ENDED = re.compile(r"^The episode has ended: (.*?)(?:\. Stop now.*)?$", re.M)
_BROKEN = re.compile(r"^The environment failed \(.*?\) and the episode is invalid", re.M)


def read_results(text: str) -> list[tuple[str, str]]:
    """(id, status) of each action that is told to be settled."""
    out = []
    for m in _RESULT.finditer(text):
        try:
            _, end = json.JSONDecoder().raw_decode(text, m.end())
        except ValueError:
            continue
        out.append((m[1], text[end:].split("\n", 1)[0].removeprefix(": ").rstrip(".")))
    return out


# ---------------------------------------------------------------- actions

_MODIFIERS = {
    **dict.fromkeys(("shift", "shift_l"), "shift"),
    **dict.fromkeys(("ctrl", "control", "ctl", "ctrl_l", "control_l"), "ctrl"),
    **dict.fromkeys(("alt", "option", "opt", "alt_l"), "alt"),
    **dict.fromkeys(("super", "cmd", "command", "meta", "win", "windows", "super_l"), "super"),
}
# Kotodama's other names for keys -> the benchmark's.
_KEYS = {
    "return": "enter",
    "kp_enter": "enter",
    "esc": "escape",
    "del": "delete",
    "back_space": "backspace",
    "bksp": "backspace",
    "page_up": "pageup",
    "prior": "pageup",
    "page_down": "pagedown",
    "next": "pagedown",
    "minus": "-",
    " ": "space",
}


def _chord(combo: str) -> str:
    if combo.strip() in ("+", "plus") or combo.rstrip().endswith("++"):
        raise ValueError("the benchmark has no name for the + key; type it")
    keys = [k.strip().lower() if k.strip() else k for k in combo.split("+")]
    keys = [_KEYS.get(k, _MODIFIERS.get(k, k)) for k in keys]
    if not all(keys):
        raise ValueError(f"empty key in {combo!r}")
    return "+".join(keys)


def to_gui(action: dict, at=lambda p: (p["x"], p["y"])) -> list[dict]:
    """The calls of ``gui_action`` that do what a Kotodama action says.

    ``at`` maps its points to pixels of the frame. Raises ``ValueError`` for
    what the benchmark cannot do. ``wait`` is not among them: see Player.
    """
    kind = action["type"]

    def point(name: str, x: str = "x", y: str = "y") -> dict:
        p = action.get(name)
        return {} if p is None else dict(zip((x, y), at(p)))

    def held() -> dict:
        names = [str(m).lower() for m in action.get("modifiers") or ()]
        if unknown := [m for m in names if m not in _MODIFIERS]:
            raise ValueError(f"unknown modifier {unknown[0]!r}")
        return {"modifier": "+".join(_MODIFIERS[m] for m in names)} if names else {}

    if kind == "click":
        button, count = action.get("button", "left"), action.get("count", 1)
        rest = {**point("at"), **held()}
        if button == "left" and count in (2, 3):
            return [{"action": "double_click" if count == 2 else "triple_click", **rest}]
        return [{"action": "click", "button": button, **rest}] * max(1, min(count, 3))
    if kind == "mouse_move":
        return [{"action": "move", **point("to")}]
    if kind in ("mouse_down", "mouse_up"):
        return [{"action": kind, "button": action.get("button", "left")}]
    if kind == "drag":
        return [{"action": "drag", **point("from", "x1", "y1"), **point("to", "x2", "y2"), **held()}]
    if kind == "scroll":
        dx, dy = {"up": (0, 1), "down": (0, -1), "left": (-1, 0), "right": (1, 0)}[action["direction"]]
        n = max(1, int(action["amount"]))
        return [{"action": "scroll", **point("at"), "dx": dx * n, "dy": dy * n}]
    if kind == "type_text":
        return [{"action": "type", "text": action["text"]}]
    if kind == "key":
        repeat = min(max(action.get("repeat", 1), 1), MAX_REPEAT)
        return [{"action": "key", "key": _chord(action["combo"]), **({"repeat": repeat} if repeat > 1 else {})}]
    if kind == "hold_key":
        if (seconds := action["duration_ms"] / 1000) > MAX_S:
            raise ValueError(f"the benchmark holds a key for at most {MAX_S:g} s")
        return [{"action": "hold_key", "key": _chord(action["combo"]), "duration": seconds}]
    raise ValueError(f"unknown action {kind!r}")


# ---------------------------------------------------------------- between the two


class Player:
    """One episode: a desktop client to the gateway, an agent to the benchmark."""

    def __init__(self, mcp: Mcp, gateway: str, max_fps: float = 10.0, jpeg_quality: int = 85):
        self.mcp = mcp
        self.gateway = gateway
        self.max_fps = max_fps
        self.jpeg_quality = jpeg_quality
        self.start = time.monotonic()
        self.frame = 0  # the newest
        self.left: float | None = None  # seconds, when that was captured
        self.seen_at: dict[int, float] = {}  # frame -> when it came
        self.pixels: Image.Image | None = None
        self.crops: OrderedDict[str, tuple[int, int]] = OrderedDict()
        self.crop_seq = itertools.count()
        self.results: dict[str, asyncio.Future] = {}  # by the benchmark's ids
        self.queue: asyncio.Queue[tuple[int, dict]] = asyncio.Queue()
        self.epoch = 0  # goes up when the gateway cancels what is queued
        self.cancelled = asyncio.Event()
        self.running: str | None = None
        self.errands: set[asyncio.Task] = set()
        self.turn_over = asyncio.Event()
        self.said: list[str] = []  # by the user, in the middle of the task
        self.acted = 0
        self.outcomes: Counter[str] = Counter()
        self.ages: list[float] = []
        self.turns = 0
        self.why = ""

    def now_us(self) -> int:
        return int((time.monotonic() - self.start) * 1e6)

    async def send(self, **msg) -> None:
        await self.ws.send(json.dumps(msg, ensure_ascii=False))

    async def play(self) -> str:
        """Plays until the benchmark ends the episode; returns why it did."""
        tools = await self.mcp.open()
        if "cancel" not in tools:
            # The clock has not started, so nothing is lost yet.
            raise BenchError("Kotodama needs the streaming rules: add --ak interaction_mode=streaming")
        text, _, error = await self.mcp.call("task")
        if error:
            raise BenchError(text)
        self.sheet = sheet = read_sheet(text)
        log.info("goal: %s", sheet.goal)
        size = {"width": sheet.width, "height": sheet.height}
        async with connect(self.gateway, max_size=None, compression=None) as self.ws:
            instructions = [INSTRUCTIONS, *sheet.notes]
            if sheet.keys:
                instructions.append(f"Keys that the task uses: {sheet.keys}.")
            await self.send(
                type="hello",
                protocol=1,
                stream={
                    "geometry": {"screen": size, "stream": size},
                    "max_fps": self.max_fps,
                    "idle_fps": 1.0,
                    "platform": "linux",
                },
                instructions=" ".join(instructions),
            )
            # The gateway greets once it has reached the model. Only then may the clock start.
            hello = json.loads(await asyncio.wait_for(self.ws.recv(), 30))
            if hello.get("type") != "welcome":
                raise BenchError(f"the gateway answered {hello}")
            await self.look()
            parts = [asyncio.create_task(p()) for p in (self.watch, self.listen, self.act, self.ask)]
            try:
                done, _ = await asyncio.wait(parts, return_when=asyncio.FIRST_COMPLETED)
                for p in done:
                    p.result()
                raise AssertionError("a part of the player returned")
            except Ended as e:
                self.why = str(e)
                return self.why
            except ConnectionClosed:
                raise BenchError("the gateway closed the connection in the middle of the episode") from None
            finally:
                rest = [*parts, *self.errands]
                for p in rest:
                    p.cancel()
                await asyncio.gather(*rest, return_exceptions=True)

    # ---- what the benchmark tells

    async def tool(self, name: str, **arguments) -> tuple[str, bytes | None, bool]:
        """Calls a tool. Any answer may bring news of other things."""
        try:
            text, image, error = await self.mcp.call(name, **arguments)
        except Gone as e:
            if self.frame:
                # It closes its server soon after the end.
                raise Ended(f"the benchmark cannot be reached any more ({e})") from None
            raise
        if image is not None:
            await self.show(text, image)
        for message in _MESSAGE.findall(text):
            log.info("the user says: %s", message)
            self.said.append(message)
            await self.give_goal()
        for action_id, status in read_results(text):
            if not (told := self.result(action_id)).done():
                told.set_result(status)
        if m := _ENDED.search(text):
            raise Ended(m[1])
        if m := _BROKEN.search(text):
            raise BenchError(m[0])
        return text, image, error

    def result(self, action_id: str) -> asyncio.Future:
        """An action's outcome may be told before the answer that names the action."""
        return self.results.setdefault(action_id, asyncio.get_running_loop().create_future())

    async def show(self, text: str, png: bytes) -> None:
        found = _FRAME.findall(text)
        if not found:
            raise BenchError(f"a screenshot without a number: {text[:200]}")
        number, left = int(found[-1][0]), found[-1][1]
        if number <= self.frame:
            return  # something else than the screen ended the wait

        def convert() -> tuple[Image.Image, bytes]:
            image = Image.open(io.BytesIO(png)).convert("RGB")
            return image, self.jpeg(image)

        image, jpeg = await asyncio.to_thread(convert)
        if image.size != (self.sheet.width, self.sheet.height):
            raise BenchError(f"a frame of {image.size}, not {self.sheet.width}x{self.sheet.height}")
        self.pixels, self.frame, self.left = image, number, float(left) if left else None
        self.seen_at[number] = time.monotonic()
        await self.ws.send(encode(Kind.VIDEO, Frame(number, self.now_us(), *image.size, jpeg)))

    def jpeg(self, image: Image.Image) -> bytes:
        out = io.BytesIO()
        image.save(out, "JPEG", quality=self.jpeg_quality)
        return out.getvalue()

    async def look(self) -> None:
        text, _, error = await self.tool("look", **({"newer_than": self.frame} if self.frame else {}))
        if error:
            raise BenchError(text)

    async def watch(self) -> None:
        while True:
            asked = time.monotonic()
            await self.look()
            await asyncio.sleep(max(0.0, asked + 1 / self.max_fps - time.monotonic()))

    # ---- what the model has to do

    async def give_goal(self) -> None:
        """Interrupts the model if it is at something."""
        text = "\n".join([self.sheet.goal, *(f"Later the user said: {s}" for s in self.said)])
        if self.turns:
            left = f", {self.left:.0f} s left" if self.left is not None else ""
            text += f"\n(The task is still going on{left}. Go on from what the screen shows now.)"
        self.turns += 1
        self.turn_over.clear()
        await self.send(type="user_text", text=text, ts_us=self.now_us())

    async def ask(self) -> None:
        pause = 0.0
        while True:
            before, asked = self.acted, time.monotonic()
            await self.give_goal()
            await self.turn_over.wait()
            # A model that gives up at once must not be asked in a tight loop.
            idle = self.acted == before and time.monotonic() - asked < 2
            pause = min(max(pause * 2, 0.25), 2.0) if idle else 0.0
            await asyncio.sleep(pause)

    async def listen(self) -> None:
        async for raw in self.ws:
            if isinstance(raw, bytes):
                continue  # the model's voice
            m = json.loads(raw)
            kind = m["type"]
            if kind == "action":
                self.queue.put_nowait((self.epoch, m))
            elif kind == "cancel":
                self.epoch += 1
                self.cancelled.set()
                self.cancelled = asyncio.Event()
                if self.running:
                    self.take_back(self.running)
            elif kind == "request_crop":
                await self.crop(m)
            elif kind == "confirm_action":
                # Nobody is there to ask, and nothing here is real.
                log.info("approved: %s", m["reason"])
                await self.send(type="confirm_reply", action_id=m["action_id"], approved=True)
            elif kind == "turn_done":
                self.turn_over.set()
            elif kind == "assistant_text" and m.get("is_final"):
                log.info("model: %s", m["text"])
            elif kind in ("escalate", "error"):
                log.warning("%s: %s", kind, m.get("reason") or m.get("message"))
        raise BenchError("the gateway closed the connection in the middle of the episode")

    async def crop(self, m: dict) -> None:
        r = m["rect"]
        x1, y1 = max(r["x"], 0), max(r["y"], 0)
        x2, y2 = min(r["x"] + r["w"], self.sheet.width), min(r["y"] + r["h"], self.sheet.height)
        if x2 <= x1 or y2 <= y1:
            await self.send(type="crop_failed", req_id=m["req_id"], error="outside the screen")
            return
        image = self.pixels.crop((x1, y1, x2, y2))
        self.crops[m["req_id"]] = (x1, y1)
        while len(self.crops) > 32:
            self.crops.popitem(last=False)
        rect = {"x": x1, "y": y1, "w": x2 - x1, "h": y2 - y1}
        seq = next(self.crop_seq)
        await self.send(
            type="crop", req_id=m["req_id"], crop_seq=seq, rect=rect, screen_rect=rect, width=rect["w"],
            height=rect["h"], scale=1.0, frame_seq=self.frame, changed_since_request=False, ts_us=self.now_us(),
        )
        jpeg = self.jpeg(image)
        await self.ws.send(encode(Kind.CROP, Frame(seq, self.now_us(), rect["w"], rect["h"], jpeg)))

    async def act(self) -> None:
        while True:
            epoch, m = await self.queue.get()
            if epoch != self.epoch:
                status, error = "cancelled", "cancelled before running"
            else:
                status, error = await self.run(m, self.cancelled)
            self.acted += status == "done"
            self.outcomes[status] += 1
            log.info("%s: %s%s", json.dumps(m["action"], ensure_ascii=False), status, f" ({error})" if error else "")
            result = {"action_id": m["action_id"], "status": status, "ts_us": self.now_us()}
            if error:
                result["error"] = error
            if status == "done":
                # The outcome may come along with a frame from before the action.
                result["after_frame_seq"] = self.frame + 1
            await self.send(type="action_result", **result)

    async def run(self, m: dict, cancelled: asyncio.Event) -> tuple[str, str | None]:
        action = m["action"]
        if action["type"] == "wait":
            # Not sent: it would keep the benchmark from running anything else, and may count as an action.
            try:
                await asyncio.wait_for(cancelled.wait(), action["duration_ms"] / 1000)
                return "cancelled", "cancelled while running"
            except asyncio.TimeoutError:
                return "done", None
        origin = (0, 0)
        if (crop := m.get("crop")) is not None:
            if crop not in self.crops:
                return "failed", f"unknown crop {crop!r}"
            origin = self.crops[crop]
        try:
            calls = to_gui(action, lambda p: (p["x"] + origin[0], p["y"] + origin[1]))
        except ValueError as e:
            return "failed", str(e)
        frame = m.get("frame_seq") or self.frame
        if frame in self.seen_at:
            self.ages.append(time.monotonic() - self.seen_at[frame])
        for call in calls:
            if cancelled.is_set():
                return "cancelled", "cancelled while running"
            status, detail = await self.gui(frame, call, cancelled)
            if status != "done":
                return status, detail
        return "done", None

    async def gui(self, frame: int, call: dict, cancelled: asyncio.Event) -> tuple[str, str | None]:
        text, _, error = await self.tool("gui_action", frame=frame, **call)
        if error:
            return "failed", text.strip()[:300]
        named = re.search(r"^Received: action (\S+),", text, re.M)
        action_id = named[1] if named else next((i for i, _ in read_results(text)), None)
        if action_id is None:
            raise BenchError(f"gui_action answered {text[:300]!r}")
        self.running = action_id
        if cancelled.is_set():  # while the benchmark was taking it in
            self.take_back(action_id)
        try:
            told = await asyncio.wait_for(asyncio.shield(self.result(action_id)), RESULT_S)
        except asyncio.TimeoutError:
            return "failed", "the benchmark did not say what became of it"
        finally:
            self.running = None
            self.results.pop(action_id, None)
        status = re.split(r"[,:\s]", told, maxsplit=1)[0]
        if status in ("applied", "wait"):
            return "done", None
        return ("cancelled" if status in ("cancelled", "superseded") else "failed"), told

    def take_back(self, action_id: str) -> None:
        """Its result tells whether that came in time."""

        async def ask() -> None:
            try:
                await self.tool("cancel", action_ids=[action_id])
            except (Ended, BenchError, ConnectionClosed):
                pass  # the next look hears of it too

        self.errands.add(errand := asyncio.create_task(ask()))
        errand.add_done_callback(self.errands.discard)

    def summary(self) -> str:
        age = f", decided on frames {statistics.median(self.ages):.2f} s old (median)" if self.ages else ""
        counts = ", ".join(f"{n} {s}" for s, n in self.outcomes.most_common()) or "none"
        return f"{self.frame} frames, {self.turns} turns, actions: {counts}{age}"


async def play(env: str, token: str, gateway: str, max_fps: float = 10.0) -> Player:
    mcp = Mcp(env.rstrip("/") + "/mcp", token)
    player = Player(mcp, gateway, max_fps)
    try:
        await player.play()
    finally:
        if player.frame:
            log.info(player.summary())
        await mcp.close()
    return player


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--env", required=True, help="the episode's address ({address})")
    ap.add_argument("--token", default=os.environ.get("TIDE_TOKEN"), help="its token ({token}), or $TIDE_TOKEN")
    ap.add_argument("--gateway", default="ws://127.0.0.1:7878", help="the Kotodama gateway")
    ap.add_argument("--max-fps", type=float, default=10.0, help="frames a second at most")
    a = ap.parse_args()
    if not a.token:
        ap.error("--token is required")
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(message)s", stream=sys.stdout)
    logging.getLogger("httpx").setLevel(logging.WARNING)
    try:
        player = asyncio.run(play(a.env, a.token, a.gateway, a.max_fps))
    except (BenchError, OSError, WebSocketException, asyncio.TimeoutError) as e:
        print(f"not played to the end: {e or type(e).__name__}", flush=True)
        return 1
    print(f"ended: {player.why}", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
