"""A Kotodama model server that plays with a Claude model.

    ANTHROPIC_API_KEY=... python player.py --port 9000

From the user's text until the session ends it looks at the newest frame, asks the model what to do
now, does it and looks again. Each request stands alone: the last two frames and a short history as
text, so that requests stay small and fast while the world moves on.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import json
import os
import sys
import time
import uuid
from pathlib import Path
from typing import Awaitable, Callable

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))

from kotodama_model import Frame, Session, run  # noqa: E402

# (caption, jpeg) pictures + prompt -> {"note": str, "actions": [...]}, or None without a usable reply
Brain = Callable[[list[tuple[str, bytes]], str], Awaitable[dict | None]]


class ModelDown(RuntimeError):
    """The model service failed for now; the next request may work."""


SYSTEM = """You operate a computer in real time, by mouse and keyboard, for a user who gave you a goal.
The world does not wait: it moves on while you think, so decide fast.
You get the previous and the current screenshot with their times. Reply with what to do now:
- "note": a few words for your own memory: what you saw, what you plan next. You see your last notes again.
- "actions": what to do now, in order. Leave it empty to only look again: the next screenshot comes at once.
Coordinates are pixels of the screenshot. Key names: Return, Escape, Tab, Up, Down, Left, Right, a, ctrl+a.

Time: your action lands one to two seconds after the current screenshot was taken. For moving things,
take direction and speed from the two screenshots and aim for where they will be then. When several
moves must follow each other faster than you get screenshots, send them together, with a "wait" of the
right length between them. Use "wait" only for that, never to watch: it makes you blind meanwhile.

Prepare: when the goal names a moment, do everything that can be done before it now, so that a single
action is left for the moment itself, and know which one. Then act the moment it comes. Read the goal's
words closely: something similar may happen first that is not it.

Check: "done" in your last steps only says that the input was sent, not that it worked. Look for its
effect in the current screenshot before you note it as a fact. Without an effect, try another way; do
not repeat an action that worked. When something is suddenly back where it started, you probably
failed and it began anew: find out why and do it differently."""


def _action(type_: str, **fields) -> dict:
    return {
        "type": "object",
        "properties": {"type": {"const": type_}, **fields},
        "required": ["type", *fields],
        "additionalProperties": False,
    }


INT, STR = {"type": "integer"}, {"type": "string"}
REPLY = {
    "type": "object",
    "properties": {
        "note": STR,
        "actions": {
            "type": "array",
            "items": {
                "anyOf": [
                    _action("click", x=INT, y=INT, button={"enum": ["left", "right", "middle"]}, count=INT),
                    _action("move", x=INT, y=INT),
                    _action("drag", x1=INT, y1=INT, x2=INT, y2=INT),
                    _action("scroll", x=INT, y=INT, direction={"enum": ["up", "down", "left", "right"]}, amount=INT),
                    _action("type", text=STR),
                    _action("key", combo=STR),
                    _action("hold_key", combo=STR, ms=INT),
                    _action("wait", ms=INT),
                ]
            },
        },
    },
    "required": ["note", "actions"],
    "additionalProperties": False,
}


def to_kotodama(a: dict) -> dict:
    t = a["type"]
    if t == "click":
        at = {"x": a["x"], "y": a["y"]}
        return {"type": "click", "at": at, "button": a["button"], "count": max(a["count"], 1)}
    if t == "move":
        return {"type": "mouse_move", "to": {"x": a["x"], "y": a["y"]}}
    if t == "drag":
        return {"type": "drag", "from": {"x": a["x1"], "y": a["y1"]}, "to": {"x": a["x2"], "y": a["y2"]}}
    if t == "scroll":
        at = {"x": a["x"], "y": a["y"]}
        return {"type": "scroll", "at": at, "direction": a["direction"], "amount": max(a["amount"], 1)}
    if t == "type":
        return {"type": "type_text", "text": a["text"]}
    if t == "key":
        return {"type": "key", "combo": a["combo"]}
    if t in ("hold_key", "wait"):
        hold = {"combo": a["combo"]} if t == "hold_key" else {}
        return {"type": t, **hold, "duration_ms": max(a["ms"], 0)}
    raise ValueError(f"unknown action {t!r}")


class Player(Session):
    brain: Brain
    history_len = 12

    def __init__(self, ws, start):
        super().__init__(ws, start)
        self.goals: list[str] = []
        self.history: list[str] = []
        self.previous: Frame | None = None  # the one before latest_frame
        self._current: Frame | None = None
        self._new_frame = asyncio.Event()
        self._results: dict[str, asyncio.Future] = {}

    async def on_start(self) -> None:
        self.start_turn(self.warm_up())

    async def warm_up(self) -> None:
        """One request before anything counts: it opens the connection, has the service prepare the
        reply's schema, and shows a wrong key or model name at once."""
        await self.brain([], "This is a test before the start. Reply with an empty list of actions.")
        await self.say("ready")
        await self.turn_done()

    async def on_frame(self, frame: Frame) -> None:
        self.previous, self._current = self._current, frame
        self._new_frame.set()

    async def on_text(self, text: str) -> None:
        self.goals.append(text)  # what the user says later adds to the goal
        self.start_turn(self.play())

    async def on_action_result(self, result: dict) -> None:
        f = self._results.get(result["action_id"])
        if f and not f.done():
            f.set_result(result)

    async def play(self) -> None:
        after = 0  # look at frames from this one on
        while True:
            frame = await self.frame_from(after)
            pictures = [
                (f"{name} screenshot, at {f.ts_us / 1e6:.1f} s", f.jpeg)
                for name, f in (("Previous", self.previous), ("Current", frame))
                if f is not None
            ]
            after = frame.seq + 1
            try:
                reply = await self.brain(pictures, self.prompt())
            except ModelDown as e:
                await self.say(f"model: {e}")
                await asyncio.sleep(0.5)
                continue
            if reply is None:
                self.history.append("(no usable reply)")
                continue
            did = []
            for a in reply["actions"]:
                r = await self.do(a, frame)
                did.append(f"{json.dumps(a)} -> {r['status']}" + (f" ({r['error']})" if r.get("error") else ""))
                after = max(after, r.get("after_frame_seq") or 0)
                if r["status"] != "done":
                    break
            self.history.append(f"at {frame.ts_us / 1e6:.1f} s: {reply['note']} | " + ("; ".join(did) or "watched"))

    def prompt(self) -> str:
        parts = ["Goal: " + "\nThe user added: ".join(self.goals)]
        if self.instructions:
            parts.append(self.instructions)
        if self.history:
            parts.append("Your last steps:\n" + "\n".join(self.history[-self.history_len :]))
        return "\n\n".join(parts)

    async def do(self, a: dict, frame: Frame) -> dict:
        action_id = f"{self.session_id}-p{next(self._ids)}"
        f = self._results[action_id] = asyncio.get_running_loop().create_future()
        try:
            await self.act(to_kotodama(a), frame_seq=frame.seq, action_id=action_id)
            return await asyncio.wait_for(f, 20)
        except asyncio.TimeoutError:
            return {"status": "failed", "error": "no result"}
        finally:
            self._results.pop(action_id, None)

    async def frame_from(self, seq: int) -> Frame:
        while self.latest_frame is None or self.latest_frame.seq < seq:
            self._new_frame.clear()
            await self._new_frame.wait()
        return self.latest_frame


def gateway_client(base_url: str, key: str):
    """A client for another service that speaks Anthropic's Messages API, such as OpenCode."""
    import anthropic

    # What the SDK finds in the environment by itself is for Anthropic: none of it goes elsewhere.
    for name in ("ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_CUSTOM_HEADERS"):
        os.environ.pop(name, None)
    return anthropic.AsyncAnthropic(
        base_url=base_url,
        auth_token=key,
        timeout=30,
        max_retries=1,
        # OpenCode asks clients for their own name and one id per conversation.
        default_headers={"User-Agent": "kotodama-realtime-bench/0.1", "x-opencode-session": str(uuid.uuid4())},
    )


def claude_brain(model: str, effort: str, client=None) -> Brain:
    import anthropic

    client = client or anthropic.AsyncAnthropic(timeout=30, max_retries=1)

    async def brain(pictures: list[tuple[str, bytes]], prompt: str) -> dict | None:
        content: list[dict] = []
        for caption, jpg in pictures:
            data = base64.b64encode(jpg).decode()
            content.append({"type": "text", "text": caption})
            content.append({"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": data}})
        content.append({"type": "text", "text": prompt})
        t0 = time.monotonic()
        try:
            r = await client.messages.create(
                model=model,
                max_tokens=4000,
                system=SYSTEM,
                messages=[{"role": "user", "content": content}],
                output_config={"effort": effort, "format": {"type": "json_schema", "schema": REPLY}},
            )
        except (anthropic.APIConnectionError, anthropic.RateLimitError, anthropic.InternalServerError) as e:
            raise ModelDown(f"{type(e).__name__}: {e}") from e
        text = next((b.text for b in reversed(r.content) if b.type == "text"), "")
        u = r.usage
        print(f"{time.monotonic() - t0:.2f} s, {u.input_tokens} in, {u.output_tokens} out, {r.stop_reason}: {text}", flush=True)
        return json.loads(text) if r.stop_reason == "end_turn" else None

    return brain


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=9000)
    ap.add_argument("--llm", default="claude-haiku-5-5", help="the model")
    ap.add_argument("--effort", default="low", help="how much it thinks: low, medium, high, ...")
    ap.add_argument("--base-url", help="another service with Anthropic's Messages API; its key is $LLM_API_KEY")
    a = ap.parse_args()
    other = None
    if a.base_url:
        if not os.environ.get("LLM_API_KEY"):
            ap.error("--base-url needs its key in LLM_API_KEY")
        other = gateway_client(a.base_url, os.environ["LLM_API_KEY"])

    class ClaudePlayer(Player):
        brain = staticmethod(claude_brain(a.llm, a.effort, other))

    run(ClaudePlayer, a.host, a.port)
