"""Vision-language models over HTTP, whichever API their server speaks.

    model = Model("http://127.0.0.1:8000/v1", "my-model")
    reply = await model([jpeg], "Click on Save.")     # -> computer_use.Reply

``chat`` is OpenAI's Chat Completions, which vLLM, SGLang, Ollama and most
hosted services offer; ``responses`` its successor; ``anthropic`` the Messages
API of Claude; ``gemini`` Google's ``generateContent``.

Needs httpx (``pip install -e ".[llm]"``). Cancelling a call closes
its connection, so that an interrupted model stops costing time.
"""

from __future__ import annotations

import asyncio
import base64
import logging
import os
import re
from contextlib import contextmanager
from contextvars import ContextVar
from typing import Any, Awaitable, Callable, Iterable
from urllib.parse import urlsplit

from .computer_use import Reply, parse_reply, tool, tool_prompt, uses_pixels

log = logging.getLogger(__name__)

APIS = ("chat", "responses", "anthropic", "gemini")
_KEYS = {
    "chat": ("OPENAI_API_KEY",),
    "responses": ("OPENAI_API_KEY",),
    "anthropic": ("ANTHROPIC_API_KEY",),
    "gemini": ("GEMINI_API_KEY", "GOOGLE_API_KEY"),
}
# They refuse any temperature but their own.
_OWN_TEMPERATURE = re.compile(r"kimi-?k(?:2\.[5-9]|[3-9])|gpt-?[5-9]|(?:^|/)o\d", re.I)
_RETRIED = {408, 429, 500, 502, 503, 504, 529}
_SPEED: ContextVar[str | Callable[[], str]] = ContextVar("model_speed", default="balanced")
_EFFORT = {"fast": "low", "thorough": "high"}
_USAGE: ContextVar[Callable[[int], Awaitable[None]] | None] = ContextVar("report_usage", default=None)


@contextmanager
def model_speed(preference: str | Callable[[], str]):
    """Scope a speed preference to this task and child tasks, even with a shared Model.

    Use ``with model_speed(lambda: self.model_speed)`` around work to pick up live changes
    on the next request. Balanced preserves the model's configured effort, including omission.
    """
    token = _SPEED.set(preference)
    try:
        yield
    finally:
        _SPEED.reset(token)


@contextmanager
def report_usage(async_callback: Callable[[int], Awaitable[None]]):
    """Await the callback once per billable response in this task and its child tasks.

    Only provider-reported counts are used. A truncated reply can still consume tokens.
    """
    token = _USAGE.set(async_callback)
    try:
        yield
    finally:
        _USAGE.reset(token)


def _total_tokens(answer: dict) -> int | None:
    """Read a single exact count representable by the protocol's u64 TokenUsage delta."""
    def valid(n: Any) -> bool:
        return type(n) is int and 0 <= n < 2**64

    usage = answer.get("usage")
    if isinstance(usage, dict):
        total = usage.get("total_tokens")
        if valid(total):
            return total
        inputs, outputs = usage.get("input_tokens"), usage.get("output_tokens")
        if valid(inputs) and valid(outputs) and valid(inputs + outputs):
            return inputs + outputs
    metadata = answer.get("usageMetadata")
    if isinstance(metadata, dict):
        total = metadata.get("totalTokenCount")
        if valid(total):
            return total
    return None


class ApiError(Exception):
    def __init__(self, status: int, message: str):
        super().__init__(f"HTTP {status}: {message}")
        self.status = status


# (url, headers, body) -> (HTTP status, decoded body)
Post = Callable[[str, dict, dict], Awaitable["tuple[int, Any]"]]


def api_of(base_url: str) -> str:
    """The API behind an address: ``chat`` unless it is a vendor's own."""
    url = urlsplit(base_url)
    if url.hostname == "api.anthropic.com":
        return "anthropic"
    if url.hostname == "generativelanguage.googleapis.com" and "/openai" not in url.path:
        return "gemini"
    return "chat"


def _httpx_post(timeout: float) -> Post:
    import httpx

    client = httpx.AsyncClient(timeout=httpx.Timeout(timeout, connect=10))

    async def post(url: str, headers: dict, body: dict) -> tuple[int, Any]:
        for wait in (0.5, 1.5, None):
            try:
                r = await client.post(url, headers=headers, json=body)
            except httpx.ConnectError:
                if wait is None:
                    raise
            else:
                if wait is None or r.status_code not in _RETRIED:
                    try:
                        return r.status_code, r.json()
                    except ValueError:
                        return r.status_code, r.text
            await asyncio.sleep(wait)
        raise AssertionError("unreachable")

    return post


class Model:
    """``await model(jpegs, prompt)`` asks for the next calls of ``computer_use``.

    ``tools``: ``api`` passes the tool to the server, which knows the model's
    own format; ``prompt`` describes it in the prompt; ``auto`` tries the first
    and falls back to the second; ``none`` asks for plain text, which comes back
    as it is in ``Reply.text``. ``pixel_coords``: what the model's coordinates
    are; by default what is known to suit the model of that name. ``extras``: more
    actions for the tool, see :func:`computer_use.tool`.
    """

    def __init__(
        self,
        base_url: str,
        model: str,
        *,
        api: str = "auto",
        api_key: str | None = None,
        max_tokens: int = 4096,
        tools: str = "auto",
        reasoning_effort: str | None = None,
        pixel_coords: bool | None = None,
        extras: Iterable[str] = (),
        timeout: float = 120,
        post: Post | None = None,
    ):
        self.api = api_of(base_url) if api == "auto" else api
        if self.api not in APIS:
            raise ValueError(f"unknown api {api!r}")
        base = base_url.rstrip("/")
        if not urlsplit(base).path:
            base += "/v1beta" if self.api == "gemini" else "/v1"
        self.model = model
        self.pixel_coords = uses_pixels(model) if pixel_coords is None else pixel_coords
        self.max_tokens = max_tokens
        self.reasoning_effort = reasoning_effort
        self._unsupported_efforts: set[tuple[str, str, bool]] = set()
        self._tools = tools
        self._by_api = tools not in ("prompt", "none")
        self._tool = tool(self.pixel_coords, extras)
        # Parameters that a server turned out not to take: see _adapt.
        self._temperature = not _OWN_TEMPERATURE.search(model)
        self._max_tokens_name = "max_tokens"
        self._post = post or _httpx_post(timeout)

        self._base = base
        key = api_key or next((os.environ[k] for k in _KEYS[self.api] if os.environ.get(k)), "EMPTY")
        self._headers = {
            "anthropic": {"x-api-key": key, "anthropic-version": "2023-06-01"},
            "gemini": {"x-goog-api-key": key},
        }.get(self.api, {"authorization": f"Bearer {key}"})

    @property
    def url(self) -> str:
        path = {
            "chat": "/chat/completions",
            "responses": "/responses",
            "anthropic": "/messages",
            "gemini": f"/models/{self.model.removeprefix('models/')}:generateContent",
        }[self.api]
        return self._base + path

    async def _send(self, body: dict, speed: str | None) -> tuple[int, Any]:
        # Account before parsing, including when a tool call is truncated or unusable.
        status, answer = await self._send_with_effort(body, speed)
        callback = _USAGE.get()
        if (callback is not None and 200 <= status < 300 and isinstance(answer, dict)
                and not answer.get("error")
                and answer.get("status") not in ("failed", "cancelled", "queued", "in_progress")):
            total = _total_tokens(answer)
            if total:
                await callback(total)
        return status, answer

    async def _send_with_effort(self, body: dict, speed: str | None) -> tuple[int, Any]:
        """Apply effort to this request only. Retry rejected preferences with the configured default."""
        api, url = self.api, self.url
        value = _SPEED.get() if speed is None else speed
        effort = _EFFORT.get(value() if callable(value) else value)

        def request(level: str | None) -> dict:
            if not level:
                return body
            if api == "chat":
                return {**body, "reasoning_effort": level}
            if api == "responses":
                return {**body, "reasoning": {"effort": level}}
            if api == "anthropic":
                return {**body, "output_config": {"effort": level}}
            config = {**body["generationConfig"], "thinkingConfig": {"thinkingLevel": level}}
            return {**body, "generationConfig": config}

        if effort and effort != self.reasoning_effort:
            key = (api, effort, "tools" in body)
            if key not in self._unsupported_efforts:
                status, answer = await self._post(url, self._headers, request(effort))
                if status not in (400, 422) or not re.search(
                    r"reasoning|effort|output_config|thinking[_ ]?(?:config|level)", str(answer), re.I
                ):
                    return status, answer
                # Only remember an incompatibility if the same request succeeds without the hint.
                status, answer = await self._post(url, self._headers, request(self.reasoning_effort))
                if status < 300 and isinstance(answer, dict) and not answer.get("error"):
                    self._unsupported_efforts.add(key)
                return status, answer
        return await self._post(url, self._headers, request(self.reasoning_effort))

    async def __call__(self, images: list[bytes], prompt: str, *, model_speed: str | None = None) -> Reply:
        while True:
            api = self.api
            by_api = self._by_api
            text = prompt
            if not by_api and self._tools != "none":
                text = f"{tool_prompt(self._tool, self.model)}\n\n{prompt}"
            body = getattr(self, f"_{api}_body")([base64.b64encode(i).decode() for i in images], text)
            if by_api:
                body["tools"] = self._tool_param()
            status, answer = await self._send(body, model_speed)
            if status < 300 and isinstance(answer, dict) and not answer.get("error"):
                text, calls, complete = getattr(self, f"_read_{api}")(answer)
                if self._tools == "none":
                    return Reply(text)
                return parse_reply(text, calls, complete=complete)
            error = answer.get("error", answer) if isinstance(answer, dict) else answer
            message = str(error.get("message", error) if isinstance(error, dict) else error)[:500]
            if status not in (400, 422) or not self._adapt(message.lower(), body):
                raise ApiError(status, message)

    async def guide_turn(self, images, prompt, functions=(), history=(), *, model_speed: str | None = None):
        """Text reviews and native OpenAI calls share transport, never the GUI tool parser."""
        original_api = self.api
        while True:
            api = self.api
            if original_api != api:
                # A retry after a Chat-to-Responses switch must not send Chat messages as input.
                raise ValueError("provider switched APIs, refresh workspace context")
            body = getattr(self, f"_{api}_body")([base64.b64encode(i).decode() for i in images], prompt)
            if functions:
                if api == "chat":
                    body["messages"][:0] = history
                    body["tools"] = [{"type": "function", "function": f} for f in functions]
                elif api == "responses":
                    body["input"][:0] = history
                    body["tools"] = [dict(type="function", strict=False, **f) for f in functions]
                else:
                    raise ValueError("native workspace calls require Chat Completions or Responses")
                body["tool_choice"] = "required"
            status, answer = await self._send(body, model_speed)
            if status < 300 and isinstance(answer, dict) and not answer.get("error"):
                if not functions:
                    text, _, complete = getattr(self, f"_read_{api}")(answer)
                    return text if complete else ""
                if api == "chat":
                    choice = answer["choices"][0]
                    if choice.get("finish_reason") not in ("stop", "tool_calls", None):
                        raise ValueError("incomplete tool response")
                    return choice["message"].get("tool_calls") or []
                if answer.get("status") != "completed":
                    raise ValueError("incomplete tool response")
                if any(c.get("type") == "function_call" and c.get("status", "completed") != "completed"
                       for c in answer["output"]):
                    raise ValueError("incomplete function call")
                return [dict(id=c["call_id"], type="function",
                             function=dict(name=c["name"], arguments=c["arguments"]))
                        for c in answer["output"] if c.get("type") == "function_call"]
            error = answer.get("error", answer) if isinstance(answer, dict) else answer
            message = str(error.get("message", error) if isinstance(error, dict) else error)[:500]
            if status not in (400, 422) or not self._adapt(message.lower(), body):
                raise ApiError(status, message)

    def _adapt(self, message: str, body: dict) -> bool:
        """Leaves out what the server refused; false if there is nothing to change."""
        if "max_completion_tokens" in message and "max_tokens" in body:
            self._max_tokens_name = "max_completion_tokens"
        elif "temperature" in message and self._temperature:
            self._temperature = False
        elif "tool" in message and "reasoning_effort" in message and self.api == "chat" and self._by_api and "tools" in body:
            # OpenAI's newer models do not think and take tools at once in this API.
            log.warning("no tools with reasoning_effort in chat completions; using the responses API")
            self.api = "responses"
        elif "tool" in message and self._by_api and self._tools == "auto":
            # vLLM without --enable-auto-tool-choice, or a server that knows no tools.
            log.warning("the server takes no tools (%s); describing them in the prompt", message)
            self._by_api = False
        else:
            return False
        return True

    def _tool_param(self) -> list:
        f = self._tool["function"]
        if self.api == "responses":
            return [{"type": "function", **f, "strict": False}]
        if self.api == "anthropic":
            return [{"name": f["name"], "description": f["description"], "input_schema": f["parameters"]}]
        if self.api == "gemini":
            return [{"functionDeclarations": [f]}]
        return [self._tool]

    # What each API is sent, and what (text, calls, complete) it answered.

    def _chat_body(self, images: list[str], text: str) -> dict:
        content: list = [
            {"type": "image_url", "image_url": {"url": f"data:image/jpeg;base64,{i}"}} for i in images
        ]
        body = {
            "model": self.model,
            "messages": [{"role": "user", "content": [*content, {"type": "text", "text": text}]}],
            self._max_tokens_name: self.max_tokens,
        }
        if self._temperature:
            body["temperature"] = 0
        return body

    @staticmethod
    def _read_chat(answer: dict) -> tuple[str, list, bool]:
        choice = answer["choices"][0]
        message = choice["message"]
        calls = [(c["function"]["name"], c["function"].get("arguments")) for c in message.get("tool_calls") or ()]
        return message.get("content") or "", calls, choice.get("finish_reason") != "length"

    def _responses_body(self, images: list[str], text: str) -> dict:
        content: list = [{"type": "input_image", "image_url": f"data:image/jpeg;base64,{i}"} for i in images]
        body = {
            "model": self.model,
            "input": [{"role": "user", "content": [*content, {"type": "input_text", "text": text}]}],
            "max_output_tokens": self.max_tokens,
            "store": False,
        }
        return body

    @staticmethod
    def _read_responses(answer: dict) -> tuple[str, list, bool]:
        text, calls = [], []
        for item in answer.get("output") or ():
            if item.get("type") == "message":
                text += [p.get("text") or p.get("refusal") or "" for p in item.get("content") or ()]
            elif item.get("type") == "function_call":
                calls.append((item["name"], item.get("arguments")))
        return "\n".join(text), calls, answer.get("status") in (None, "completed")

    def _anthropic_body(self, images: list[str], text: str) -> dict:
        content: list = [
            {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": i}} for i in images
        ]
        body = {
            "model": self.model,
            "messages": [{"role": "user", "content": [*content, {"type": "text", "text": text}]}],
            "max_tokens": self.max_tokens,
        }
        return body

    @staticmethod
    def _read_anthropic(answer: dict) -> tuple[str, list, bool]:
        parts = answer.get("content") or ()
        text = "\n".join(p["text"] for p in parts if p.get("type") == "text")
        calls = [(p["name"], p.get("input")) for p in parts if p.get("type") == "tool_use"]
        return text, calls, answer.get("stop_reason") not in ("max_tokens", "model_context_window_exceeded")

    def _gemini_body(self, images: list[str], text: str) -> dict:
        parts: list = [{"inlineData": {"mimeType": "image/jpeg", "data": i}} for i in images]
        config: dict = {"maxOutputTokens": self.max_tokens}
        return {"contents": [{"role": "user", "parts": [*parts, {"text": text}]}], "generationConfig": config}

    @staticmethod
    def _read_gemini(answer: dict) -> tuple[str, list, bool]:
        candidate = (answer.get("candidates") or [{}])[0]
        parts = [p for p in (candidate.get("content") or {}).get("parts") or () if not p.get("thought")]
        text = "".join(p.get("text", "") for p in parts)
        calls = [(p["functionCall"]["name"], p["functionCall"].get("args")) for p in parts if "functionCall" in p]
        # Also MALFORMED_FUNCTION_CALL and the like: what there is cannot be relied on.
        return text, calls, candidate.get("finishReason") in (None, "STOP")
