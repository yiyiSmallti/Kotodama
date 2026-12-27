"""Scripted ASR, model and in-memory gateway. No microphone, desktop, socket or model downloads."""

import asyncio
import io
import json
import runpy
import sys
import threading

import pytest
from PIL import Image, ImageDraw

import kotodama_model
import vllm_sensevoice as bridge
from kotodama_model import Audio, Frame, Kind, encode
from kotodama_model.computer_use import Call, Reply
from kotodama_model.live import MAX_PREVIEWS, STRIDE, move_request, stable_prefix
from kotodama_model.llm import Model, report_usage


MOVE = Reply(calls=[Call("mouse_move", {"coordinate": [500, 250]})])
POINT = Reply(calls=[Call("annotate", {"annotation": dict(
    kind="point", points=[[500, 250]], id="other", text="ignored", ttl_ms=0
)})])
COMMAND = "Move the mouse to the search box"


class Wire:
    def __init__(self):
        self.sent = []

    async def send(self, raw):
        self.sent.append(json.loads(raw))

    def messages(self, kind):
        return [message for message in self.sent if message["type"] == kind]


def agent(asr, brain, **settings):
    class Agent(bridge.VisionAgent):
        stream_speech = True

    for k, v in settings.items():
        setattr(Agent, k, v)
    Agent.brain = staticmethod(brain)
    Agent.asr = staticmethod(asr) if asr else None
    return Agent(Wire(), {"session_id": "s", "stream": {"geometry": {"stream": {"width": 96, "height": 64}}}})


async def show(a, seq, color):
    out = io.BytesIO()
    if isinstance(color, Image.Image):
        image = color
    else:
        image = Image.new("RGB", (96, 64), color)
    image.save(out, "JPEG")
    frame = Frame(seq, seq * 1000, 96, 64, out.getvalue())
    await a._dispatch_binary(encode(Kind.VIDEO, frame))
    return frame.jpeg


async def audio(a, n=1, *, wait=True):
    for i in range(n * STRIDE // 640):
        await a.on_audio(Audio(i, i * 20_000, 16000, 1, b"x" * 640))
    if wait and a._listening:
        await a._listening.decoder


async def wait_for(test):
    async def check():
        while not test():
            await asyncio.sleep(0.001)
    await asyncio.wait_for(check(), 2)


def test_cli(monkeypatch):
    started = []
    monkeypatch.setattr(kotodama_model, "run", lambda cls, *_: started.append(cls))
    argv = [bridge.__file__, "--model", "fake", "--asr", "none"]
    monkeypatch.setattr(sys, "argv", argv)
    runpy.run_path(bridge.__file__, run_name="__main__")
    assert not (started[0].stream_speech or started[0].early_move or started[0].live_vision)
    argv.append("--early-move")
    with pytest.raises(SystemExit):
        runpy.run_path(bridge.__file__, run_name="__main__")
    argv.extend(["--stream-speech", "--live-vision"])
    runpy.run_path(bridge.__file__, run_name="__main__")
    assert started[1].stream_speech and started[1].early_move and started[1].live_vision


def test_stream_uses_agreement_and_only_final_enters_task():
    assert stable_prefix("open fine", "open finder") == "open"
    assert stable_prefix("保存文件到", "保存文件名") == "保存文件"

    async def go():
        heard = iter(["find save", "find save here", "find save here", "find downloads"])
        buffers, prompts = [], []

        def asr(pcm):
            buffers.append(pcm)
            return next(heard)

        async def brain(images, prompt):
            prompts.append((images[0][0], prompt))
            return POINT if images[0][0] == "preview" else Reply("done")

        a = agent(asr, brain)
        await show(a, 1, "red")
        await a.on_audio(Audio(0, 0, 16000, 1, b"ab"))
        await a.on_speech_start(0)
        await audio(a)
        assert not prompts
        await audio(a)
        await a._listening.preview
        assert prompts[0][0] == "preview" and "find save" in prompts[0][1] and "here" not in prompts[0][1]
        await audio(a)
        await a._listening.preview
        assert len(prompts) == 2 and "find save here" in prompts[1][1]
        assert len(a.ws.messages("annotation")) == 1
        point = a.ws.messages("annotation")[0]["annotation"]
        assert point["points"] == [dict(x=48, y=16)] and 0 < point["ttl_ms"] <= 2000
        assert point["id"] != "other" and "text" not in point
        assert not a.ws.messages("turn_done") and not a.ws.messages("action")
        await a.on_speech_end(100)
        await a.on_speech_end(100)  # a duplicate boundary must not replace the final turn
        await a._turn
        assert [(m["text"], m["is_final"]) for m in a.ws.messages("user_transcript")] == [
            ("find save", False), ("find save here", False), ("find downloads", True)
        ]
        assert [len(p) for p in buffers] == [STRIDE * i + 2 for i in (1, 2, 3, 3)]
        assert all(p.startswith(b"ab") for p in buffers)
        assert a.ws.messages("annotation")[-1]["annotation"] == dict(kind="clear", id=point["id"])
        assert len(prompts) == 3 and prompts[-1][0] == "screen" and "find downloads" in prompts[-1][1]
        assert len(a.ws.messages("turn_done")) == 1 and not a.ws.messages("error")

    asyncio.run(go())


@pytest.mark.parametrize("text", [
    "停", "停手。", "请停一下！", "停止操作", "别动了", "停守", "听手", "听一下", "聽一下",
    "STOP!", "Please stop.", "Stop now", "stop, please", "stop the task",
])
def test_final_spoken_stop_clears_paused_work_without_inference(text):
    async def go():
        a = agent(lambda _: text, None, stream_speech=False)
        a._paused = bridge.TaskState("old goal")
        await show(a, 1, "red")
        await a.on_speech_start(0)
        await audio(a)
        await a.on_speech_end(1)
        await a._turn
        assert a.ws.messages("user_transcript") == [dict(type="user_transcript", text=text, is_final=True)]
        assert len(a.ws.messages("text")) == len(a.ws.messages("turn_done")) == 1
        assert a.ws.messages("text")[0]["text"] == "已停手。"
        assert a._paused is a._resume is None
        await a.on_text("/resume")
        await a._turn
        assert "No paused task" in a.ws.messages("text")[-1]["text"]
        assert not a.ws.messages("action") and not a.ws.messages("error")

    asyncio.run(go())


@pytest.mark.parametrize("source,text", [
    ("idle", "是否"), ("idle", "询问一下"), ("idle", "先询问一下"), ("idle", "其实会操作"),
    ("idle", "操作"), ("idle", "手"), ("idle", "等一下"), ("idle", "先等一下"),
    ("idle", "先别动"), ("idle", "别动"), ("idle", "停一停"), ("idle", "别点了"),
    ("typed", "停止操作"), ("typed", "stop"), ("typed", "是否"),
    ("typed", "别动了"), ("typed", "先等一下"), ("typed", "手"),
    ("spoken", "改点第二个"), ("spoken", "停止按钮旁边那个"), ("spoken", "先询问一下用户"),
    ("spoken", "别动这个"), ("spoken", "操作第二个"), ("spoken", "“手”"), ("spoken", "先停一停"),
    ("spoken", "不要停止"), ("spoken", "don't stop"), ("spoken", "“停手”"), ("spoken", '"stop"'),
    ("spoken", "听一下录音"), ("spoken", "click the stop button"),
])
def test_only_whole_spoken_stops_or_ambiguous_interruptions_are_local(source, text):
    async def go():
        prompts = []

        async def brain(images, prompt):
            prompts.append(prompt)
            if len(prompts) == 1 and source != "idle":
                await asyncio.Event().wait()
            return Reply("ok")

        words = iter(["停", text])
        a = agent(lambda _: next(words), brain)
        await show(a, 1, "red")
        if source != "idle":
            await a.on_text("Export Q4")
            await wait_for(lambda: prompts)
        reason = "new_user_text" if source == "typed" else "barge_in"
        await a._dispatch_json(dict(type="interrupt", reason=reason, interrupt_id=1))
        if source == "typed":
            await a.on_text(text)
        else:
            await a.on_speech_start(0)
            await audio(a)  # A partial "停" must not discard a later correction.
            await a.on_speech_end(1)
        await asyncio.wait_for(a._turn, 2)
        assert len(prompts) == (1 if source == "idle" else 2)
        assert f": {text}\n" in prompts[-1] and ("Export Q4" in prompts[-1]) == (source != "idle")
        assert not a.ws.messages("error")

    asyncio.run(go())


@pytest.mark.parametrize("prefix", [None, COMMAND])
@pytest.mark.parametrize("text,clarify", [
    ("停止操作", False), ("STOP", False), ("听手", False), ("别动了", False),
    ("等一下", False), ("先等一下", False), ("先别动", False), ("别动", False), ("停一停", False), ("别点了", False),
    ("是否？", True), ("询问一下", True), ("先询问一下", True), ("其实会操作", True), ("操作", True), ("手", True),
])
def test_final_stop_or_unclear_barge_in_drops_pending_action(prefix, text, clarify):
    async def go():
        calls = []

        async def brain(images, prompt):
            calls.append((images[0][0], prompt))
            if len(calls) == 1:
                return Reply(calls=[Call("key", {"keys": ["Return"]})])
            return MOVE if images[0][0] == "preview" else Reply("ok")

        # Even two matching pointer hypotheses can't authorize input during a correction.
        words = iter([prefix or text, prefix or text, text])
        a = agent(lambda _: next(words), brain, early_move=True)
        await show(a, 1, "red")
        await a.on_text("Export Q4")
        await wait_for(lambda: a.ws.messages("action"))
        old, = a.ws.messages("action")
        await a._dispatch_json(dict(type="interrupt", reason="barge_in", interrupt_id=7))
        await a.on_speech_start(0)
        await audio(a)
        await audio(a)
        await a._listening.preview
        assert a._resume is a.state and not a.ws.messages("turn_done")
        assert a.ws.messages("action") == [old]
        await a.on_speech_end(1)
        await a._turn
        assert a._resume is a._paused is a._cut_short is None
        assert not a.state.goal and not a._results and not a.reflexes.armed
        assert not a._action_intent and not a.tried.has_uncertain_action
        assert a.ws.messages("user_transcript")[-1] == dict(type="user_transcript", text=text, is_final=True)
        assert a.ws.messages("turn_done") == [dict(type="turn_done", after_interrupt=7)]
        reply, = a.ws.messages("text")
        assert reply["text"] == ("已停手。没听清新指令，请再说一次。" if clarify else "已停手。")
        await a.on_action_result(dict(action_id=old["action_id"], status="done"))
        await show(a, 2, "blue")
        await a.on_text("Open calendar")
        await a._turn
        assert [kind for kind, _ in calls] == ["screen", "preview", "screen"]
        assert "Export Q4" not in calls[-1][1] and "Open calendar" in calls[-1][1]
        assert a.ws.messages("action") == [old] and not a.ws.messages("error")

    asyncio.run(go())


@pytest.mark.parametrize("text", ["停一下", "是否"])
def test_spoken_stop_discards_interrupted_workspace_request(text):
    async def go():
        a = agent(lambda _: text, None, stream_speech=False)
        a.workspace_tools = {"ls"}

        async def work(goal, history):
            await a.workspace_call("ls", {})

        a.work = work
        await a.on_text("List the files")
        await wait_for(lambda: a._workspace_waiters)
        request, = a.ws.messages("workspace_call")
        await a._dispatch_json(dict(type="interrupt", reason="barge_in", interrupt_id=3))
        await a.on_speech_start(0)
        await a.on_speech_end(1)
        await asyncio.wait_for(a._turn, 1)
        assert not a._workspace_waiters and a._resume is a._paused is None
        await a._dispatch_json(dict(type="workspace_result", req_id=request["req_id"], result={"ok": True}))
        assert a.ws.messages("workspace_call") == [request] and not a.ws.messages("error")
        assert a.ws.messages("turn_done") == [dict(type="turn_done", after_interrupt=3)]

    asyncio.run(go())


@pytest.mark.parametrize("private", [
    "find my verification code", "find my PIN 1 2 3 4", "find my API key", "find my 验证码", "find my １２３４",
])
def test_sensitive_suffix_disables_preview_for_the_utterance_even_after_revision(private):
    async def go():
        seen = []
        words = iter(["find my", private, "find my file", "find my file", "find icon", "find icon"])

        async def brain(images, prompt):
            seen.append(prompt)
            return POINT

        a = agent(lambda _: next(words), brain, early_move=True)
        await show(a, 1, "blue")
        await a.on_speech_start(0)
        for _ in range(4):
            await audio(a)
        assert not seen and not a._listening.preview and not a.ws.messages("action")
        await a._dispatch_json(dict(type="interrupt", reason="user_stop", interrupt_id=1))
        await a.on_speech_start(2)
        await audio(a)
        await audio(a)
        await a._listening.preview
        assert len(seen) == 1 and "find icon" in seen[0] and private not in seen[0]
        await a.on_end()

    asyncio.run(go())


@pytest.mark.parametrize("stream", [False, True])
@pytest.mark.parametrize("reason", ["user_stop", "physical_takeover"])
def test_late_speech_end_after_interrupt_cannot_launch_a_turn(stream, reason):
    async def go():
        heard = []

        async def brain(*_):
            return Reply(calls=[Call("left_click", {"coordinate": [500, 250]})])

        def asr(pcm):
            heard.append(pcm)
            return "" if pcm == b"ok" else "click"

        a = agent(asr, brain, stream_speech=stream)
        await show(a, 1, "red")
        await a.on_speech_start(0)
        await a.on_audio(Audio(0, 0, 16000, 1, b"ab"))
        await a._dispatch_json(dict(type="interrupt", reason=reason, interrupt_id=8))
        await a.on_audio(Audio(1, 0, 16000, 1, b"cd"))
        await a.on_speech_end(3)
        assert a._turn is None and not a.ws.sent and not heard
        await a.on_speech_start(4)
        await a.on_audio(Audio(2, 0, 16000, 1, b"ok"))
        await a.on_speech_end(5)
        await asyncio.wait_for(a._turn, 1)
        assert heard == [b"ok"] and not a.ws.messages("action")
        assert a.ws.messages("turn_done") == [dict(type="turn_done", after_interrupt=8)]

    asyncio.run(go())


def test_preview_uses_live_speed_and_restores_callers_preference():
    async def go():
        levels = []

        async def post(url, headers, body):
            levels.append(body["reasoning_effort"])
            return 200, {"choices": [{"message": {"content": "ok"}, "finish_reason": "stop"}],
                         "usage": {"total_tokens": 17}}

        model = Model("http://fake", "script", api_key="fixture", post=post, reasoning_effort="medium")

        async def brain(images, prompt):
            return await model([images[0][1]], prompt)

        words = iter(["find", "find the box", "find the box here"])
        a = agent(lambda _: next(words), brain, live_vision=True)
        await show(a, 1, "red")
        with report_usage(a.token_usage):
            await a.on_speech_start(0)
            await audio(a)
            for speed in ("fast", "thorough"):
                await a._dispatch_json(dict(type="preferences", model_speed=speed))
                await audio(a)
                await a._listening.preview
        await a.on_end()
        await model([], "independent request")
        assert levels == ["low", "high", "medium"]
        assert [m["tokens"] for m in a.ws.messages("token_usage")] == [17, 17]

    asyncio.run(go())


@pytest.mark.parametrize("command", [COMMAND, "请把鼠标移到右上角", "移动鼠标到搜索框"])
def test_explicit_stable_move_occurs_before_end_and_is_not_replayed(command):
    async def go():
        prompts = []

        async def brain(images, prompt):
            prompts.append((images[0][0], prompt))
            return MOVE

        a = agent(lambda _: command, brain, early_move=True)
        await a._dispatch_json(dict(type="interrupt", interrupt_id=7, reason="barge_in"))
        await show(a, 11, "white")
        await a.on_speech_start(0)
        await audio(a)
        assert not a.ws.messages("action")
        await audio(a)
        await a._listening.preview
        action, = a.ws.messages("action")
        assert action["after_interrupt"] == 7 and action["frame_seq"] == 11
        assert action["action"] == dict(type="mouse_move", to=dict(x=48, y=16))
        await a._dispatch_json(dict(type="action_result", action_id=action["action_id"], status="done"))
        await audio(a)
        await a.on_speech_end(2)
        await a._turn
        assert len(prompts) == 1 and prompts[0][0] == "preview" and "mouse_move" in prompts[0][1]
        assert len(a.ws.messages("action")) == 1 and not a._results
        assert len(a.ws.messages("turn_done")) == 1 and not a.ws.messages("error")

    asyncio.run(go())


@pytest.mark.parametrize("final", [f"Please {COMMAND.lower()}", f"{COMMAND}, please.", f"Please, {COMMAND}!"])
def test_polite_variants_do_not_repeat_acknowledged_move(final):
    async def go():
        requests = []
        words = iter([COMMAND, COMMAND, final])

        async def brain(images, prompt):
            requests.append(images[0][0])
            return MOVE if images[0][0] == "preview" else Reply("unexpected")

        a = agent(lambda _: next(words), brain, early_move=True)
        await show(a, 1, "blue")
        await a.on_speech_start(0)
        await audio(a)
        await audio(a)
        await a._listening.preview
        move, = a.ws.messages("action")
        await a.on_action_result(dict(action_id=move["action_id"], status="done"))
        await a.on_speech_end(3)
        await a._turn
        assert requests == ["preview"] and len(a.ws.messages("action")) == 1
        assert a.ws.messages("user_transcript")[-1]["text"] == final
        assert len(a.ws.messages("turn_done")) == 1 and not a.ws.messages("error")

    asyncio.run(go())


@pytest.mark.parametrize("status", ["done", "stale", "cancelled"])
def test_only_verified_final_move_is_remembered_for_followups(status):
    async def go():
        prompts = []

        async def brain(images, prompt):
            prompts.append(prompt)
            return MOVE if images[0][0] == "preview" else Reply("okay")

        a = agent(lambda _: COMMAND, brain, early_move=True)
        a.conversation.remember("Unrelated previous exchange")
        a._typed = ["search"]
        await show(a, 1, "red")
        await a.on_speech_start(0)
        await audio(a)
        await audio(a)
        await a._listening.preview
        action, = a.ws.messages("action")
        await a.on_action_result(dict(action_id=action["action_id"], status=status))
        assert COMMAND not in a.conversation.begin("continue")
        await a.on_speech_end(1)
        await a._turn
        await a.on_text("And then what about it?")
        await a._turn
        assert len(prompts) == 2 and "Unrelated previous exchange" not in prompts[-1]
        assert ("Move the mouse to the ... box" in prompts[-1]) == (status == "done")
        assert COMMAND not in prompts[-1] and not a.ws.messages("error")

    asyncio.run(go())


@pytest.mark.parametrize("text", [
    "don't move the mouse to the box", "move the mouse to it and click", "move mouse to save then drag",
    "move the pointer to the box press Enter", "move the mouse to", "move the cursor to the",
    "先别把鼠标移到这里", "把鼠标移动到文件然后双击", "鼠标移到保存按钮不要点", "移动鼠标到左边拖动",
    "移动鼠标到左上角按回车键", "指针移动到支付并提交", "move the mouse to X without clicking",
    "将鼠标移动到搜索框双击", "move mouse to Search doubleclick",
    "移动鼠标到搜索框教我", "move the cursor to search show me where",
])
def test_not_pure_movement(text):
    assert not move_request(text)


@pytest.mark.parametrize("opt_in,teaching,reply", [
    (False, False, MOVE), (True, True, MOVE), (True, True, POINT),
    (True, False, Reply(calls=[Call("left_click", {"coordinate": [5, 5]})])),
    (True, False, Reply(calls=[*MOVE.calls, Call("key", {"keys": ["Enter"]})])),
    (True, False, Reply(calls=[Call("mouse_move", {"coordinate": [2, 3], "intent": "purchase"})])),
    (True, False, Reply(calls=[Call("mouse_move", {"coordinate": [1001, 1001]})])),
    (True, False, Reply("unsafe", MOVE.calls, error="truncated")),
])
def test_partial_allowlist(opt_in, teaching, reply):
    async def go():
        async def brain(*_):
            return reply

        a = agent(lambda _: COMMAND, brain, early_move=opt_in)
        await a._dispatch_json(dict(type="preferences", teaching=teaching, model_speed="balanced"))
        await a.on_speech_start(0)
        await audio(a)
        await audio(a)
        assert not a._listening.preview
        await show(a, 1, "blue")  # a first frame can arrive after an agreed prefix
        await a._listening.preview
        assert not a.ws.messages("action") and not a.ws.messages("text")
        assert bool(a.ws.messages("annotation")) == (reply is POINT)
        await a.on_end()

    asyncio.run(go())


@pytest.mark.parametrize("reason", ["correction", "teaching", "interrupt", "end", "session_end"])
def test_late_inference_cannot_act(reason):
    async def go():
        started, release = asyncio.Event(), asyncio.Event()
        words = iter([COMMAND, COMMAND, "No, stop"])

        async def brain(images, prompt):
            if images[0][0] == "screen":
                return Reply("final")
            started.set()
            try:
                await release.wait()
            except asyncio.CancelledError:
                pass  # a provider that still returns a valid-looking action
            return MOVE

        a = agent(lambda _: next(words), brain, early_move=True)
        await show(a, 1, "black")
        await a.on_speech_start(0)
        await audio(a)
        await audio(a)
        await asyncio.wait_for(started.wait(), 1)
        preview = a._listening.preview
        if reason == "correction":
            await audio(a)
        elif reason == "teaching":
            await a._dispatch_json(dict(type="preferences", teaching=True))
        elif reason == "interrupt":
            await a._dispatch_json(dict(type="interrupt", interrupt_id=4, reason="physical_takeover"))
            await a.on_speech_end(1)
            assert not a._turn
        elif reason == "end":
            await a.on_speech_end(1)
            await a._turn
            assert len(a.ws.messages("turn_done")) == 1
        else:
            await a.on_end()
        release.set()
        await asyncio.gather(preview, return_exceptions=True)
        assert not a.ws.messages("action") and not a.ws.messages("annotation") and not a._results
        assert not a.ws.messages("error")
        await a.on_end()

    asyncio.run(go())


def test_correction_while_waiting_to_send_cancels_pending_move():
    async def go():
        words = iter([COMMAND, COMMAND, "No, don't move"])

        async def brain(*_):
            return MOVE

        a = agent(lambda _: next(words), brain, early_move=True)
        await show(a, 1, "red")
        await a.on_speech_start(0)
        await audio(a)
        async with a._send_lock:
            await audio(a)  # identical transcript, no second partial send
            await wait_for(lambda: a._results)
            await audio(a, wait=False)
            await wait_for(lambda: a._listening.preview.cancelled())
        await a._listening.decoder
        await a._dispatch_json(dict(type="interrupt", reason="user_stop", interrupt_id=1))
        assert not a.ws.messages("action") and not a._results
        assert a.ws.messages("user_transcript")[-1]["text"] == "No, don't move"

    asyncio.run(go())


def test_interrupt_cancels_outstanding_move_and_late_ack_is_not_reused():
    async def go():
        async def brain(*_):
            return MOVE

        a = agent(lambda _: COMMAND, brain, early_move=True)
        await show(a, 1, "red")
        for generation in (0, 1):
            await a.on_speech_start(0)
            await audio(a)
            await audio(a)
            await a._listening.preview
            action = a.ws.messages("action")[-1]
            assert action["after_interrupt"] == generation
            if generation == 0:
                old = action["action_id"]
                await a._dispatch_json(dict(type="interrupt", reason="barge_in", interrupt_id=1))
                assert not a._results
                await a.on_speech_end(2)
                assert not a._turn
            else:
                assert old != action["action_id"]
                await a.on_action_result(dict(action_id=old, status="cancelled"))
                assert not a._listening.result.done()
                await a.on_action_result(dict(action_id=action["action_id"], status="done"))
                await a.on_speech_end(2)
                await a._turn
        assert len(a.ws.messages("action")) == 2
        assert a.ws.messages("turn_done") == [dict(type="turn_done", after_interrupt=1)]
        assert not a._results

    asyncio.run(go())


def test_mute_after_end_before_final_started_and_budget_resume_state():
    async def go():
        a = agent(lambda _: "must not run", None)
        await a.on_speech_start(0)
        await a.on_speech_end(1)
        turn = a._turn
        await a._dispatch_json(dict(type="interrupt", reason="muted", interrupt_id=3))
        await asyncio.gather(turn, return_exceptions=True)
        assert turn.cancelled() and not a.ws.sent
        a._working = asyncio.current_task()
        await a.on_interrupt("budget")
        assert a._resume is a.state and not a._turn and not a.ws.sent

    asyncio.run(go())


def test_superseded_final_asr_cannot_start_a_task_or_reuse_preroll():
    async def go():
        started, release = threading.Event(), threading.Event()
        buffers = []

        def asr(pcm):
            buffers.append(pcm)
            if len(buffers) == 1:
                started.set()
                assert release.wait(2)
                return "old task"
            return ""

        a = agent(asr, None)
        try:
            await a.on_audio(Audio(0, 0, 16000, 1, b"ab"))
            await a._dispatch_json(dict(type="interrupt", reason="barge_in", interrupt_id=2))
            await a.on_speech_start(0)
            await a.on_speech_end(1)
            old = a._turn
            await wait_for(started.is_set)
            await a.on_speech_start(2)
            release.set()
            await asyncio.wait_for(old, 1)
            assert not a.ws.sent
            await a.on_audio(Audio(0, 0, 16000, 1, b"cd"))
            await a.on_speech_end(3)
            await a._turn
            assert buffers == [b"ab", b"cd"] and len(a.ws.messages("turn_done")) == 1
        finally:
            release.set()
            await a.on_end()

    asyncio.run(go())


@pytest.mark.parametrize("interrupt", [False, True])
def test_slow_asr_coalesces_pcm_and_never_overlaps_or_leaks(interrupt):
    async def go():
        started, release = threading.Event(), threading.Event()
        buffers = []

        def asr(pcm):
            buffers.append(pcm)
            if len(buffers) == 1:
                started.set()
                assert release.wait(2)
                return "old"
            return "current"

        a = agent(asr, None)
        try:
            await a.on_speech_start(0)
            await audio(a, wait=False)
            await wait_for(started.is_set)
            await audio(a, 10, wait=False)
            if interrupt:
                await a._dispatch_json(dict(type="interrupt", reason="user_stop", interrupt_id=2))
                await a.on_speech_start(1)
                await audio(a, wait=False)
            await asyncio.sleep(0.01)
            assert len(buffers) == 1
            release.set()
            await asyncio.wait_for(a._listening.decoder, 1)
            assert list(map(len, buffers)) == [STRIDE, STRIDE if interrupt else 11 * STRIDE]
            shown = [m["text"] for m in a.ws.messages("user_transcript")]
            assert shown == (["current"] if interrupt else ["old", "current"])
        finally:
            release.set()
            await a.on_end()

    asyncio.run(go())


def test_preview_count_bounded_and_final_silence_clears_partial():
    async def go():
        requests = []
        steps = MAX_PREVIEWS + 3
        partials = iter(["甲" * i for i in range(1, steps + 1)] + [""])

        async def brain(*args):
            requests.append(args)
            return Reply()

        a = agent(lambda _: next(partials), brain)
        await show(a, 1, "white")
        await a.on_speech_start(0)
        for _ in range(steps):
            await audio(a)
            if a._listening.preview:
                await a._listening.preview
        assert len(requests) == MAX_PREVIEWS
        await a.on_speech_end(1)
        await a._turn
        assert a.ws.messages("user_transcript")[-1] == dict(type="user_transcript", text="", is_final=True)
        assert len(a.ws.messages("turn_done")) == 1 and not a.ws.messages("error")

    asyncio.run(go())


def test_live_vision_replans_during_inference_and_uses_correct_action_frame():
    async def go():
        seen = []
        cancelled = asyncio.Event()

        async def brain(images, prompt):
            seen.append(images[0][1])
            if len(seen) == 1:
                try:
                    await asyncio.Future()
                except asyncio.CancelledError:
                    cancelled.set()
                    return Reply(calls=[Call("key", {"keys": ["Return"]})])
            return MOVE if len(seen) == 2 else Reply("done")

        a = agent(None, brain, live_vision=True)
        first = await show(a, 1, "blue")
        await a.on_text("find the target")
        await wait_for(lambda: seen)
        for i in range(2, 10):
            await show(a, i, "blue")
        await asyncio.sleep(0.02)
        assert not cancelled.is_set()
        newest = await show(a, 10, "yellow")
        await wait_for(lambda: a.ws.messages("action"))
        action, = a.ws.messages("action")
        assert cancelled.is_set() and seen == [first, newest]
        assert action["action"]["type"] == "mouse_move" and action["frame_seq"] == 10
        await a.on_action_result(dict(action_id=action["action_id"], status="done", after_frame_seq=11))
        await show(a, 11, "yellow")
        await asyncio.wait_for(a._turn, 2)
        assert len(a.ws.messages("turn_done")) == 1 and not a.ws.messages("error")
        assert not a._vision.events

    asyncio.run(go())


@pytest.mark.parametrize("keeps_changing", [False, True])
def test_protected_retry_rechecks_32px_target_even_if_the_busy_mask_hides_it(keeps_changing):
    async def go():
        frames, replies = [], [asyncio.Event() for _ in range(3)]

        async def brain(images, prompt):
            index = len(frames)
            frames.append(images[0][1])
            if index == 2 and not keeps_changing:
                return Reply("now visible")
            await replies[index].wait()
            return Reply(calls=[Call("left_click", {"coordinate": [500, 500]})])

        a = agent(None, brain, live_vision=True)
        await show(a, 1, "black")
        await a.on_text("find it")
        await wait_for(lambda: frames)
        await show(a, 2, "white")
        await wait_for(lambda: len(frames) == 2)
        a.tried.visual_change = lambda *_: False
        changed = Image.new("RGB", (96, 64), "white")
        ImageDraw.Draw(changed).rectangle((32, 16, 63, 47), fill="red")
        latest = await show(a, 3, changed)
        replies[1].set()
        await wait_for(lambda: len(frames) == 3 or a.ws.messages("action"))
        assert not a.ws.messages("action") and frames[2] == latest
        if keeps_changing:
            await show(a, 4, "white")
            replies[2].set()
        await asyncio.wait_for(a._turn, 1)
        assert not a.ws.messages("action") and not a.ws.messages("error")
        assert len(a.ws.messages("turn_done")) == 1
        if keeps_changing:
            assert "kept changing" in a.ws.messages("escalate")[0]["reason"]
        else:
            assert a.ws.messages("text")[-1]["text"] == "now visible"

    asyncio.run(go())


def test_live_vision_preview_retargets_and_animation_cannot_starve_one_decision():
    async def go():
        seen = []
        release = asyncio.Event()

        async def brain(images, prompt):
            seen.append(images[0][1])
            await release.wait()
            return POINT

        a = agent(lambda _: "find logo", brain, live_vision=True)
        first = await show(a, 1, "white")
        await a.on_speech_start(0)
        await audio(a)
        await audio(a)
        await wait_for(lambda: seen)
        second = await show(a, 2, "black")
        await wait_for(lambda: len(seen) > 1)
        for seq in range(3, 52):
            await show(a, seq, "green" if seq % 2 else "black")
        release.set()
        await asyncio.wait_for(a._listening.preview, 1)
        assert seen == [first, second] and not a._vision.events
        assert not a.ws.messages("annotation")  # second model result is stale too
        await a.on_end()

    asyncio.run(go())


def test_uncooperative_cancel_cannot_starve_fresh_screen_or_publish_late_results():
    async def go():
        release, started = asyncio.Event(), asyncio.Event()
        seen = []

        async def brain(images, prompt):
            seen.append(images[0][1])
            if len(seen) == 1:
                started.set()
                try:
                    await asyncio.Future()
                except asyncio.CancelledError:
                    await release.wait()
                    return Reply("late", MOVE.calls)
            return Reply("fresh")

        a = agent(None, brain, live_vision=True)
        first = await show(a, 1, "black")
        await a.on_text("read the status")
        await asyncio.wait_for(started.wait(), 1)
        newest = await show(a, 2, "white")
        try:
            await asyncio.wait_for(a._turn, 1)
            assert seen == [first, newest] and len(a._vision.retiring) == 1
        finally:
            release.set()
        await wait_for(lambda: not a._vision.retiring)
        assert [m["text"] for m in a.ws.messages("text")] == ["fresh"]
        assert not a.ws.messages("action") and not a.ws.messages("error")
        assert len(a.ws.messages("turn_done")) == 1

    asyncio.run(go())


def test_legacy_waits_for_end_and_ignores_frames_during_inference():
    async def go():
        seen, buffers = [], []
        release = asyncio.Event()

        async def brain(images, prompt):
            seen.append(images[0][1])
            await release.wait()
            return Reply("done")

        a = agent(lambda pcm: buffers.append(pcm) or "find the target", brain, stream_speech=False)
        first = await show(a, 1, "white")
        await a.on_speech_start(1)
        await audio(a, 5)
        assert not buffers and not a.ws.sent
        await a.on_speech_end(2)
        await wait_for(lambda: seen)
        await show(a, 2, "black")
        release.set()
        await a._turn
        assert seen == [first] and len(buffers) == 1
        assert len(a.ws.messages("user_transcript")) == len(a.ws.messages("turn_done")) == 1

    asyncio.run(go())
