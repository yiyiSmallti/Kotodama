import json

import pytest

from kotodama_model.computer_use import Call, clicks_in, parse_reply, region, to_action, uses_pixels


def px(x, y):
    return int(x), int(y)


def api(*calls):
    return [(n, json.dumps(a)) for n, a in calls]


CLICK = {"type": "click", "at": {"x": 500, "y": 250}, "button": "left", "count": 1}


@pytest.mark.parametrize(
    "text, tool_calls",
    [
        # Any model behind a server with a parser for it.
        (None, api(("computer_use", {"action": "left_click", "coordinate": [500, 250]}))),
        # Qwen2.5-VL, Qwen3-VL
        (
            '<tool_call>\n{"name": "computer_use", "arguments": {"action": "left_click", "coordinate": [500, 250]}}\n</tool_call>',
            None,
        ),
        # Qwen3.5 and later, Qwen4
        (
            "<tool_call>\n<function=computer_use>\n<parameter=action>\nleft_click\n</parameter>\n"
            "<parameter=coordinate>\n[500, 250]\n</parameter>\n</function>\n</tool_call>",
            None,
        ),
        # The action as the name of the function
        (None, api(("left_click", {"coordinate": [500, 250]}))),
        ('{"name": "computer_use", "arguments": {"action": "left_click", "coordinate": "[500, 250]"}}', None),
        # UI-TARS, Doubao, GLM-4.5V
        ("Thought: The button.\nAction: click(start_box='(500,250)')", None),
        ("Thought: The button.\nAction: click(point='<point>500 250</point>')", None),
        ("<|begin_of_box|>left_click(start_box='[500,250]', element_info='Save (as)')<|end_of_box|>", None),
    ],
)
def test_every_format_reads_as_the_same_click(text, tool_calls):
    r = parse_reply(text, tool_calls)
    assert r.error is None and len(r.calls) == 1
    assert to_action(r.calls[0], px) == CLICK


CALL = {"action": "type", "text": 'a "b" </i>\n{c}: 1'}
TEXT = CALL["text"]
JSON = json.dumps({"name": "computer_use", "arguments": CALL})
CLICK_ARGS = {"action": "left_click", "coordinate": [500, 250]}


def dsml(wrapper, sp):
    d = f"<｜DSML｜{sp}"
    e = f"</｜DSML｜{sp}"
    return (
        f'{d}{wrapper}>\n{d}invoke name="computer_use">\n{d}parameter name="action" string="true">type{e}parameter>\n'
        f'{d}parameter name="text" string="true">{TEXT}{e}parameter>\n{e}invoke>\n'
        f'{d}invoke name="computer_use">\n{d}parameter name="action" string="true">left_click{e}parameter>\n'
        f'{d}parameter name="coordinate" string="false">[500, 250]{e}parameter>\n{e}invoke>\n{e}{wrapper}>'
    )


def args(pair, **values):
    return "".join(pair.format(k, v if isinstance(v, str) else json.dumps(v)) for k, v in values.items())


def xml(call, pair):
    """Both calls, each written with ``call`` around its ``pair``s."""
    return "\n".join(call.replace("ARGS", args(pair, **a)) for a in (CALL, CLICK_ARGS))


K3 = '<|open|>argument key="{}" type="string"<|sep|>{}<|close|>argument<|sep|>'
FORMATS = {
    "qwen4": xml("<tool_call>\n<function=computer_use>\nARGS</function>\n</tool_call>", "<parameter={}>\n{}\n</parameter>\n"),
    "mimo": xml("<tool_call><function=computer_use>ARGS</function></tool_call>", "<parameter={}>{}</parameter>"),
    "seed": xml(
        "<seed:tool_call><function=computer_use>ARGS</function></seed:tool_call>", "<parameter={}>{}</parameter>"
    ),
    "deepseek v3.2": dsml("function_calls", ""),
    "deepseek v4": dsml("tool_calls", ""),
    "deepseek v4.1": dsml("calls", " "),
    "deepseek v3.1": "<｜tool▁calls▁begin｜>"
    + "".join(
        f"<｜tool▁call▁begin｜>computer_use<｜tool▁sep｜>{json.dumps(a)}<｜tool▁call▁end｜>" for a in (CALL, CLICK_ARGS)
    )
    + "<｜tool▁calls▁end｜>",
    "deepseek v3": "<｜tool▁calls▁begin｜>"
    + "\n".join(
        f"<｜tool▁call▁begin｜>function<｜tool▁sep｜>computer_use\n```json\n{json.dumps(a)}\n```<｜tool▁call▁end｜>"
        for a in (CALL, CLICK_ARGS)
    )
    + "<｜tool▁calls▁end｜>",
    "glm": xml(
        "<tool_call>computer_use\nARGS</tool_call>", "<arg_key>{}</arg_key>\n<arg_value>{}</arg_value>\n"
    ),
    "hunyuan 4": "<tool_calls:6124>"
    + xml(
        "<tool_call:6124>computer_use<tool_sep:6124>ARGS</tool_call:6124>",
        "<arg_key:6124>{}</arg_key:6124><arg_value:6124>{}</arg_value:6124>",
    )
    + "</tool_calls:6124>",
    "hunyuan, prompted": "\n".join(
        f"<tool_call>computer_use={json.dumps(a)}</tool_call>" for a in (CALL, CLICK_ARGS)
    ),
    "hunyuan, prompted (2)": "\n".join(
        f"<tool_call>computer_use({json.dumps(a)})</tool_call>" for a in (CALL, CLICK_ARGS)
    ),
    "hunyuan a13b": "<tool_calls>["
    + ", ".join(json.dumps({"name": "computer_use", "arguments": a}) for a in (CALL, CLICK_ARGS))
    + "]</tool_calls>",
    "kimi k2": "<|tool_calls_section_begin|>"
    + "".join(
        f"<|tool_call_begin|>functions.computer_use:{i}<|tool_call_argument_begin|>{json.dumps(a)}<|tool_call_end|>"
        for i, a in enumerate((CALL, CLICK_ARGS))
    )
    + "<|tool_calls_section_end|>",
    "kimi k3": "<|open|>tools<|sep|>"
    + xml('<|open|>call tool="computer_use" index="1"<|sep|>ARGS<|close|>call<|sep|>', K3)
    + "<|close|>tools<|sep|>",
    "minimax m2": "<minimax:tool_call>"
    + xml('<invoke name="computer_use">\nARGS</invoke>', '<parameter name="{}">{}</parameter>\n')
    + "</minimax:tool_call>",
    "step3": xml(
        '<steptml:invoke name="computer_use">ARGS</steptml:invoke>',
        '<steptml:parameter name="{}">{}</steptml:parameter>',
    ),
    "muse": "<atem:function_calls>\n"
    + xml('<atem:invoke name="computer_use">\nARGS</atem:invoke>', '<atem:parameter name="{}">{}</atem:parameter>\n')
    + "</atem:function_calls>",
    "mistral": "".join(f"[TOOL_CALLS]computer_use{json.dumps(a)}" for a in (CALL, CLICK_ARGS)),
    "mistral [ARGS]": "".join(f"[TOOL_CALLS]computer_use[ARGS]{json.dumps(a)}" for a in (CALL, CLICK_ARGS)),
    "mistral, old": "[TOOL_CALLS] "
    + json.dumps([{"name": "computer_use", "arguments": a} for a in (CALL, CLICK_ARGS)]),
    "llama": "<|python_tag|>"
    + "; ".join(json.dumps({"name": "computer_use", "parameters": a}) for a in (CALL, CLICK_ARGS)),
    "llama 4": f"<|python_start|>[computer_use(action='type', text={TEXT!r}), left_click(coordinate=[500, 250])]<|python_end|>",
    "lfm2": f"<|tool_call_start|>[type(text={TEXT!r}), left_click(coordinate=[500, 250])]<|tool_call_end|>",
    "cohere": "<|START_ACTION|>[\n"
    + ",".join(
        json.dumps({"tool_call_id": "0", "tool_name": "computer_use", "parameters": a}) for a in (CALL, CLICK_ARGS)
    )
    + "]<|END_ACTION|>",
    "internvl": f"<|action_start|><|plugin|>{json.dumps({'name': 'computer_use', 'parameters': CALL})}<|action_end|>",
    "gemma 4": f'<|tool_call>call:computer_use{{action:<|"|>type<|"|>,text:<|"|>{TEXT}<|"|>}}<tool_call|>'
    '<|tool_call>call:computer_use{action:<|"|>left_click<|"|>,coordinate:[500,250]}<tool_call|>',
    "json in a fence": f"```json\n{json.dumps([CALL, CLICK_ARGS])}\n```",
    "json, a fence each": "\nThen:\n".join(
        f"```json\n{json.dumps({'name': 'computer_use', 'arguments': a}, indent=2)}\n```" for a in (CALL, CLICK_ARGS)
    ),
    "json only": "\n".join(json.dumps({"name": "computer_use", "arguments": a}) for a in (CALL, CLICK_ARGS)),
}


@pytest.mark.parametrize("name", FORMATS)
def test_text_formats_of_each_vendor(name):
    for before, said in (("", ""), ("Saving.\n", "Saving."), ("<think>click(x=1)</think>", "")):
        r = parse_reply(before + FORMATS[name])
        assert r.error is None
        assert to_action(r.calls[0], px) == {"type": "type_text", "text": TEXT}
        if name != "internvl":
            assert len(r.calls) == 2 and to_action(r.calls[1], px) == CLICK
        if name not in ("llama 4", "lfm2"):
            assert r.text == said


@pytest.mark.parametrize("name", FORMATS)
def test_a_reply_cut_anywhere_never_yields_a_wrong_call(name):
    whole = [str(c) for c in parse_reply(FORMATS[name]).calls]
    for end in range(len(FORMATS[name])):
        got = [str(c) for c in parse_reply(FORMATS[name][:end]).calls]
        assert got == whole[: len(got)], FORMATS[name][:end]


def test_minimax_m3():
    n = "]<]minimax[>["
    r = parse_reply(
        f'{n}<tool_call>\n{n}<invoke name="computer_use">{n}<action>left_click{n}</action>'
        f"{n}<coordinate>{n}<item>500{n}</item>{n}<item>250{n}</item>{n}</coordinate>{n}</invoke>\n"
        f'{n}<invoke name="computer_use">{n}<action>key{n}</action>'
        f"{n}<keys>{n}<item>ctrl{n}</item>{n}<item>s{n}</item>{n}</keys>{n}</invoke>\n{n}</tool_call>"
    )
    assert r.error is None and not r.text
    assert [to_action(c, px) for c in r.calls] == [CLICK, {"type": "key", "combo": "ctrl+s"}]


def test_minicpm_escapes_its_values():
    r = parse_reply('<function name="type"><param name="text">a &lt; b</param></function>')
    assert to_action(r.calls[0], px)["text"] == "a < b"


def test_another_format_in_a_text_to_type_stays_text():
    typed = '[TOOL_CALLS]wait{} <invoke name="wait"></invoke> wait()'
    (c,) = parse_reply(f"<tool_call>{json.dumps({'name': 'type', 'arguments': {'text': typed}})}</tool_call>").calls
    assert to_action(c, px)["text"] == typed


def test_garbled_glm_runs_nothing():
    # As GLM-5.4 wrote it when asked for JSON in the prompt.
    r = parse_reply('<tool_call>computer_use<arg_key>action": "left_click", "coordinate": [390, 245]}</arg_value></tool_call>')
    assert r.calls == [] and r.error


def test_points():
    def at(**args):
        return to_action(Call("left_click", args), px)["at"]

    assert at(x=1, y=2) == at(coordinate={"x": 1, "y": 2}) == at(bbox_2d=[0, 1, 2, 3]) == {"x": 1, "y": 2}
    assert at(box_2d=[1, 0, 3, 2]) == {"x": 1, "y": 2}  # Gemini: y first


def test_which_models_answer_in_pixels():
    for m in ("claude-haiku-5-5", "glm/glm-5.3-flash", "Qwen/Qwen2.5-VL-7B-Instruct", "UI-TARS-1.5-7B", "gpt-6-luna"):
        assert uses_pixels(m), m
    for m in ("Qwen/Qwen3-VL-8B-Instruct", "qwen4", "gemini-4-hydrogen", "gpt-oss-120b", "glm-4.5v", "ui-tars-72b"):
        assert not uses_pixels(m), m


def test_batch_keeps_order_and_text():
    r = parse_reply(
        "Saving.\n"
        '<tool_call>{"name":"computer_use","arguments":{"action":"type","text":"a </b> 1"}}</tool_call>\n'
        '<tool_call>{"name":"computer_use","arguments":{"action":"key","keys":["ctrl","s"]}}</tool_call>'
        '<tool_call>{"name":"computer_use","arguments":{"action":"terminate","status":"success"}}</tool_call>'
    )
    assert r.text == "Saving." and r.error is None
    assert [c.action for c in r.calls] == ["type", "key", "terminate"]
    assert to_action(r.calls[0], px) == {"type": "type_text", "text": "a </b> 1"}
    assert to_action(r.calls[1], px) == {"type": "key", "combo": "ctrl+s"}


def test_xml_text_is_taken_literally():
    r = parse_reply(
        "<tool_call><function=computer_use><parameter=action>type</parameter>"
        "<parameter=text>\n  12\n\ntrue\n</parameter></function></tool_call>"
    )
    assert to_action(r.calls[0], px)["text"] == "  12\n\ntrue"


def test_nothing_runs_after_a_call_that_cannot_be_read():
    good = '<tool_call>{"name":"computer_use","arguments":{"action":"wait"}}</tool_call>'
    for bad in (
        "<tool_call>{oops}</tool_call>",
        '<tool_call>{"name":"computer_use","arguments":{"action":"format_disk"}}</tool_call>',
        "<tool_call><function=computer_use><parameter=action>type</parameter><parameter=text>rm -r",
    ):
        r = parse_reply(good + bad + good)
        assert [c.action for c in r.calls] == ["wait"] and r.error
    assert parse_reply("Action: click(start_box='(5").error
    r = parse_reply('Hm.<|tool_magic|>{"x": 1}')
    assert r.error and not r.text


def test_cut_off_replies_and_thoughts_are_not_acted_on():
    good = '<tool_call>{"name":"computer_use","arguments":{"action":"wait"}}</tool_call>'
    assert parse_reply(good, complete=False).calls == []
    assert parse_reply(None, api(("computer_use", {"action": "wait"})), complete=False).calls == []
    assert parse_reply(f"<think>maybe {good}</think>No.").calls == []
    assert parse_reply(f"maybe {good}</think>\n\nNo.").text == "No."
    assert parse_reply(f"<think>maybe {good}").calls == []


@pytest.mark.parametrize(
    "args, want",
    [
        ({"pixels": -300}, ("down", 3)),
        ({"pixels": 100}, ("up", 1)),
        ({"pixels": -5}, ("down", 5)),
        ({"direction": "down", "step": 5}, ("down", 5)),
        ({"scroll_direction": "left", "scroll_amount": 2}, ("left", 2)),
        ({"direction": "up", "pixels": -99999}, ("up", 30)),
    ],
)
def test_scroll(args, want):
    a = to_action(Call("scroll", args), px)
    assert (a["direction"], a["amount"]) == want and "at" not in a


def test_other_actions():
    def act(text, **kw):
        (c,) = parse_reply(text).calls
        return to_action(c, px, **kw)

    assert act("hotkey(key='ctrl shift t')")["combo"] == "ctrl+shift+t"
    assert act(r"type(content='it\'s\n')")["text"] == "it's\n"
    drag = {"type": "drag", "from": {"x": 1, "y": 2}, "to": {"x": 3, "y": 4}}
    assert act("drag(start_box='(1,2)', end_box='(3,4)')") == drag
    qwen = '{"name":"computer_use","arguments":{"action":"left_click_drag","coordinate":[3,4]}}'
    assert act(qwen, cursor={"x": 1, "y": 2}) == drag
    with pytest.raises(ValueError):
        act(qwen)
    assert act("left_double(start_box='(1,2,3,4)')") == {**CLICK, "at": {"x": 2, "y": 3}, "count": 2}
    assert to_action(Call("wait", {"time": 60}), px)["duration_ms"] == 8000
    held = {"type": "hold_key", "combo": "shift+right", "duration_ms": 1500}
    assert to_action(Call("hold_key", {"keys": ["shift", "right"], "time": 1.5}), px) == held
    assert to_action(Call("hold_key", {"text": "shift+right", "duration": 1.5}), px) == held  # as Claude's own tool
    assert act('{"name":"hold_key","arguments":{"keys":["w"],"time":"60"}}')["duration_ms"] == 8000
    assert parse_reply("FAIL()").calls[0].args["status"] == "failure"
    assert region(Call("zoom", {"region": [30, 40, 10, 20]})) == (10, 20, 30, 40)
    for bad in (Call("left_click"), Call("key"), Call("type"), Call("scroll", {"pixels": 0}), Call("zoom"),
                Call("hold_key", {"time": 1}), Call("hold_key", {"keys": ["w"], "time": 0})):
        with pytest.raises(ValueError):
            to_action(bad, px)


BARE = json.dumps({"name": "computer_use", "arguments": CLICK_ARGS})


@pytest.mark.parametrize(
    "call",
    [
        BARE,
        json.dumps({"name": "computer_use", **CLICK_ARGS}),
        json.dumps({"name": "computer_use", "parameters": CLICK_ARGS}),
        json.dumps({"name": "computer_use", "arguments": json.dumps(CLICK_ARGS)}),
        json.dumps({"arguments": CLICK_ARGS, "name": "computer_use"}),
        json.dumps({"id": "1", "type": "function", "function": {"name": "computer_use", "arguments": CLICK_ARGS}}),
        json.dumps([{"name": "left_click", "arguments": {"coordinate": [500, 250]}}]),
        json.dumps(CLICK_ARGS),
        BARE + "\n</tool_call>",
        BARE + "\nThis starts the cue.",
    ],
)
@pytest.mark.parametrize("said", ["The advice is right: {S16} is next.\n\n", "看到了，按 GO。\n", "<think>so</think>I press it.\n"])
def test_json_without_a_tag_after_some_text_is_a_call(call, said):
    r = parse_reply(said + call)
    assert r.error is None and [to_action(c, px) for c in r.calls] == [CLICK]
    assert r.text == said.replace("<think>so</think>", "").strip()


def test_json_without_a_tag_that_ends_a_sentence_is_a_call():
    for said in ("I press it. ", "我来按：", "Action: "):
        r = parse_reply(said + BARE)
        assert r.error is None and len(r.calls) == 1 and r.text == said.strip()


def test_json_that_is_only_talked_about_is_not_run():
    for text in ('The file has {"name": "x"} in it.', 'It says:\n{"name": "report", "action": "none"}', "A set {a, b}."):
        r = parse_reply(text)
        assert r.calls == [] and r.error is None and r.text == text
    # It may have been meant as a call. A plain answer would end the task, so the model is told instead.
    r = parse_reply(f"I would write {BARE} to press it.")
    assert r.calls == [] and "line of its own" in r.error
    r = parse_reply("I press it.\n" + BARE[:-9])
    assert r.calls == [] and r.error


def test_what_a_zoom_is_to_click_on():
    for args, target in (
        ({}, ""), ({"text": "the state"}, ""), ({"click": "gear"}, "gear"), ({"click": " gear ", "text": "x"}, "gear"),
        ({"click": True, "text": "gear"}, "gear"), ({"click": True}, ""), ({"click": False, "text": "gear"}, ""),
        ({"click": "false", "text": "gear"}, ""), ({"click": None}, ""), ({"click": [1, 2]}, ""),
        ({"click": "left_click"}, ""), ({"click": "left_click", "text": "gear"}, "gear"),
    ):  # fmt: skip
        assert clicks_in(Call("zoom", args)) == target, args


@pytest.mark.parametrize("action", ["key", "hold_key"])
@pytest.mark.parametrize("keys", [["command", "t"], "CMD+t", ["Cmd+t"]])
def test_platform_key_names(action, keys):
    call = Call(action, {"keys": keys})
    assert to_action(call, px, platform="linux")["combo"] == "super+t"
    for platform in ("darwin", "macos", "windows"):
        assert to_action(call, px, platform=platform) == to_action(call, px)


@pytest.mark.parametrize(("text", "parts"), [
    ("abc\n", ["abc", "Return"]),
    ("a\nb\r\n\r\n", ["a\nb", "Return"]),
    ("a\nb ", ["a\nb "]),
    ("\n", ["Return"]),
])
def test_only_trailing_newlines_submit(text, parts):
    from kotodama_model.computer_use import input_steps

    steps = input_steps(to_action(Call("type", {"text": text}), px))
    assert steps == [{"type": "key", "combo": "Return"} if p == "Return" else {"type": "type_text", "text": p}
                     for p in parts]
