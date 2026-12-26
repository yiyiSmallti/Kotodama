import asyncio
import base64
import json

import pytest

from kotodama_model.llm import ApiError, Model

CLICK = {"action": "left_click", "coordinate": [500, 250]}
JSON = '{"action": "left_click", "coordinate": [500, 250]}'
WRITTEN = f'<tool_call>{{"name": "computer_use", "arguments": {JSON}}}</tool_call>'


def server(*answers):
    """A fake transport, and the requests it was sent."""
    asked, answers = [], list(answers)

    async def post(url, headers, body):
        asked.append((url, headers, body))
        return answers.pop(0)

    return post, asked


def ask(model, times=1):
    async def go():
        return [await model([b"jpeg"], "go") for _ in range(times)]

    return asyncio.run(go())


def chat(content=None, calls=(), finish="stop"):
    calls = [{"type": "function", "function": {"name": "computer_use", "arguments": a}} for a in calls]
    message = {"role": "assistant", "content": content, "tool_calls": calls or None}
    return 200, {"choices": [{"message": message, "finish_reason": finish}]}


def responses(status="completed"):
    return 200, {
        "status": status,
        "error": None,
        "output": [
            {"type": "reasoning", "summary": []},
            {"type": "message", "content": [{"type": "output_text", "text": "ok"}]},
            {"type": "function_call", "name": "computer_use", "arguments": JSON},
        ],
    }


def anthropic(stop="tool_use"):
    return 200, {
        "content": [
            {"type": "thinking", "thinking": "hm"},
            {"type": "text", "text": "ok"},
            {"type": "tool_use", "id": "1", "name": "computer_use", "input": CLICK},
        ],
        "stop_reason": stop,
    }


def gemini(finish="STOP"):
    parts = [
        {"text": "hm", "thought": True},
        {"text": "ok"},
        {"functionCall": {"name": "computer_use", "args": CLICK}, "thoughtSignature": "x"},
    ]
    return 200, {"candidates": [{"content": {"parts": parts}, "finishReason": finish}]}


@pytest.mark.parametrize(
    "base, api, url, key, answer, cut",
    [
        ("http://x/v1/", "auto", "http://x/v1/chat/completions", "authorization",
         chat("ok", [JSON]), chat("ok", [JSON], "length")),
        ("https://api.openai.com", "responses", "https://api.openai.com/v1/responses", "authorization",
         responses(), responses("incomplete")),
        ("https://api.anthropic.com", "auto", "https://api.anthropic.com/v1/messages", "x-api-key",
         anthropic(), anthropic("max_tokens")),
        ("https://generativelanguage.googleapis.com", "auto",
         "https://generativelanguage.googleapis.com/v1beta/models/m:generateContent", "x-goog-api-key",
         gemini(), gemini("MAX_TOKENS")),
    ],
)
def test_every_api(base, api, url, key, answer, cut):
    post, asked = server(answer, cut)
    good, bad = ask(Model(base, "m", api=api, api_key="k", post=post), 2)
    assert good.text == "ok" and [(c.action, c.args) for c in good.calls] == [
        ("left_click", {"coordinate": [500, 250]})
    ]
    assert bad.error and not bad.calls
    assert asked[0][0] == url
    # Each vendor gets the key in its own header, and only there.
    assert [h for h, v in asked[0][1].items() if v in ("k", "Bearer k")] == [key]
    body = str(asked[0][2])
    assert base64.b64encode(b"jpeg").decode() in body and "left_click_drag" in body


def test_an_openai_address_at_google_is_chat():
    post, asked = server(chat("hi"))
    ask(Model("https://generativelanguage.googleapis.com/v1beta/openai", "m", post=post))
    assert asked[0][0].endswith("/v1beta/openai/chat/completions")


def test_falls_back_to_the_prompt_and_remembers():
    refusal = 400, {"error": {"message": '"auto" tool choice requires --tool-call-parser'}}
    post, asked = server(refusal, chat(WRITTEN), chat(WRITTEN), refusal)
    for r in ask(Model("http://x/v1", "m", post=post), 2):
        assert [c.action for c in r.calls] == ["left_click"]
    assert ["tools" in body for _, _, body in asked] == [True, False, False]
    assert "<tools>" in asked[1][2]["messages"][0]["content"][1]["text"]
    with pytest.raises(ApiError):
        ask(Model("http://x/v1", "m", tools="api", post=post))


@pytest.mark.parametrize("name", ["glm/glm-5.3-flash", "GLM-5.3-Flash"])
def test_glm_flash_prompt_requests_bare_json_for_explicit_and_fallback_calls(name):
    written = '{"name":"computer_use","arguments":' + JSON + "}"
    refusal = 400, {"error": {"message": "Unsupported parameter: tools"}}
    for mode in ("auto", "prompt"):
        post, asked = server(*([refusal] if mode == "auto" else []), chat("Save\n" + written),
                             chat(written, finish="length"))
        reply, cut = ask(Model("http://x/v1", name, tools=mode, post=post), 2)
        assert reply.text == "Save" and [call.action for call in reply.calls] == ["left_click"]
        assert cut.error and not cut.calls
        if mode == "auto":
            native = asked[0][2]
            assert native["tools"] and native["messages"][0]["content"][1]["text"] == "go"
        for _, _, body in asked[-2:]:
            text = body["messages"][0]["content"][1]["text"]
            assert "tools" not in body and "<tool" not in text
            assert "JSON" in text and "computer_use" in text and "annotate" in text and text.endswith("go")
            example = next(line for line in text.splitlines() if line.startswith('{"name":'))
            assert json.loads(example) == {"name": "computer_use", "arguments": {}}


def test_without_tools_the_text_comes_back_as_it_is():
    answers = {"chat": chat(WRITTEN), "responses": responses(), "anthropic": anthropic(), "gemini": gemini()}
    for api, answer in answers.items():
        post, asked = server(answer)
        [reply] = ask(Model("http://x/v1", "m", api=api, tools="none", post=post))
        assert reply.text == (WRITTEN if api == "chat" else "ok") and not reply.calls and not reply.error
        assert "tools" not in asked[0][2] and "computer_use" not in str(asked[0][2])
    # A refusal that mentions tools does not bring the tool prompt back.
    post, asked = server((400, {"error": {"message": "no tool here"}}))
    with pytest.raises(ApiError):
        ask(Model("http://x/v1", "m", tools="none", post=post))
    assert len(asked) == 1


def test_leaves_out_what_a_server_does_not_take():
    post, asked = server(
        (400, {"error": {"message": "Unsupported parameter: 'max_tokens'. Use 'max_completion_tokens' instead."}}),
        (400, {"error": {"message": "'temperature' does not support 0 with this model."}}),
        chat("hi"),
        chat("hi"),
        (401, {"error": {"message": "bad key"}}),
    )
    model = Model("http://x/v1", "m", post=post)
    ask(model, 2)
    for _, _, body in asked[2:4]:
        assert "max_tokens" not in body and body["max_completion_tokens"] == 4096 and "temperature" not in body
    with pytest.raises(ApiError, match="401: bad key"):
        ask(model)


def test_does_not_ask_with_a_temperature_that_is_known_to_be_refused():
    for name, sent in (("kimi-k3.2-flash", False), ("openai/gpt-6-luna", False), ("qwen3.8-flash", True)):
        post, asked = server(chat("hi"))
        ask(Model("http://x/v1", name, post=post))
        assert ("temperature" in asked[0][2]) == sent, name


def test_thinking_with_tools_moves_to_the_responses_api():
    refusal = 400, {"error": {"message": "Function tools conflict with the requested 'reasoning_effort' in Chat Completions."}}
    post, asked = server(refusal, responses(), responses())
    ask(Model("http://x/v1", "gpt-6-luna", reasoning_effort="low", post=post), 2)
    assert [url for url, _, _ in asked] == ["http://x/v1/chat/completions"] + ["http://x/v1/responses"] * 2
    for _, _, body in asked[1:]:
        assert body["tools"] and body["reasoning"] == {"effort": "low"}


def test_effort_and_coordinates():
    where = {
        "chat": lambda b: b["reasoning_effort"],
        "responses": lambda b: b["reasoning"]["effort"],
        "anthropic": lambda b: b["output_config"]["effort"],
        "gemini": lambda b: b["generationConfig"]["thinkingConfig"]["thinkingLevel"],
    }
    answers = {"chat": chat("hi"), "responses": responses(), "anthropic": anthropic(), "gemini": gemini()}
    for api, effort in where.items():
        post, asked = server(answers[api])
        ask(Model("http://x/v1", "m", api=api, reasoning_effort="low", post=post))
        assert effort(asked[0][2]) == "low"
    assert Model("http://x/v1", "claude-haiku-5-5", post=post).pixel_coords
    assert not Model("http://x/v1", "claude-haiku-5-5", pixel_coords=False, post=post).pixel_coords
