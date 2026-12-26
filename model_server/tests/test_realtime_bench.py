"""The Realtime-Bench adapter between a stand-in for the benchmark and a scripted gateway."""

import asyncio
import io
import json

import pytest
from PIL import Image
from websockets.asyncio.server import serve

import realtime_bench as rb
from fake_bench import TOKEN, Buttons, FakeBench
from kotodama_model import Kind, decode


class Still(Buttons):
    """Nothing happens, and every action is kept."""

    goal = "Wait."

    def __init__(self):
        super().__init__()
        self.done = []

    def button(self, t):
        return None

    def do(self, t, action):
        self.done.append(action)


class Gateway:
    """The gateway's side of the connection; ``script(gateway)`` is the model."""

    def __init__(self, script):
        self.script = script
        self.got: list[dict] = []
        self.frames: list = []
        self.crops: list = []
        self.goals: asyncio.Queue = asyncio.Queue()
        self.results: dict[str, asyncio.Future] = {}
        self.n = 0

    async def handle(self, ws):
        self.ws = ws
        self.hello = json.loads(await ws.recv())
        await self.send(type="welcome", session_id="s1", protocol=1)
        model = asyncio.create_task(self.script(self))
        try:
            async for raw in ws:
                if isinstance(raw, bytes):
                    packet = decode(raw)
                    (self.frames if packet.kind == Kind.VIDEO else self.crops).append(packet.body)
                    continue
                m = json.loads(raw)
                self.got.append(m)
                if m["type"] == "user_text":
                    self.goals.put_nowait(m["text"])
                elif m["type"] == "action_result":
                    self.result(m["action_id"]).set_result(m)
        finally:
            model.cancel()
            [self.failure] = await asyncio.gather(model, return_exceptions=True)

    async def send(self, **m):
        await self.ws.send(json.dumps(m))

    def result(self, action_id):
        return self.results.setdefault(action_id, asyncio.get_running_loop().create_future())

    async def act(self, type_, frame_seq=None, crop=None, **action):
        """Sends an action; the future of its result."""
        self.n += 1
        m = {"action_id": f"a{self.n}", "action": {"type": type_, **action}}
        m |= {k: v for k, v in (("frame_seq", frame_seq), ("crop", crop)) if v is not None}
        await self.send(type="action", **m)
        return self.result(m["action_id"])

    async def until(self, check):
        while not (found := check()):
            await asyncio.sleep(0.01)
        return found


def play(script, bench, timeout=20.0):
    """Runs the episode; the gateway and the player afterwards."""

    async def run():
        gateway = Gateway(script)
        async with serve(gateway.handle, "127.0.0.1", 0, max_size=None) as s:
            url = f"ws://127.0.0.1:{s.sockets[0].getsockname()[1]}"
            player = await asyncio.wait_for(rb.play(bench.address, TOKEN, url), timeout)
            await asyncio.sleep(0.05)
        if isinstance(gateway.failure, Exception):
            raise gateway.failure
        return gateway, player

    with bench:
        return asyncio.run(run())


def green(frame):
    """The middle of the green button, if it is there."""
    image = Image.open(io.BytesIO(frame.jpeg)).convert("RGB")
    hue, saturation, _ = image.convert("HSV").split()
    hue = hue.point(lambda v: 255 if 70 <= v <= 100 else 0)
    full = saturation.point(lambda v: 255 if v > 200 else 0)
    box = Image.composite(hue, Image.new("L", image.size), full).getbbox()
    return box and {"x": (box[0] + box[2]) // 2, "y": (box[1] + box[3]) // 2}


def test_a_frame_being_encoded_during_a_click_is_not_a_post_click_observation(monkeypatch):
    bench = FakeBench(Buttons())
    bench.started = 0.0
    times = iter([2.0, 2.1, 2.2, 2.3])
    monkeypatch.setattr(bench, "now", lambda: next(times))
    bench.capture()
    bench.look()
    assert bench.given == {1: 2.0}
    bench.actions["one"] = {"action": "click", "frame": 1, "x": 300, "y": 200}
    save = Image.Image.save

    def finish_click(image, *args, **kwargs):
        # Force the race without depending on CPU load or real-time sleeps.
        monkeypatch.setattr(Image.Image, "save", save)
        with bench.news:
            bench.game.do(2.15, bench.actions["one"])
            bench.settle("one", "applied")
            result, _, _ = bench.look(newer_than=1)
            assert "Result of action one" in result
        return save(image, *args, **kwargs)

    monkeypatch.setattr(Image.Image, "save", finish_click)
    bench.capture()
    bench.look()
    if len(bench.given) == 1:
        bench.capture()
        bench.look()
    assert bench.game.log == [(2.15, "hit")]
    assert bench.given[2] > 2.15
    assert Image.open(io.BytesIO(bench.newest[1])).getpixel((300, 200)) == (90, 90, 90)


def test_wins_a_game_over_many_turns():
    async def model(g):
        while True:
            await g.goals.get()
            at = await g.until(lambda: g.frames and green(g.frames[-1]))
            r = await (await g.act("click", g.frames[-1].seq, at=at, button="left", count=1))
            await g.until(lambda: g.frames[-1].seq >= r["after_frame_seq"])
            await g.send(type="turn_done")

    bench = FakeBench(Buttons(shown_s=1.2, gap_s=0.3), seconds=15, fps=10)
    g, player = play(model, bench)
    assert bench.game.verdict == "won", bench.game.log
    assert player.why == "the task is over"
    assert [what for _, what in bench.game.log] == ["hit"] * 3
    assert g.hello["stream"]["geometry"]["stream"] == {"width": 1280, "height": 720}
    assert "ArrowLeft, Space" in g.hello["instructions"]
    texts = [m["text"] for m in g.got if m["type"] == "user_text"]
    assert texts[0] == Buttons.goal
    assert len(texts) >= 3 and all(t.startswith(Buttons.goal) and " s left" in t for t in texts[1:])
    seqs = [f.seq for f in g.frames]
    assert seqs == list(range(1, len(seqs) + 1))


def test_runs_a_batch_in_order_without_superseding():
    async def model(g):
        await g.goals.get()
        await g.until(lambda: g.frames)
        done = [await g.act("type_text", text=str(i)) for i in range(4)]
        assert [(await r)["status"] for r in done] == ["done"] * 4

    bench = FakeBench(Still(), seconds=2, fps=5)
    play(model, bench)
    assert [a["text"] for a in bench.game.done] == list("0123")
    assert set(bench.statuses.values()) == {"applied"}


def test_cancel_drops_the_queue_and_keeps_what_had_started():
    async def model(g):
        await g.goals.get()
        await g.until(lambda: g.frames)
        running = await g.act("type_text", text="first")
        queued = [await g.act("type_text", text="x"), await g.act("wait", duration_ms=9000)]
        await g.until(lambda: bench.actions)
        await asyncio.sleep(0.05)
        await g.send(type="cancel", action_ids=[], reason="superseded")
        later = await g.act("type_text", text="after")
        assert [(await r)["status"] for r in queued] == ["cancelled"] * 2
        assert (await running)["status"] == "done"
        assert (await later)["status"] == "done"
        # A wait is cut short as well.
        waiting = await g.act("wait", duration_ms=9000)
        await asyncio.sleep(0.1)
        await g.send(type="cancel", action_ids=[], reason="superseded")
        assert (await waiting)["status"] == "cancelled"

    bench = FakeBench(Still(), seconds=3, fps=5, takes_s=0.3)
    play(model, bench)
    assert [a["text"] for a in bench.game.done] == ["first", "after"]
    assert ("cancel", {"action_ids": ["mcp-1"]}) in bench.calls


def test_crops_refusals_and_confirmations():
    async def model(g):
        await g.goals.get()
        await g.until(lambda: g.frames)
        rect = {"x": 1200, "y": 100, "w": 200, "h": 50}
        await g.send(type="request_crop", req_id="c1", rect=rect)
        crop = await g.until(lambda: g.crops and g.crops[-1])
        assert (crop.width, crop.height) == (80, 50)
        r = await (await g.act("click", crop="c1", at={"x": 7, "y": 5}, button="right", count=1))
        assert r["status"] == "done"
        r = await (await g.act("click", frame_seq=99, at={"x": 7, "y": 5}, button="left", count=1))
        assert r["status"] == "failed" and "no FRAME 99" in r["error"]
        r = await (await g.act("hold_key", combo="w", duration_ms=60000))
        assert r["status"] == "failed" and "10 s" in r["error"]
        await g.send(type="confirm_action", action_id="z", reason="delete", action={}, timeout_ms=1000)
        await g.until(lambda: {"type": "confirm_reply", "action_id": "z", "approved": True} in g.got)

    bench = FakeBench(Still(), seconds=2, fps=5)
    play(model, bench)
    [click] = bench.game.done
    assert {k: click[k] for k in ("x", "y", "button")} == {"x": 1207, "y": 105, "button": "right"}


def test_passes_on_what_the_user_says():
    async def model(g):
        assert await g.goals.get() == "Wait."
        text = await g.goals.get()
        assert text.startswith("Wait.\nLater the user said: Now type hi.\n")
        await (await g.act("type_text", text="hi"))

    bench = FakeBench(Still(), seconds=2, fps=5, messages=[(0.5, "Now type hi.")])
    play(model, bench)
    assert [a["text"] for a in bench.game.done] == ["hi"]


def test_a_model_that_does_nothing_is_not_asked_in_a_tight_loop():
    async def model(g):
        while True:
            await g.goals.get()
            await g.send(type="turn_done")

    g, _ = play(model, FakeBench(Still(), seconds=2, fps=5))
    assert 3 <= sum(m["type"] == "user_text" for m in g.got) <= 5


def test_turn_based_rules_are_refused_before_the_clock_starts():
    bench = FakeBench(Still(), streaming=False)
    with bench, pytest.raises(rb.BenchError, match="interaction_mode=streaming"):
        asyncio.run(rb.play(bench.address, TOKEN, "ws://127.0.0.1:1"))
    assert bench.started is None


def test_no_gateway_does_not_start_the_clock():
    bench = FakeBench(Still())
    with bench, pytest.raises(OSError):
        asyncio.run(rb.play(bench.address, TOKEN, "ws://127.0.0.1:1"))
    assert bench.started is None


P = {"x": 10, "y": 20}


@pytest.mark.parametrize(
    "action, calls",
    [
        ({"type": "click", "at": P, "count": 2}, [{"action": "double_click", "x": 10, "y": 20}]),
        ({"type": "click", "at": P, "count": 3}, [{"action": "triple_click", "x": 10, "y": 20}]),
        (
            {"type": "click", "at": P, "button": "middle", "modifiers": ["cmd", "Control"]},
            [{"action": "click", "button": "middle", "x": 10, "y": 20, "modifier": "super+ctrl"}],
        ),
        ({"type": "click", "at": P, "button": "right", "count": 2}, [{"action": "click", "button": "right", **P}] * 2),
        ({"type": "mouse_move", "to": P}, [{"action": "move", **P}]),
        ({"type": "mouse_down", "button": "left"}, [{"action": "mouse_down", "button": "left"}]),
        ({"type": "drag", "from": P, "to": {"x": 3, "y": 4}}, [{"action": "drag", "x1": 10, "y1": 20, "x2": 3, "y2": 4}]),
        ({"type": "scroll", "direction": "down", "amount": 3}, [{"action": "scroll", "dx": 0, "dy": -3}]),
        ({"type": "scroll", "at": P, "direction": "right", "amount": 2}, [{"action": "scroll", **P, "dx": 2, "dy": 0}]),
        ({"type": "key", "combo": "Cmd+Shift+Page_Up"}, [{"action": "key", "key": "super+shift+pageup"}]),
        ({"type": "key", "combo": "Return", "repeat": 500}, [{"action": "key", "key": "enter", "repeat": 100}]),
        ({"type": "hold_key", "combo": "Left", "duration_ms": 1500}, [{"action": "hold_key", "key": "left", "duration": 1.5}]),
    ],
)  # fmt: skip
def test_actions(action, calls):
    assert rb.to_gui(action) == calls


@pytest.mark.parametrize("action", [{"type": "key", "combo": "ctrl++"}, {"type": "dance"}])
def test_impossible_actions(action):
    with pytest.raises(ValueError):
        rb.to_gui(action)


def test_reads_results():
    text = (
        'Result of action mcp-3 {"action": "type", "frame": 2, "text": "a}: applied."}: applied.\n'
        'Result of action mcp-4 {"action": "wait", "frame": 2}: rejected, not run: bad_frame.\n'
        "FRAME 7: 1280x720 screenshot, 3.0 s left."
    )
    assert rb.read_results(text) == [("mcp-3", "applied"), ("mcp-4", "rejected, not run: bad_frame")]
