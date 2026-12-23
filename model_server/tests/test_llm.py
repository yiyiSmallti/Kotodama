import asyncio
import base64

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
