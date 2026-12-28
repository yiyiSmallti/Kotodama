"""Model-side server for the Kotodama realtime protocol.

The gateway (``kotodama-gateway --model ws://HOST:PORT``) opens one WebSocket
per desktop session. Subclass :class:`Session`, override the ``on_*`` hooks
and call the output methods (``act``, ``say``, ``request_crop``, ...)::

    class MyAgent(Session):
        async def on_text(self, text):
            self.start_turn(self.think(text))     # slow work: run as a turn

        async def think(self, text):
            img = self.latest_frame.image()
            x, y = my_model(img, text)
            await self.act({"type": "click", "at": {"x": x, "y": y}})
            await self.turn_done()

    run(MyAgent, port=9000)

Hooks run inline on the receive loop, so keep them short; anything slow
(model calls) goes through :meth:`Session.start_turn`, which runs it as a task
that an ``interrupt`` (user barge-in, stop, physical takeover) cancels at once.
"""

from __future__ import annotations

import asyncio
import itertools
import json
import logging
from contextvars import ContextVar
from dataclasses import dataclass
from typing import Any, Awaitable

from websockets.asyncio.server import ServerConnection, serve
from websockets.exceptions import ConnectionClosed

from .workspace import TOOLS
from .llm import model_speed, report_usage
from .protocol import Audio, Frame, Kind, ProtocolError, decode, encode

log = logging.getLogger("kotodama_model")

PROTOCOL_VERSION = 1


async def within(awaitable: Awaitable[Any], timeout: float) -> Any:
    """``asyncio.wait_for``, which before Python 3.12 may swallow a cancellation that arrives together with
    the result: an interrupted turn would just go on."""
    future = asyncio.ensure_future(awaitable)
    try:
        if not (await asyncio.wait({future}, timeout=timeout))[0]:
            raise asyncio.TimeoutError
        return future.result()
    finally:
        future.cancel()


class CropError(RuntimeError):
    pass


@dataclass
class Crop:
    """A full-resolution crop: the client's metadata plus the image."""

    info: dict
    frame: Frame

    @property
    def req_id(self) -> str:
        return self.info["req_id"]

    def to_stream(self, x: float, y: float) -> tuple[int, int]:
        """Crop pixel -> stream-frame pixel (approximate; prefer acting in crop pixels)."""
        r, sr, s = self.info["rect"], self.info["screen_rect"], self.info["scale"] or 1.0
        sx = r["w"] / sr["w"]
        sy = r["h"] / sr["h"]
        return round(r["x"] + x / s * sx), round(r["y"] + y / s * sy)


class Session:
    """One desktop session as seen by the model. Subclass and override hooks."""

    def __init__(self, ws: ServerConnection, start: dict):
        self.ws = ws
        self.session_id: str = start.get("session_id", "")
        self.stream: dict = start["stream"]
        self.instructions: str | None = start.get("instructions")
        geo = self.stream["geometry"]["stream"]
        self.frame_size: tuple[int, int] = (geo["width"], geo["height"])
        self.latest_frame: Frame | None = None
        self.frames_dropped = 0
        self._ids = itertools.count(1)
        self._audio_seq = itertools.count()
        self._turn: asyncio.Task | None = None
        # Tasks started by an interrupted turn must not send work under the
        # identifier of the new turn, even if an inference ignores cancellation.
        self._origin: ContextVar[asyncio.Task | None] = ContextVar("turn_origin", default=None)
        self._crop_waiters: dict[str, asyncio.Future] = {}
        self._crop_meta: dict[int, dict] = {}
        self._send_lock = asyncio.Lock()
        self._last_interrupt = 0
        self._tagged_audio = start.get("audio_out_epoch") is True
        self._current_audio_epoch = 0
        # Child TTS tasks inherit the epoch of the hook that created them.
        # Reading the current id at send time would relabel a late packet.
        self._speech_epoch: ContextVar[int] = ContextVar("speech_epoch", default=0)
        self.teaching = False
        self.model_speed = "balanced"
        self.workspace_tools: set[str] = set()
        self._workspace_waiters: dict[str, asyncio.Future] = {}

    # ------------------------------------------------------------ hooks

    async def on_start(self) -> None:
        """Called once after ``session_start``."""

    async def on_frame(self, frame: Frame) -> None:
        """A new stream frame (``self.latest_frame`` is already updated)."""

    async def on_audio(self, audio: Audio) -> None:
        """20 ms of microphone audio (16 kHz mono s16le by default)."""

    async def on_speech_start(self, ts_us: int) -> None:
        """Gateway VAD: the user started talking."""

    async def on_speech_end(self, ts_us: int) -> None:
        """Gateway VAD: the user stopped talking (end of turn)."""

    async def on_text(self, text: str) -> None:
        """Typed user input."""

    async def on_action_result(self, result: dict) -> None:
        """Outcome of an action: done / failed / cancelled / blocked / stale."""

    async def on_interrupt(self, reason: str) -> None:
        """The current turn was already cancelled; stop talking too."""

    async def on_resume_budget(self) -> None:
        """Only sent after the user explicitly extends a paused session."""
        await self.turn_done()

    async def on_end(self) -> None:
        """The session is over."""

    # ------------------------------------------------------------ turns

    def start_turn(self, coro: Awaitable[Any]) -> asyncio.Task:
        """Runs ``coro`` as the current turn, cancelling the previous one."""
        self.cancel_turn()
        self._turn = asyncio.ensure_future(self._guard(coro))
        return self._turn

    def cancel_turn(self) -> None:
        if self._turn and not self._turn.done():
            self._turn.cancel()
        self._turn = None

    async def _guard(self, coro: Awaitable[Any]) -> None:
        self._origin.set(asyncio.current_task())
        try:
            await coro
        except asyncio.CancelledError:
            raise
        except ConnectionClosed:
            pass
        except Exception as e:  # report instead of dying silently
            log.exception("turn failed")
            try:
                await self.error(f"model turn failed: {e}")
                await self.turn_done()
            except ConnectionClosed:
                pass

    # ------------------------------------------------------------ outputs

    def _require_current(self) -> None:
        origin = self._origin.get()
        if origin is not None and origin is not self._turn:
            raise asyncio.CancelledError

    async def send(self, msg: dict) -> None:
        async with self._send_lock:
            if msg.get("type") != "token_usage":
                self._require_current()
            await self.ws.send(json.dumps(msg, ensure_ascii=False))

    async def token_usage(self, tokens: int) -> None:
        """Report the provider's token delta for one request, including work already billed."""
        if type(tokens) is int and 0 < tokens < 2**64:
            await self.send(dict(type="token_usage", tokens=tokens))

    async def annotate(self, annotation: dict) -> None:
        """Draw on the local overlay without injecting mouse or keyboard input."""
        await self.send(dict(type="annotation", annotation=annotation, after_interrupt=self._last_interrupt))

    async def intent(self, intent: str) -> None:
        """Request extra review of the following action. This grants no authority."""
        if intent:
            await self.send(dict(type="intent", intent=intent, after_interrupt=self._last_interrupt))

    async def act(
        self,
        action: dict,
        *,
        frame_seq: int | None = None,
        crop: Crop | str | None = None,
        action_id: str | None = None,
    ) -> str:
        """Sends a desktop action; returns its id.

        Coordinates are stream-frame pixels, or crop pixels when ``crop`` is
        given. ``frame_seq`` defaults to the newest frame, which enables the
        client's stale-frame guard: if the screen changes a lot before the
        action runs, it comes back as ``stale`` instead of clicking blindly.

        The action also names the last interrupt received, so that the gateway
        cancels it if it crosses a newer one on the way.
        """
        if self.teaching:
            raise ValueError("teaching mode only allows annotations and explanations")
        action_id = action_id or f"{self.session_id}-a{next(self._ids)}"
        msg: dict = {
            "type": "action",
            "action_id": action_id,
            "action": action,
            "after_interrupt": self._last_interrupt,
        }
        if frame_seq is None and self.latest_frame is not None:
            frame_seq = self.latest_frame.seq
        if frame_seq is not None:
            msg["frame_seq"] = frame_seq
        if crop is not None:
            msg["crop"] = crop.req_id if isinstance(crop, Crop) else crop
        await self.send(msg)
        return action_id

    async def workspace_call(self, name: str, args: dict) -> dict:
        """Request an advertised tool on the connected desktop, scoped to this turn."""
        if self.teaching or name not in self.workspace_tools or self._workspace_waiters:
            raise ValueError("workspace tool unavailable or busy")
        req_id = f"tool-{next(self._ids)}"
        future = asyncio.get_running_loop().create_future()
        self._workspace_waiters[req_id] = future
        try:
            await self.send(dict(type="workspace_call", req_id=req_id, name=name, args=args,
                                 after_interrupt=self._last_interrupt))
            return await within(future, 60)
        finally:
            self._workspace_waiters.pop(req_id, None)

    async def request_crop(
        self, x: int, y: int, w: int, h: int, *, timeout: float = 2.0
    ) -> Crop:
        """Asks the client for a 1:1 full-resolution crop of a stream-pixel rectangle."""
        req_id = f"{self.session_id}-c{next(self._ids)}"
        fut = asyncio.get_running_loop().create_future()
        self._crop_waiters[req_id] = fut
        msg = {
            "type": "request_crop",
            "req_id": req_id,
            "rect": {"x": int(x), "y": int(y), "w": int(max(w, 1)), "h": int(max(h, 1))},
        }
        if self.latest_frame is not None:
            msg["frame_seq"] = self.latest_frame.seq
        try:
            await self.send(msg)
            return await within(fut, timeout)
        except asyncio.TimeoutError:
            raise CropError(f"crop {req_id} timed out") from None
        finally:
            self._crop_waiters.pop(req_id, None)

    async def say(self, text: str, final: bool = True) -> None:
        await self.send({"type": "text", "text": text, "is_final": final})

    async def transcript(self, text: str, final: bool = True) -> None:
        """What the user said (if your model does ASR)."""
        await self.send({"type": "user_transcript", "text": text, "is_final": final})

    async def speak(self, pcm: bytes, sample_rate: int = 24_000, channels: int = 1) -> None:
        """Model speech (s16le). Send it in small chunks (~20-100 ms) as it is generated."""
        epoch = self._speech_epoch.get()
        async with self._send_lock:
            self._require_current()
            if epoch != self._current_audio_epoch:
                raise asyncio.CancelledError
            a = Audio(next(self._audio_seq), 0, sample_rate, channels, pcm)
            if self._tagged_audio:
                await self.ws.send(encode(Kind.TAGGED_AUDIO_OUT, a, audio_epoch=epoch))
            else:
                await self.ws.send(encode(Kind.AUDIO_OUT, a))

    async def escalate(self, reason: str, context: Any = None) -> None:
        """Hand the situation to a slower reasoner or a human."""
        msg: dict = {"type": "escalate", "reason": reason}
        if context is not None:
            msg["context"] = context
        await self.send(msg)

    async def turn_done(self) -> None:
        """Everything is said and done. Every turn has to end with this.

        Names the last interrupt received, like :meth:`act`, so that the
        gateway does not take it for the end of a newer turn.
        """
        await self.send({"type": "turn_done", "after_interrupt": self._last_interrupt})

    async def error(self, message: str) -> None:
        await self.send({"type": "error", "message": message})

    # ------------------------------------------------------------ helpers

    def norm_to_stream(self, x: float, y: float) -> tuple[int, int]:
        """0..1000 normalised coordinates (Qwen-VL / UI-TARS style) -> stream pixels."""
        w, h = self.frame_size
        return (
            min(max(int(x * w / 1000), 0), w - 1),
            min(max(int(y * h / 1000), 0), h - 1),
        )

    # ------------------------------------------------------------ receive loop

    async def _dispatch_json(self, m: dict) -> bool:
        t = m.get("type")
        if t in ("interrupt", "user_text", "speech_end", "resume_budget"):
            # Keep the old-wire path safe on the sender too. Its epoch is
            # local only and is never sent to a gateway lacking the extension.
            if self._tagged_audio:
                epoch = m.get("audio_epoch")
                if type(epoch) is not int or not self._current_audio_epoch < epoch < 2**64:
                    raise ProtocolError("missing or stale audio epoch")
                self._current_audio_epoch = epoch
            else:
                self._current_audio_epoch += 1
            self._speech_epoch.set(self._current_audio_epoch)
        if t == "preferences":
            if isinstance(m.get("teaching"), bool):
                self.teaching = m["teaching"]
            if m.get("model_speed") in ("fast", "balanced", "thorough"):
                self.model_speed = m["model_speed"]
        elif t == "resume_budget":
            await self.on_resume_budget()
        elif t == "user_text":
            await self.on_text(m["text"])
        elif t == "speech_start":
            await self.on_speech_start(m["ts_us"])
        elif t == "speech_end":
            await self.on_speech_end(m["ts_us"])
        elif t == "workspace_tools":
            self.workspace_tools = {name for name in m["tools"] if isinstance(name, str) and name in TOOLS}
        elif t == "workspace_result":
            future = self._workspace_waiters.get(m.get("req_id"))
            if future and not future.done():
                data = m.get("result")
                future.set_result(data if isinstance(data, dict) else {"error": "invalid result"})
        elif t == "action_result":
            await self.on_action_result(m)
        elif t == "interrupt":
            # Gateways older than this field ignore what we echo.
            self._last_interrupt = m.get("interrupt_id", 0)
            self.cancel_turn()
            if m.get("reason") == "budget":
                self.latest_frame = None
            await self.on_interrupt(m.get("reason", ""))
        elif t == "frames_dropped":
            self.frames_dropped += m["count"]
        elif t == "crop":
            self._crop_meta[m["crop_seq"]] = m
        elif t == "crop_failed":
            fut = self._crop_waiters.get(m["req_id"])
            if fut and not fut.done():
                fut.set_exception(CropError(m.get("error", "crop failed")))
        elif t == "session_end":
            return False
        else:
            log.debug("ignoring %s", t)
        return True

    async def _dispatch_binary(self, b: bytes) -> None:
        try:
            p = decode(b)
        except ProtocolError as e:
            log.warning("bad media packet: %s", e)
            return
        if p.kind == Kind.VIDEO:
            self.latest_frame = p.body
            await self.on_frame(p.body)
        elif p.kind == Kind.AUDIO_IN:
            await self.on_audio(p.body)
        elif p.kind == Kind.CROP:
            info = self._crop_meta.pop(p.body.seq, None)
            if info is None:
                log.warning("crop image %s without metadata", p.body.seq)
                return
            fut = self._crop_waiters.get(info["req_id"])
            if fut and not fut.done():
                fut.set_result(Crop(info, p.body))

    async def _run(self) -> None:
        await self.on_start()
        try:
            async for msg in self.ws:
                if isinstance(msg, bytes):
                    await self._dispatch_binary(msg)
                elif not await self._dispatch_json(json.loads(msg)):
                    break
        except ConnectionClosed:
            pass
        finally:
            self.cancel_turn()
            await self.on_end()


async def _handler(session_cls: type[Session], ws: ServerConnection) -> None:
    first = await ws.recv()
    start = json.loads(first) if isinstance(first, str) else {}
    if start.get("type") != "session_start":
        await ws.close(1002, "expected session_start")
        return
    if start.get("protocol") != PROTOCOL_VERSION:
        await ws.send(json.dumps({"type": "error", "message": "unsupported protocol"}))
        await ws.close(1002, "unsupported protocol")
        return
    log.info("session %s started", start.get("session_id"))
    session = session_cls(ws, start)
    # Scope the callbacks to this connection and child tasks, even when
    # multiple sessions share the same model instance.
    with report_usage(session.token_usage), model_speed(lambda: session.model_speed):
        await session._run()
    log.info("session %s ended", start.get("session_id"))


def server(session_cls: type[Session], host: str = "127.0.0.1", port: int = 9000):
    """An async context manager serving ``session_cls`` (``async with server(...) as s``)."""
    return serve(
        lambda ws: _handler(session_cls, ws),
        host,
        port,
        max_size=None,  # frames and crops can be large
        compression=None,  # latency over bandwidth
    )


def run(session_cls: type[Session], host: str = "127.0.0.1", port: int = 9000) -> None:
    """Serves forever."""

    async def main() -> None:
        async with server(session_cls, host, port):
            log.info("kotodama model server on ws://%s:%s", host, port)
            await asyncio.Future()

    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(message)s")
    try:
        asyncio.run(main())
    except KeyboardInterrupt:
        pass
