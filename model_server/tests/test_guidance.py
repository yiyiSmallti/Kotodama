"""Exercise an actual bridge session with scripted inference and synthetic screen frames."""
import asyncio
import json

from kotodama_model.computer_use import Call, Reply
from kotodama_model.guidance import guidance_requested
from test_bridge_memory import DONE, Script, play, screen

FIRST = "帮我指出季度预算表里怎么更改图例位置，先不要动"
EXPLANATION = "在右上角的图表选项里，打开图例位置"
NEXT = "好，帮我把它挪到右边"


async def through_done(gateway):
    events = []
    while True:
        event = json.loads(await asyncio.wait_for(gateway.ws.recv(), 3))
        assert event["type"] not in ("error", "action", "workspace_call", "request_crop", "escalate"), event
        if event["type"] == "turn_done":
            return events
        events.append(event)


def test_implicit_guidance_then_an_explicit_change_uses_the_visible_setting():
    first = "在哪里开启深色模式？"
    follow = "能帮我打开吗？"
    assert guidance_requested("能指给我看在哪里更改图表类型吗？")
    assert guidance_requested("Where is the save button?")
    assert guidance_requested(first) and not guidance_requested(follow, True)
    click = Call("left_click", {"coordinate": [500, 250]})
    brain = Script(Reply("外观设置", [click]), Reply(calls=[click]), DONE)

    async def scenario(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text=first)
        hint, words = await through_done(gw)
        assert hint["type"] == "annotation" and words["text"] == "外观设置"
        await gw.send(type="user_text", text=follow)
        action = await gw.recv("action")
        assert action["action"]["type"] == "click"
        assert all(s in brain.prompts[1] for s in (first, "外观设置", follow))
        await gw.done(action)
        await show(screen("blue"))
        await through_done(gw)

    play(brain, scenario)


def test_teach_then_act_with_previous_references_and_a_reset():
    assert guidance_requested(FIRST) and not guidance_requested(NEXT)
    brain = Script(Reply(EXPLANATION, [Call("left_click", {"coordinate": [500, 250]})]),
                   Reply(calls=[Call("left_click", {"coordinate": [700, 500], "intent": "submit_form"})]),
                   DONE, Reply("New task"))

    async def scenario(show, gw, _):
        await show(screen())
        await gw.send(type="preferences", teaching=True, model_speed="thorough")
        await gw.send(type="user_text", text=FIRST)
        mark, text = await through_done(gw)
        assert mark["annotation"]["points"] == [{"x": 640, "y": 180}]
        assert text["text"] == EXPLANATION
        await gw.send(type="interrupt", interrupt_id=1, reason="mode_change")
        await gw.send(type="preferences", teaching=False, model_speed="fast")
        await gw.send(type="user_text", text=NEXT)
        assert (await gw.recv("intent"))["intent"] == "submit_form"
        action = await gw.recv("action")
        assert action["after_interrupt"] == 1 and action["action"]["type"] == "click"
        assert all(s in brain.prompts[1] for s in (FIRST, EXPLANATION, NEXT))
        await gw.done(action)
        await show(screen("blue"))
        await through_done(gw)
        await gw.send(type="user_text", text="/new 再帮我看一下它")
        await through_done(gw)
        assert FIRST not in brain.prompts[-1] and EXPLANATION not in brain.prompts[-1]

    play(brain, scenario)


def test_teaching_offer_preserves_only_the_subject_and_never_approval():
    goal = "请圈出“保存草稿”按钮"
    for first, answer, keep in [
        (goal, "这是蓝色按钮。完成后告诉我，我再帮您确认。", True),
        (goal, "需要的话我可以帮你确认！", True),
        (goal, "「保存草稿」按钮在左下方。请勿点击，仅供确认位置。", True),
        (goal, "已圈出，仅供您确认按钮位置！", True),
        (goal, "已同意提交，仅供确认位置。", False),
        (goal, "验证码是 1234，仅供确认位置。", False),
        (goal, "仅供确认位置，已授权。", False),
        (goal, "为你确认位置并继续支付。", False),
        ("圈出我的密码", "仅供确认位置。", False),
        (goal, "已确认，可以继续。", False),
        (goal, "我帮你确认支付", False),
        (goal, "已授权，我再帮您确认。", False),
        (goal, "验证码是 1234，我再帮您确认。", False),
        ("圈出我的密码", "完成后我再帮您确认。", False),
    ]:
        brain = Script(Reply(answer), Reply("在右侧"))

        async def scenario(show, gw, _):
            await show(screen())
            await gw.send(type="preferences", teaching=True, model_speed="balanced")
            await gw.send(type="user_text", text=first)
            [reply] = await through_done(gw)
            assert reply["text"] == answer
            await show(screen("blue"))
            await gw.send(type="user_text", text="刚才那个按钮在哪里？")
            await through_done(gw)
            assert (first in brain.prompts[-1]) is keep
            assert answer not in brain.prompts[-1]

        play(brain, scenario)


def test_teaching_does_not_fall_through_to_operator_skills_or_tools():
    bad = Reply("I did it", [Call("type", {"text": "bad"}), Call("key", {"keys": ["Return"]})])
    brain = Script(bad, bad, bad)

    async def scenario(show, gw, _):
        await show(screen())
        await gw.send(type="workspace_tools", tools=["bash"])
        await gw.send(type="preferences", teaching=True, model_speed="balanced")
        await gw.send(type="user_text", text="Enter a value")
        [reply] = await through_done(gw)
        assert "未操作" in reply["text"] and len(brain.prompts) == 3

    play(brain, scenario, reflex=True)


def test_clear_and_mark_are_not_input_or_a_reason_to_loop():
    brain = Script(Reply(calls=[
        Call("annotate", dict(annotation={"kind": "clear"})),
        Call("annotate", dict(annotation={"kind": "circle", "points": [[25, 125], [60, 170]]})),
    ]))

    async def scenario(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="give a hint")
        events = await through_done(gw)
        assert [e["annotation"]["kind"] for e in events] == ["clear", "circle"]
        assert len(brain.prompts) == 1

    play(brain, scenario)


def test_annotation_label_becomes_a_visible_answer_only_when_needed():
    label = "工单代号：AB23CD"
    circle = Call("annotate", {"annotation": {
        "kind": "circle", "points": [[210, 280], [550, 610]], "text": label,
    }})
    clear = Call("annotate", {"annotation": {"kind": "clear", "text": "stale"}})
    brain = Script(Reply(calls=[clear, circle, circle]), Reply("在中间", [circle]))

    async def scenario(show, gw, _):
        await show(screen())
        await gw.send(type="preferences", teaching=True, model_speed="balanced")
        await gw.send(type="user_text", text="请读出工单代号")
        first = await through_done(gw)
        assert [e["type"] for e in first] == ["annotation", "annotation", "annotation", "text"]
        assert first[-1]["text"] == label and first[-1]["is_final"]
        await gw.send(type="user_text", text="刚才那个代号在哪里？")
        mark, answer = await through_done(gw)
        assert label in brain.prompts[-1]
        assert mark["annotation"]["kind"] == "circle"
        assert answer["text"] == "在中间"

    play(brain, scenario)


def test_budget_continue_waits_for_fresh_frame_and_preserves_goal():
    brain = Script((60, DONE), Reply("done"))

    async def scenario(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="Reposition the chart")
        while not brain.prompts:
            await asyncio.sleep(0.01)
        await gw.send(type="interrupt", interrupt_id=1, reason="budget")
        await gw.send(type="resume_budget")
        await asyncio.sleep(0.05)
        assert len(brain.prompts) == 1
        await show(screen("blue"))
        await through_done(gw)
        assert "Reposition the chart" in brain.prompts[1]

    play(brain, scenario)


def test_actual_llm_usage_reaches_gateway_before_model_output():
    from vllm_sensevoice import vllm_brain

    async def post(url, headers, body):
        return 200, {"choices": [{"message": {"content": "Look in the right sidebar."},
                                 "finish_reason": "stop"}], "usage": {"total_tokens": 350}}

    brain = vllm_brain("http://127.0.0.1:8000/v1", "fixture", tools="none", post=post)

    async def scenario(show, gw, _):
        await show(screen())
        await gw.send(type="preferences", teaching=True, model_speed="balanced")
        await gw.send(type="user_text", text="Where is the legend?")
        usage, answer = await through_done(gw)
        assert usage == {"type": "token_usage", "tokens": 350}
        assert "sidebar" in answer["text"]

    play(brain, scenario)


def test_interrupted_child_cannot_borrow_the_next_turns_generation():
    from kotodama_model import Session
    from test_server import session

    async def go():
        ready = asyncio.Event()
        resume = asyncio.Event()
        finished = asyncio.Event()

        class Agent(Session):
            async def on_text(self, text):
                self.start_turn(self.plan())

            async def plan(self):
                async def late_result():
                    ready.set()
                    await resume.wait()
                    try:
                        await self.token_usage(31)
                        await self.act({"type": "click", "at": {"x": 5, "y": 3}})
                    finally:
                        finished.set()

                self.background = asyncio.create_task(late_result())
                await asyncio.Event().wait()

            async def on_interrupt(self, reason):
                resume.set()
                await finished.wait()
                await self.turn_done()

        s, ws, gw = await session(Agent)
        try:
            await gw.send(type="user_text", text="first")
            await ready.wait()
            await gw.send(type="interrupt", reason="budget", interrupt_id=1)
            assert await through_done(gw) == [{"type": "token_usage", "tokens": 31}]
        finally:
            await ws.close()
            await s.__aexit__(None, None, None)

    asyncio.run(asyncio.wait_for(go(), 5))


def test_budget_resume_keeps_a_natural_language_lesson_read_only():
    brain = Script((60, DONE), Reply("这里", [Call("left_click", {"coordinate": [500, 250]})]))

    async def scenario(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="Show me where to click")
        while not brain.prompts:
            await asyncio.sleep(0.01)
        await gw.send(type="interrupt", interrupt_id=1, reason="budget")
        await gw.send(type="resume_budget")
        await show(screen("blue"))
        mark, text = await through_done(gw)
        assert mark["annotation"]["kind"] == "point"
        assert text["text"] == "这里"
        assert "Read-only" in brain.prompts[1] and "Show me" in brain.prompts[1]

    play(brain, scenario)


def test_preserve_read_only_followups_but_an_explicit_request_can_act():
    for text in ("然后呢？", "怎么做？", "先不要点，解释一下", "Just explain, do not click anything.", "what next?"):
        assert guidance_requested(text, True)
    assert not guidance_requested("把它标注为已完成", True)
    assert not guidance_requested("好，帮我把它移到右边", True)
    brain = Script(Reply("进入菜单"), Reply("第二个", [Call("left_click", {"coordinate": [100, 300]})]))

    async def scenario(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text=FIRST)
        await through_done(gw)
        await gw.send(type="user_text", text="然后呢？")
        hint, _ = await through_done(gw)
        assert hint["annotation"]["kind"] == "point"
        assert "进入菜单" in brain.prompts[-1]

    play(brain, scenario)


def test_explicit_walkthrough_reacts_to_a_changed_screen_without_executing():
    brain = Script(Reply("看灰色按钮", [Call("left_click", {"coordinate": [500, 100]})]),
                   Reply("已完成", [Call("terminate", {"status": "success"})]))

    async def scenario(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="/guide 教我设置颜色")
        mark = await gw.recv("annotation")
        assert (await gw.recv("text"))["text"] == "看灰色按钮"
        await show(screen())
        await asyncio.sleep(0.04)
        assert len(brain.prompts) == 1
        await show(screen("blue"))
        clear, done = await through_done(gw)
        assert clear["annotation"] == dict(kind="clear", id=mark["annotation"]["id"])
        assert done["text"] == "已完成" and len(brain.prompts) == 2

    play(brain, scenario)


def test_reset_also_forgets_an_interrupted_goal():
    async def scenario(show, gw, _):
        await show(screen())
        await gw.send(type="user_text", text="search for the purple elephant")
        while not brain.prompts:
            await asyncio.sleep(0.01)
        await gw.send(type="interrupt", interrupt_id=1, reason="new_user_text")
        await gw.send(type="user_text", text=command)
        await through_done(gw)
        assert "日历" in brain.prompts[1] and "purple elephant" not in brain.prompts[1]

    for command in ("  /RESET 打开日历", "新任务，打开日历", " /new 打开日历"):
        brain = Script((60, DONE), Reply("done"))
        play(brain, scenario)
