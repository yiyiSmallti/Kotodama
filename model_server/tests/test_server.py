"""Drives the template with a fake gateway over a real WebSocket."""

import asyncio
import json

import pytest
from websockets.asyncio.client import connect

from kotodama_model.server import within
from kotodama_model import Frame, Kind, encode, server
from echo_agent import EchoAgent
from vllm_sensevoice import VisionAgent

START = {
    "type": "session_start",
    "session_id": "s1",
    "protocol": 1,
    "stream": {
        "geometry": {"screen": {"width": 2560, "height": 1440}, "stream": {"width": 1280, "height": 720}},
        "max_fps": 8.0,
        "idle_fps": 1.0,
        "audio": {"sample_rate": 16000, "channels": 1},
        "platform": "linux",
    },
}


class Gateway:
    def __init__(self, ws):
        self.ws = ws
        self.seq = 0

    async def send(self, **m):
        await self.ws.send(json.dumps(m))

    async def frame(self):
        self.seq += 1
        await self.ws.send(encode(Kind.VIDEO, Frame(self.seq, self.seq * 1000, 1280, 720, b"jpeg")))
        return self.seq

    async def recv(self, type_, timeout=2.0):
        """Next JSON message of ``type_`` (others are skipped)."""
        async def go():
            while True:
                m = await self.ws.recv()
                if isinstance(m, str) and json.loads(m)["type"] == type_:
                    return json.loads(m)

        return await asyncio.wait_for(go(), timeout)

    async def answer_crop(self, req):
        r = req["rect"]
        sr = {"x": r["x"] * 2, "y": r["y"] * 2, "w": r["w"] * 2, "h": r["h"] * 2}
        await self.send(type="crop", req_id=req["req_id"], crop_seq=0, rect=r, screen_rect=sr,
                        width=sr["w"], height=sr["h"], scale=1.0, frame_seq=req.get("frame_seq"),
                        changed_since_request=False, ts_us=1)
        await self.ws.send(encode(Kind.CROP, Frame(0, 1, sr["w"], sr["h"], b"crop")))


async def session(cls):
    s = server(cls, "127.0.0.1", 0)
    srv = await s.__aenter__()
    port = srv.sockets[0].getsockname()[1]
    ws = await connect(f"ws://127.0.0.1:{port}", max_size=None)
    await ws.send(json.dumps(START))
    return s, ws, Gateway(ws)


@pytest.fixture
def run():
    return lambda coro: asyncio.run(asyncio.wait_for(coro, 10))


@pytest.mark.parametrize("tagged", [False, True])
def test_speech_never_relabels_delayed_audio(run, tagged):
    from kotodama_model import Session, decode

    class Wire:
        def __init__(self):
            self.packets = []

        async def send(self, data):
            self.packets.append(decode(data))

    async def go():
        wire = Wire()
        s = Session(wire, dict(START, audio_out_epoch=True) if tagged else START)
        await s.speak(b"\x01\x00")
        resume = asyncio.Event()

        async def delayed():
            await resume.wait()
            await s.speak(b"\x02\x00")

        stale = asyncio.create_task(delayed())
        async with s._send_lock:
            waiting = asyncio.create_task(s.speak(b"\x03\x00"))
            await asyncio.sleep(0)
            await s._dispatch_json({"type": "interrupt", "interrupt_id": 1, "audio_epoch": 7})
        resume.set()
        for task in [waiting, stale]:
            with pytest.raises(asyncio.CancelledError):
                await task
        await s.start_turn(s.speak(b"\x04\x00"))
        assert [p.body.pcm for p in wire.packets] == [b"\x01\x00", b"\x04\x00"]
        assert [p.audio_epoch for p in wire.packets] == ([0, 7] if tagged else [None, None])
        assert all(p.kind == (Kind.TAGGED_AUDIO_OUT if tagged else Kind.AUDIO_OUT) for p in wire.packets)
        # A normally completed turn can also leave a delayed child behind.
        resume.clear()
        delayed_after_done = asyncio.create_task(delayed())
        await s._dispatch_json({"type": "user_text", "text": "new", "audio_epoch": 8})
        resume.set()
        with pytest.raises(asyncio.CancelledError):
            await delayed_after_done
        await s.speak(b"\x05\x00")
        assert wire.packets[-1].audio_epoch == (8 if tagged else None)
    run(go())


def test_echo_click_carries_frame_seq(run):
    async def go():
        s, ws, gw = await session(EchoAgent)
        try:
            assert "1280x720" in (await gw.recv("text"))["text"]
            seq = await gw.frame()
            await gw.send(type="user_text", text="click 10 20", ts_us=1)
            a = await gw.recv("action")
            assert a["action"] == {"type": "click", "at": {"x": 10, "y": 20}}
            assert a["frame_seq"] == seq and "crop" not in a
            await gw.recv("turn_done")
        finally:
            await ws.close()
            await s.__aexit__(None, None, None)

    run(go())


def test_echo_zoom_acts_in_crop_pixels(run):
    async def go():
        s, ws, gw = await session(EchoAgent)
        try:
            await gw.frame()
            await gw.send(type="user_text", text="zoom 100 50 40 30 7 9", ts_us=1)
            req = await gw.recv("request_crop")
            assert req["rect"] == {"x": 100, "y": 50, "w": 40, "h": 30}
            await gw.answer_crop(req)
            assert "80x60" in (await gw.recv("text"))["text"]
            a = await gw.recv("action")
            assert a["crop"] == req["req_id"] and a["action"]["at"] == {"x": 7, "y": 9}
        finally:
            await ws.close()
            await s.__aexit__(None, None, None)

    run(go())


def test_crop_failure_and_escalate(run):
    async def go():
        s, ws, gw = await session(EchoAgent)
        try:
            await gw.send(type="user_text", text="zoom 0 0 10 10 1 1", ts_us=1)
            req = await gw.recv("request_crop")
            await gw.send(type="crop_failed", req_id=req["req_id"], error="no frame yet")
            assert "no frame yet" in (await gw.recv("text"))["text"]
            await gw.send(type="user_text", text="escalate need a plan", ts_us=2)
            e = await gw.recv("escalate")
            assert e["reason"] == "need a plan"
        finally:
            await ws.close()
            await s.__aexit__(None, None, None)

    run(go())


class Slow(EchoAgent):
    cancelled = None

    async def on_text(self, text):
        self.start_turn(self.slow())

    async def slow(self):
        try:
            await asyncio.sleep(5)
            await self.say("too late")
        except asyncio.CancelledError:
            Slow.cancelled.set()
            raise

    async def on_interrupt(self, reason):
        await self.say(f"interrupted: {reason}")


def test_interrupt_cancels_the_turn(run):
    async def go():
        Slow.cancelled = asyncio.Event()
        s, ws, gw = await session(Slow)
        try:
            await gw.recv("text")  # ready
            await gw.send(type="user_text", text="anything", ts_us=1)
            await asyncio.sleep(0.05)
            await gw.send(type="interrupt", ts_us=2, reason="physical_takeover")
            await asyncio.wait_for(Slow.cancelled.wait(), 1)
            assert (await gw.recv("text"))["text"] == "interrupted: physical_takeover"
        finally:
            await ws.close()
            await s.__aexit__(None, None, None)

    run(go())


def test_actions_and_turn_done_name_the_last_interrupt(run):
    async def go():
        s, ws, gw = await session(EchoAgent)
        try:
            for interrupt in ({}, {"interrupt_id": 1}, {"interrupt_id": 2}):
                if interrupt:
                    await gw.send(type="interrupt", ts_us=1, reason="user_stop", **interrupt)
                await gw.send(type="user_text", text="click 10 20", ts_us=1)
                a = await gw.recv("action")
                done = await gw.recv("turn_done")
                assert a["after_interrupt"] == interrupt.get("interrupt_id", 0)
                assert done["after_interrupt"] == interrupt.get("interrupt_id", 0)
            # A gateway that does not number its interrupts.
            await gw.send(type="interrupt", ts_us=1, reason="user_stop")
            await gw.send(type="user_text", text="click 10 20", ts_us=1)
            await gw.recv("action")
        finally:
            await ws.close()
            await s.__aexit__(None, None, None)

    run(go())


def call(**args):
    return f'<tool_call>{json.dumps({"name": "computer_use", "arguments": args})}</tool_call>'


def vision_agent(replies, prompts):
    async def fake(images, prompt):
        prompts.append((images[0][0], prompt))
        return replies.pop(0)

    class Agent(VisionAgent):
        brain = staticmethod(fake)

    return Agent


def test_vision_agent_with_fake_brain(run):
    prompts = []
    agent = vision_agent(
        [
            "ok" + call(action="left_click", coordinate=[500, 500]),
            call(action="zoom", region=[100, 100, 150, 150], click="gear"),
            call(action="left_click", coordinate=[500, 250]),
            "login wall" + call(action="terminate", status="failure"),
        ],
        prompts,
    )

    async def go():
        s, ws, gw = await session(agent)
        try:
            await gw.frame()
            await gw.send(type="user_text", text="open settings", ts_us=1)
            assert (await gw.recv("text"))["text"] == "ok"
            a = await gw.recv("action")
            assert a["action"]["at"] == {"x": 640, "y": 360}
            await gw.send(type="action_result", action_id=a["action_id"], status="done", ts_us=2,
                          after_frame_seq=gw.seq + 1)
            await gw.frame()
            req = await gw.recv("request_crop")
            assert req["rect"] == {"x": 128, "y": 72, "w": 64, "h": 36}
            await gw.answer_crop(req)
            a = await gw.recv("action")
            assert a["crop"] == req["req_id"]
            assert a["action"]["at"] == {"x": 64, "y": 18}  # 0.5 * 128, 0.25 * 72
            await gw.send(type="action_result", action_id=a["action_id"], status="done", ts_us=3)
            e = await gw.recv("escalate")
            assert e["reason"] == "login wall" and e["context"]["goal"] == "open settings"
            await gw.recv("turn_done")
            assert [p[0] for p in prompts] == ["screen", "screen", "zoom", "screen"]
            assert "found it in the crop and did left_click on it: done" in prompts[-1][1]
            assert all("0..1000" in p[1] for p in prompts)
        finally:
            await ws.close()
            await s.__aexit__(None, None, None)

    run(go())


@pytest.mark.parametrize("own_look", [True, False])
@pytest.mark.parametrize("args", [{}, {"text": "which cue is playing"}, {"text": "the state", "click": ""}])
def test_a_zoom_only_looks_unless_told_what_to_click(run, args, own_look):
    async def glance(images, prompt):
        looks.append(prompt)
        return "Cue 7 is\nplaying."

    prompts, looks = [], []
    replies = [call(action="zoom", region=[100, 100, 150, 150], **args)]
    if not own_look:  # a model that is offered the tool at every question may use it
        replies.append("Cue 7 is playing." + call(action="left_click", coordinate=[500, 250]))
    agent = vision_agent([*replies, call(action="terminate", status="success")], prompts)
    agent.glance = staticmethod(glance) if own_look else None

    async def go():
        s, ws, gw = await session(agent)
        try:
            await gw.frame()
            await gw.send(type="user_text", text="press GO on the next cue", ts_us=1)
            await gw.answer_crop(await gw.recv("request_crop"))
            await gw.recv("turn_done")  # an action would have to be answered first
        finally:
            await ws.close()
            await s.__aexit__(None, None, None)
        look = looks[0] if own_look else prompts[1][1]
        assert "press GO on the next cue" in look and args.get("text", "") in look
        assert [p[0] for p in prompts] == (["screen", "screen"] if own_look else ["screen", "look", "screen"])
        assert "it shows: Cue 7 is playing." in prompts[-1][1]
        assert "left_click" not in prompts[-1][1]

    run(go())


def test_a_call_without_a_tag_after_some_text_is_run_and_does_not_end_the_task(run):
    prompts = []
    bare = json.dumps({"name": "computer_use", "arguments": {"action": "left_click", "coordinate": [500, 500]}})
    agent = vision_agent([f"The advice is right.\n{bare}", call(action="terminate", status="success")], prompts)

    async def go():
        s, ws, gw = await session(agent)
        try:
            await gw.frame()
            await gw.send(type="user_text", text="go", ts_us=1)
            assert (await gw.recv("text"))["text"] == "The advice is right."
            a = await gw.recv("action")
            assert a["action"]["at"] == {"x": 640, "y": 360}
            await gw.send(type="action_result", action_id=a["action_id"], status="done", ts_us=2)
            await gw.recv("turn_done")
            assert len(prompts) == 2
        finally:
            await ws.close()
            await s.__aexit__(None, None, None)

    run(go())


def test_a_batch_runs_in_order_until_something_fails(run):
    prompts = []
    agent = vision_agent(
        [
            call(action="left_click", coordinate=[100, 100])
            + call(action="type", text="hi")
            + call(action="key", keys=["enter"]),
            call(action="left_click", coordinate=[500, 1200]) + call(action="wait"),
            call(action="wait", time=0) + call(action="terminate", status="success"),
        ],
        prompts,
    )

    async def go():
        s, ws, gw = await session(agent)
        try:
            await gw.frame()
            await gw.send(type="user_text", text="say hi", ts_us=1)
            for want, status in (("click", "done"), ("type_text", "blocked"), ("wait", "done")):
                a = await gw.recv("action")
                assert a["action"]["type"] == want
                await gw.send(type="action_result", action_id=a["action_id"], status=status, ts_us=2)
            await gw.recv("turn_done")
            assert len(prompts) == 3
            assert "blocked" in prompts[1][1] and "enter" not in prompts[1][1]
            assert "not run ((500, 1200) is outside 0..1000, 0..1000)" in prompts[2][1]
        finally:
            await ws.close()
            await s.__aexit__(None, None, None)

    run(go())


def test_a_cancellation_is_not_lost_when_the_result_arrives_with_it():
    """As asyncio.wait_for does before Python 3.12."""

    async def go():
        fut = asyncio.get_running_loop().create_future()
        waiting = asyncio.ensure_future(within(fut, 5))
        await asyncio.sleep(0.01)
        fut.set_result(1)
        await asyncio.sleep(0)
        waiting.cancel()
        with pytest.raises(asyncio.CancelledError):
            await waiting

    asyncio.run(go())
