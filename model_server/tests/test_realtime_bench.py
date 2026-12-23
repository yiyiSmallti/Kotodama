"""The Realtime-Bench example, with a fake benchmark, a fake gateway and a fake model."""

import asyncio
import base64
import io
import json

import pytest
from PIL import Image
from websockets.asyncio.server import serve

from kotodama_model import Kind, decode
from realtime_bench.play import Unsupported, episode, to_tide
from realtime_bench.player import Player, claude_brain, gateway_client, to_kotodama
from test_server import session

SHEET = {
    "rules": "streaming",
    "goal": "press go",
    "seat_id": "seat-0",
    "screen": {"width": 1920, "height": 1080},
    "time_limit_s": 30.0,
    "input_fps": 1.0,
    "keys": ["ArrowUp"],
}


@pytest.fixture
def run():
    return lambda coro: asyncio.run(asyncio.wait_for(coro, 10))


def png(colour):
    b = io.BytesIO()
    Image.new("RGB", (1920, 1080), colour).save(b, "PNG")
    return base64.urlsafe_b64encode(b.getvalue()).decode()


class FakeTide:
    """Every look brings what the test put in; actions settle with the next look."""

    def __init__(self):
        self.looks = asyncio.Queue()
        self.acts = []
        self.cancelled = []
        self.n = 0

    def frame(self, colour="black", results=(), new=True):
        self.n += new
        self.looks.put_nowait(
            {
                "kind": "frame",
                "frame_id": f"f{self.n}",
                "captured_at": {"seconds": float(self.n), "domain": "episode"},
                "screenshot": {"encoding": "png", "data": png(colour)},
                "results": list(results),
            }
        )

    def settle(self, action_id, status="applied"):
        self.frame(new=False, results=[{"action_id": action_id, "execution": {"status": status}}])

    def end(self):
        self.looks.put_nowait({"kind": "ended", "cause": "time_limit"})

    async def call(self, path, body=None):
        if path == "/sheet":
            return SHEET
        if path == "/look":
            return await self.looks.get()
        if path == "/act":
            self.acts.append(body)
            return {"kind": "received", "action_id": body["action_id"]}
        assert path == "/cancel"
        self.cancelled += body["action_ids"]
        return {"cancelled": body["action_ids"], "started": []}


def with_gateway(script):
    """Runs ``episode`` against a gateway that does what ``script(ws, recv, tide)`` says."""

    async def go():
        tide, failed = FakeTide(), []

        async def gateway(ws):
            async def recv(type_):
                while True:
                    m = await ws.recv()
                    if isinstance(m, bytes):
                        if type_ in ("frame", "crop image"):
                            p = decode(m)
                            assert p.kind == (Kind.VIDEO if type_ == "frame" else Kind.CROP)
                            return p.body
                    elif json.loads(m)["type"] == type_:
                        return json.loads(m)

            try:
                await script(ws, recv, tide)
            except Exception as e:
                failed.append(e)
            tide.end()
            await ws.wait_closed()

        async with serve(gateway, "127.0.0.1", 0, max_size=None) as s:
            counts = await episode(tide, f"ws://127.0.0.1:{s.sockets[0].getsockname()[1]}", 5)
        if failed:
            raise failed[0]
        return tide, counts

    return go()


async def ready(ws, recv, tide):
    hello = await recv("hello")
    assert tide.looks.empty()  # nothing was looked at yet: the clock stands
    await ws.send(json.dumps({"type": "assistant_text", "text": "ready"}))
    tide.frame()
    return hello


async def order(ws, id_, action, **more):
    await ws.send(json.dumps({"type": "action", "action_id": id_, "action": action, **more}))


def test_episode_maps_and_runs_actions_one_by_one(run):
    async def script(ws, recv, tide):
        hello = await ready(ws, recv, tide)
        assert hello["stream"]["geometry"]["stream"] == {"width": 1280, "height": 720}
        assert "30 s" in hello["instructions"] and "ArrowUp" in hello["instructions"]
        f = await recv("frame")
        assert (f.seq, f.width, f.height) == (1, 1280, 720)
        assert (await recv("user_text"))["text"] == "press go"
        await order(ws, "a1", {"type": "click", "at": {"x": 640, "y": 360}, "button": "left", "count": 1}, frame_seq=1)
        await order(ws, "a2", {"type": "key", "combo": "Up"}, frame_seq=1)
        await asyncio.sleep(0.1)
        assert [a["action_id"] for a in tide.acts] == ["a1"]  # a2 would push a1 out
        tide.settle("a1")
        r = await recv("action_result")
        assert (r["action_id"], r["status"], r["after_frame_seq"]) == ("a1", "done", 2)
        await asyncio.sleep(0.1)
        tide.settle("a2", "rejected")
        assert (await recv("action_result"))["status"] == "failed"

    tide, counts = run(with_gateway(script))
    assert tide.acts[0]["action"] == {"type": "click", "parameters": {"x": 960, "y": 540, "button": "left"}}
    assert tide.acts[0]["basis_frame_id"] == "f1"
    assert tide.acts[1]["action"] == {"type": "key", "parameters": {"key": "ArrowUp", "repeat": 1}}
    assert counts == {"done": 1, "failed": 1}


def test_stale_crop_confirm_and_cancel(run):
    click = {"type": "click", "at": {"x": 10, "y": 20}}

    async def script(ws, recv, tide):
        await ready(ws, recv, tide)
        await recv("user_text")
        await ws.send(json.dumps({"type": "request_crop", "req_id": "c", "rect": {"x": 100, "y": 100, "w": 200, "h": 100}}))
        crop = await recv("crop")
        assert crop["screen_rect"] == {"x": 150, "y": 150, "w": 300, "h": 150} and crop["scale"] == 1
        assert (await recv("crop image")).width == 300
        await order(ws, "in-crop", click, crop="c")
        await order(ws, "waits", click)
        await asyncio.sleep(0.1)
        await ws.send(json.dumps({"type": "cancel", "action_ids": [], "reason": "x"}))
        assert (await recv("action_result")) | {"ts_us": 0} == {
            "type": "action_result", "action_id": "waits", "status": "cancelled", "ts_us": 0,
        }
        tide.settle("in-crop", "cancelled")
        assert (await recv("action_result"))["status"] == "cancelled"
        await ws.send(json.dumps({"type": "confirm_action", "action_id": "k", "action": click, "reason": "r"}))
        assert (await recv("confirm_reply"))["approved"] is True
        tide.frame("white")
        assert (await recv("frame")).seq == 2
        await order(ws, "old", click, frame_seq=1)
        assert (await recv("action_result"))["status"] == "stale"

    tide, _ = run(with_gateway(script))
    assert tide.acts[0]["action"]["parameters"] == {"x": 160, "y": 170, "button": "left"}
    assert tide.cancelled == ["in-crop"] and len(tide.acts) == 1


def test_a_model_that_is_not_up_costs_no_time_of_the_episode(run):
    async def script(ws, recv, tide):
        await recv("hello")
        await ws.send(json.dumps({"type": "error", "message": "wrong key"}))
        await ws.wait_closed()

    with pytest.raises(SystemExit, match="wrong key"):
        run(with_gateway(script))


def test_actions_without_a_counterpart():
    same = lambda p: (p["x"], p["y"])  # noqa: E731
    assert to_tide({"type": "scroll", "direction": "down", "amount": 3}, same)["parameters"] == {"dx": 0, "dy": -3}
    assert to_tide({"type": "click", "count": 2, "modifiers": ["ctrl"]}, same) == {
        "type": "double_click", "parameters": {"modifier": "ctrl"},
    }
    for a in ({"type": "click", "count": 2, "button": "right"}, {"type": "wait", "duration_ms": 10_001}, {"type": "x"}):
        with pytest.raises(Unsupported):
            to_tide(a, same)


def test_player_looks_acts_and_remembers(run):
    seen = []

    class Scripted(Player):
        async def brain(self, pictures, prompt):
            seen.append((len(pictures), prompt))
            if "go" not in prompt:  # the warm-up
                return {"note": "", "actions": []}
            return {"note": f"n{len(seen)}", "actions": [{"type": "key", "combo": "Up"}] if len(pictures) == 1 else []}

    async def go():
        s, ws, gw = await session(Scripted)
        try:
            assert (await gw.recv("text"))["text"] == "ready"
            await gw.frame()
            await gw.send(type="user_text", text="go", ts_us=0)
            a = await gw.recv("action")
            assert a["action"] == {"type": "key", "combo": "Up"} and a["frame_seq"] == 1
            await gw.send(type="action_result", action_id=a["action_id"], status="done", ts_us=0, after_frame_seq=3)
            await gw.frame()
            await asyncio.sleep(0.1)
            assert len(seen) == 2  # frame 2 does not show the effect yet
            await gw.frame()
            while len(seen) < 3:
                await asyncio.sleep(0.01)
            assert seen[2][0] == 2 and "n2" in seen[2][1] and "done" in seen[2][1]
        finally:
            await ws.close()
            await s.__aexit__(None, None, None)

    run(go())


def test_player_actions_are_kotodama_actions():
    assert to_kotodama({"type": "hold_key", "combo": "a", "ms": 300}) == {"type": "hold_key", "combo": "a", "duration_ms": 300}
    assert to_kotodama({"type": "move", "x": 1, "y": 2}) == {"type": "mouse_move", "to": {"x": 1, "y": 2}}


def test_keys_for_anthropic_do_not_go_to_another_service(run, monkeypatch):
    pytest.importorskip("anthropic")
    monkeypatch.setenv("ANTHROPIC_API_KEY", "ours")
    monkeypatch.setenv("ANTHROPIC_AUTH_TOKEN", "ours")
    monkeypatch.setenv("ANTHROPIC_CUSTOM_HEADERS", "X-Ours: ours")
    got = []

    async def service(reader, writer):
        got.append((await reader.readuntil(b"\r\n\r\n")).decode())
        writer.write(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
        await writer.drain()
        writer.close()

    async def go():
        async with await asyncio.start_server(service, "127.0.0.1", 0) as s:
            url = f"http://127.0.0.1:{s.sockets[0].getsockname()[1]}/x"
            with pytest.raises(Exception, match="401"):
                await claude_brain("m", "low", gateway_client(url, "theirs"))([], "p")

    run(go())
    head = got[0].lower()
    assert head.startswith("post /x/v1/messages ") and "authorization: bearer theirs" in head
    assert "x-opencode-session: " in head and "user-agent: kotodama" in head
    assert "ours" not in head
