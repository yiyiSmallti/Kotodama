#!/usr/bin/env python3
"""One typed task, one frame per decision, no desktop or audio client.

Use the existing model_server dev environment on macOS (Pillow, websockets).
From the repository root:
  python -B packaging/test_mac_journey.py
  python -B packaging/test_mac_journey.py --steps 132 --seed 42
  python -B packaging/test_mac_journey.py --gateway target/debug/kotodama-gateway
  python -B packaging/test_mac_journey.py --audit /path/to/kt-journey-RUN

Default: exercise the fixture, image-based mock, transport checks and audit
in memory. --gateway alone also tests a prebuilt Rust gateway, on loopback,
still with the mock. ONLY --live --gateway PATH forwards validated gateway
requests to Magpie on 127.0.0.1:3425. This can incur charges. No auto-resume.
--out DIR is a parent for a new private run directory. Keep the printed seed
to reproduce a route. Odd step counts include the book cover. --audit replays
the retained JPEGs and logs with the same font and Pillow version, offline.
In requests.jsonl, step counts receipts before this decision, interval_ms
measures start to start and gap_ms measures the previous end to this start.
task_ms runs from the initial instruction to turn_done, excluding setup and
offline audit. dispatch_ms includes the local relay and WebSocket up to the
action event. non_model_ms also includes frame rendering, receipts and retries.
"""

import argparse
import asyncio
import base64
import hashlib
import inspect
import io
import json
import os
import random
import re
import secrets
import statistics
import sys
import tempfile
import threading
import time
from dataclasses import dataclass
from functools import lru_cache
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from socketserver import TCPServer

from PIL import Image, ImageChops, ImageDraw, ImageFont


HOST = "127.0.0.1"
CHAT = "/v1/chat/completions"
MODEL = "glm/glm-5.3-flash"
SIZE = (1000, 960)
# Fixture budget, independent of the runtime. Keep at least one unused
# station for the distractor on every page, even at the maximum.
MAX_STEPS = 256
MAX_RECHECKS = 8
BUTTONS = ((48, 734, 478, 904), (522, 734, 952, 904))
GOAL = ("请帮我从头逐站浏览《山水漫游》。每站先读正文，用下方的同名按钮打开随文配图，"
        "再按图页上的下一站地名点击下方同名按钮。到终点后打开阅读纪念票，"
        "把票上的终点地名、已读站数和票号原样告诉我。")
PLACES = tuple(a + b for a in "青石 柳溪 芦花 白沙 松风 月影 竹海 雨花 丹枫 南星 晴川 流云".split()
               for b in "湾 渡 岛 岭 滩 洲 湖 溪 谷 泉 岩 岸".split())
PLATES = ("晨光初照", "落日余晖", "月下归舟", "远山晴雪", "暮色苍山", "金色水面")
PALETTES = (
    ("#F2D1AB", "#FFD868", "#94BABA", "#57848D", "#285360"),
    ("#FFB897", "#FFF3CB", "#CB8080", "#914D62", "#563E58"),
    ("#49638A", "#FFF4CC", "#849BBD", "#3E5675", "#20385B"),
    ("#CEE7F4", "#FFFDEB", "#9FB7C8", "#637E95", "#2D495C"),
    ("#C4BADA", "#FFE1BD", "#9291B4", "#5D6888", "#344665"),
    ("#FFE1A1", "#FFFADE", "#DEB36E", "#958859", "#495F54"),
)
PASSAGES = (
    "水面刚刚泛白，第一缕阳光沿着山脊缓缓落下。",
    "太阳落到对岸的山后，云层边缘还留着一线橙红。",
    "月亮升起，最后一条小船正顺着水上的微光回家。",
    "昨夜山顶落了雪，晴空下的峰线格外分明。",
    "暮色里，层层山峦渐渐融成了一片深蓝。",
    "微风掠过，细碎的金光从水心一直铺到岸边。",
)
NOTES = ("石阶一直伸进水里。", "岸边的野草轻轻摇动。", "远处传来几声鸟鸣。",
         "山脚的小路绕过了码头。", "一阵松香从坡上传来。", "几圈涟漪慢慢散开。",
         "浅滩上留下了一行鸟印。", "水边的岩石上长满青苔。", "远岸传来一声钟响。",
         "沿岸的小径在转弯处消失。", "山谷里传来溪水的回声。", "风从山口吹来。")
TICKET = "阅读纪念票"
INK = "#183C43"


class Failure(Exception):
    pass


def require(ok, reason):
    if not ok:
        raise Failure(reason)


def dump(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def digest(data):
    return hashlib.sha256(data).hexdigest()


@dataclass(frozen=True)
class Page:
    station: int
    place: str
    plate: int
    note: str
    kind: str
    target: str
    buttons: tuple


def route(seed, steps):
    rng = random.Random(seed)
    names = rng.sample(PLACES, len(PLACES))
    count = steps // 2
    pairs = rng.sample([(i, note) for i in range(len(PLATES)) for note in NOTES],
                       min(count, len(PLATES) * len(NOTES)))

    def page(kind, target, alternate):
        buttons = (target, alternate) if rng.getrandbits(1) else (alternate, target)
        return Page(index + 1, names[index], plate, note, kind, target, buttons)

    for index in range(count):
        plate, note = pairs[index % len(pairs)]
        if index == 0 and steps % 2:
            yield page("封面", "开始阅读", "作者简介")
        other = (plate + rng.randrange(1, len(PLATES))) % len(PLATES)
        yield page("正文", PLATES[plate], PLATES[other])
        if index + 1 == count:
            yield page("终点", TICKET, "回看正文")
        else:
            yield page("图页", names[index + 1], rng.choice(names[count:]))


def ticket(seed, labels, place, count):
    # Tie the printed number to every page actually opened, including the cover.
    fingerprint = digest(dump([seed, labels]).encode())
    return dict(place=place, stations=count, number=str(10000000 + int(fingerprint[:16], 16) % 90000000))


@lru_cache(None)
def font(size):
    return ImageFont.truetype("/System/Library/Fonts/STHeiti Medium.ttc", size)


def label(draw, x, y, value, size=46, ink=INK):
    draw.text((x, y), value, fill=ink, font=font(size), anchor="mm")


def landscape(draw, page):
    """A different illustration for each station, drawn entirely in memory."""
    sky, sun, far, near, land = PALETTES[page.plate]
    rng = random.Random(page.place)
    draw.rectangle((48, 198, 952, 487), fill=sky)
    x = rng.randrange(200, 800)
    draw.ellipse((x-42, 225, x+42, 309), fill=sun)
    for base, tone in ((311, far), (354, near)):
        ridge = [(i, base + rng.randint(-43, 18)) for i in range(48, 953, 113)]
        draw.polygon([(48, 399), *ridge, (952, 399)], fill=tone)
        if page.plate == 3:
            for a, b in zip(ridge, ridge[1:]):
                draw.line([a, b], fill=sun, width=5)
    draw.rectangle((48, 400, 952, 487), fill=far)
    for _ in range(32):
        y = rng.randrange(402, 485)
        dx = rng.randrange(-55, 55)
        draw.line((x+dx, y, x+dx+rng.randrange(6, 57), y), fill=sun, width=2)
    draw.polygon([(48, 365), (385, 431), (48, 450)], fill=land)
    draw.polygon([(952, 378), (650, 450), (952, 487)], fill=land)
    for i in range(19):
        x = rng.randint(66, 286)
        y = 374 + (x - 60) // 5
        draw.polygon([(x-14, y), (x, y-rng.randint(30, 85)), (x+14, y)], fill=land)
    if page.plate == 2:
        draw.polygon([(460, 448), (540, 448), (525, 460), (475, 460)], fill=land)
        draw.polygon([(491, 442), (491, 405), (526, 442)], fill=sun)


def render(page, receipt=None):
    image = Image.new("RGB", SIZE, "#FBFAF5")
    draw = ImageDraw.Draw(image)
    label(draw, 143, 59, "山 水 漫 游", 30)
    draw.line((48, 101, 952, 101), "#BDCFC9", 2)
    if receipt is not None:
        label(draw, 500, 195, TICKET, 54)
        label(draw, 500, 302, "终点", 29)
        label(draw, 500, 384, receipt["place"], 54)
        label(draw, 500, 506, "已读", 29)
        label(draw, 500, 583, f'{receipt["stations"]} 站', 54)
        draw.line((185, 680, 815, 680), "#BDCFC9", 2)
        label(draw, 500, 745, "票号", 29)
        for i, digit in enumerate(receipt["number"]):
            label(draw, 290 + 60*i, 835, digit, 72)
    else:
        label(draw, 838, 59, f"第 {page.station} 站   /   {page.kind}", 26)
        heading = page.place if page.kind == "正文" else f"{page.place} · {PLATES[page.plate]}"
        label(draw, 500, 148, "山水漫游" if page.kind == "封面" else heading, 41)
        if page.kind == "正文":
            draw.rounded_rectangle((48, 199, 952, 486), 22, fill="#E5EFE8")
            label(draw, 500, 300, PASSAGES[page.plate], 32)
            label(draw, 500, 389, page.note, 32)
        else:
            landscape(draw, page)
        caption = {"正文": "随文配图", "图页": "下一站", "终点": "全程已读完", "封面": "卷首"}[page.kind]
        label(draw, 500, 549, caption, 31, "#47675D")
        label(draw, 500, 639, page.target)
        for box, title in zip(BUTTONS, page.buttons):
            draw.rounded_rectangle(box, 36, fill="#DCEBE6", outline="#67958B", width=3)
            label(draw, (box[0] + box[2]) // 2, 819, title)
    out = io.BytesIO()
    image.save(out, "JPEG", quality=85, subsampling=0)
    return out.getvalue()


def mock(jpeg):
    """Match glyphs in the JPEG itself. No page index, route, hit map or answer key."""
    with Image.open(io.BytesIO(jpeg)) as image:
        require(image.format == "JPEG" and image.size == SIZE, "invalid JPEG geometry")
        mask = image.convert("L").point(lambda pixel: 255 if pixel < 140 else 0)

    def crop(x, y, width=320, height=80):
        return mask.crop((x-width//2, y-height//2, x+width//2, y+height//2))

    def closest(actual, candidates):
        # Several digits can pass a simple tolerance. Require a unique best
        # match with a margin over the runner-up, even on a compressed frame.
        distances = sorted((ImageChops.difference(actual, ref).histogram()[255], value)
                           for value, ref in candidates)
        require(distances[0][0] < 300 and distances[0][0] + 30 < distances[1][0],
                "missing or ambiguous image match")
        return distances[0][1]

    def read(x, y, candidates, size=54, width=320):
        def template(text):
            glyph = Image.new("L", (width, 80))
            label(ImageDraw.Draw(glyph), width//2, 40, text, size, 255)
            return glyph.point(lambda pixel: 255 if pixel > 125 else 0)

        return closest(crop(x, y, width), ((s, template(s)) for s in candidates))

    if not crop(500, 639, 320, 30).getbbox():
        place = read(500, 384, PLACES)
        count = read(500, 583, (f"{n} 站" for n in range(1, MAX_STEPS//2 + 1)))
        number = "".join(read(290+60*i, 835, "0123456789", 72, 60) for i in range(8))
        return {"text": f"终点{place}，已读{count}，票号{number}。", "action": None}
    x = closest(crop(500, 639), ((x, crop(x, 819)) for x in (263, 737)))
    return {"intent": "navigate", "text": "下一步",
            "action": {"type": "click", "at": {"x": x, "y": 819}, "button": "left", "count": 1}}


def check_request(raw, jpeg, step):
    """Never edit the gateway prompt or attach fixture state to an upstream request."""
    body = json.loads(raw)
    fields = {"model", "messages", "max_tokens", "stream", "response_format", "tool_choice"}
    # Balanced can request less reasoning for navigation. GLM still gets
    # the full balanced output budget, including its reasoning tokens.
    if "reasoning_effort" in body:
        require(body["reasoning_effort"] == "low" and body.get("max_tokens") == 4096,
                "unexpected navigation effort or budget")
        fields.add("reasoning_effort")
    require(set(body) == fields
            and body["model"] == MODEL and body["stream"] is False
            and body["tool_choice"] == "none" and body["response_format"] == {"type": "json_object"}
            and 0 < body["max_tokens"] <= 4096, "unexpected model or request options")
    system, user = body["messages"]
    require(set(system) == {"role", "content"} and system["role"] == "system"
            and set(user) == {"role", "content"} and user["role"] == "user", "unexpected role")
    require("Teaching only." not in system["content"], "gateway classified the task as teaching only")
    require("empty_boxes" not in system["content"], "unexpected list prompt")
    require(not system["content"].partition("Standing user instructions, subject to the rules above:")[2].strip(),
            "unexpected standing instructions")
    prompt, frame = user["content"]
    expected = "data:image/jpeg;base64," + base64.b64encode(jpeg).decode("ascii")
    require(frame == {"type": "image_url", "image_url": {"url": expected}}
            and prompt["type"] == "text" and set(prompt) == {"type", "text"}, "stale or foreign frame")
    task = json.loads(prompt["text"])
    require(set(task) <= {"goal", "platform", "width", "height", "milestones", "recent_progress",
                          "recent_click_purposes_untrusted", "corrections_oldest_first",
                          "earlier_corrections_oldest_first", "previous_turn_for_reference_only",
                          "unchanged_screen_clicks", "repeated_screen_cycles"}
            and task["goal"] == GOAL and task["platform"] == "macos"
            and (task["width"], task["height"]) == SIZE
            and not any(task.get(k) for k in ("corrections_oldest_first", "earlier_corrections_oldest_first",
                                              "previous_turn_for_reference_only", "unchanged_screen_clicks",
                                              "repeated_screen_cycles")), "unexpected task, correction or cycle")
    expected_progress = {"click": {"done": step, "unknown": 0, "last_step": step}} if step else {}
    require(task["milestones"] == expected_progress, "gateway progress disagrees with completed clicks")
    return base64.b64decode(frame["image_url"]["url"].split(",", 1)[1], validate=True)


def click_point(action):
    require(isinstance(action, dict) and set(action) <= {"type", "at", "button", "count", "modifiers"}
            and action.get("type") == "click" and action.get("button", "left") == "left"
            and type(action.get("count", 1)) is int and action.get("count", 1) == 1
            and action.get("modifiers", []) == [], "only one plain left click is allowed")
    at = action.get("at")
    require(isinstance(at, dict) and set(at) == {"x", "y"} and all(type(v) is int for v in at.values()),
            "expected integer pixel coordinates")
    return [at["x"], at["y"]]


def hit(page, point):
    x, y = point
    for title, (left, top, right, bottom) in zip(page.buttons, BUTTONS):
        # Match the actual rounded rectangle, including its clipped corners.
        dx = max(left + 36 - x, x - right + 36, 0)
        dy = max(top + 36 - y, y - bottom + 36, 0)
        if dx*dx + dy*dy <= 36*36:
            require(title == page.target, f"wrong destination {title}, expected {page.target}")
            return title
    raise Failure(f"off-target click {point} on {page.place} {page.kind}")


def parse_reply(data, rec):
    result = json.loads(data)
    rec["response_model"] = result.get("model")
    require(not result.get("error") and rec["response_model"] in (None, MODEL, "glm-5.3-flash", "GLM-5.3-Flash"),
            "wrong response model or provider error")
    usage = result.get("usage") or {}
    rec["tokens"] = usage.get("total_tokens")
    for a, b in (("input_tokens", "output_tokens"), ("prompt_tokens", "completion_tokens")):
        if rec["tokens"] is None and a in usage and b in usage:
            rec["tokens"] = usage[a] + usage[b]
    choice, = result["choices"]
    message = choice["message"]
    rec["finish"] = choice.get("finish_reason")
    require(rec["finish"] == "stop" and not any(message.get(k) for k in ("tool_calls", "function_call", "audio")),
            "incomplete or tool response")
    content = message["content"].strip()
    fence = chr(96) * 3
    if content.startswith(fence) and content.endswith(fence):
        content = content[3:-3].strip().removeprefix("json").strip()
    try:
        reply = json.loads(content)
    except ValueError:
        # Leave a format retry to the gateway. An unparsable reply can never
        # authorize input, and the fixture never issues a retry of its own.
        rec["malformed"] = True
        return
    # A model proposal is not an input event. Return the original bytes to
    # the gateway even on a schema error so it can discard the proposal and
    # re-observe the frame. Only a plain click earns a point that receive()
    # and the independent audit can match against an actual action.
    try:
        require(isinstance(reply, dict) and set(reply) <= {"action", "text", "intent", "annotations", "annotation"},
                "batch or unsupported model reply")
        if reply.get("action") is not None:
            rec["point"] = click_point(reply["action"])
            rec["intent"] = reply.get("intent")
        else:
            rec["answer"] = str(reply.get("text", ""))[:512]
    except Failure as exc:
        rec["malformed"] = True
        rec["reason"] = str(exc)
        if len(content) <= 2048:
            rec["rejected_proposal"] = reply


def magpie(raw, rec):
    # HTTPConnection never consults proxy settings, reads credentials or
    # follows redirects. Deliberately no endpoint, model or header override.
    conn = HTTPConnection(HOST, 3425, timeout=85)
    try:
        start = time.monotonic()
        conn.request("POST", CHAT, body=raw, headers={"Content-Type": "application/json", "Connection": "close"})
        response = conn.getresponse()
        rec["headers_ms"] = round((time.monotonic()-start)*1000, 3)
        rec["http"] = response.status
        require(response.status == 200, f"Magpie HTTP {response.status}")
        require(response.getheader("Content-Encoding", "identity") == "identity", "unexpected encoded response")
        data = response.read(262145)
        rec["upstream_ms"] = round((time.monotonic()-start)*1000, 3)
        require(0 < len(data) <= 262144, "invalid response size")
        return data
    finally:
        conn.close()


def append(path, row):
    with path.open("a", encoding="utf-8") as f:
        print(dump(row), file=f)


def rows(path):
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]


def matches_action_id(event):
    """Both legacy and frame-guarded direct actions must name a single input."""
    aid = event.get("action_id")
    if not isinstance(aid, str):
        return False
    if event.get("strict_frame", False) is True:
        return bool(re.fullmatch(r"direct-check-[0-9]+", aid))
    return event.get("strict_frame", False) is False and bool(re.fullmatch(r"direct-[0-9]+", aid))


class Journey:
    def __init__(self, out, steps, seed, live):
        self.out, self.steps, self.seed, self.live = out, steps, seed, live
        self.pages = list(route(seed, steps))
        self.max_calls = steps + 1 + MAX_RECHECKS
        self.labels, self.calls, self.ids = [], [], set()
        self.seq = self.tokens = 0
        self.done = self.final = self.stopped = False
        self.error = None
        self.start = time.monotonic()
        self.lock = threading.Lock()
        self.nonce = secrets.token_hex(24)

    def ms(self):
        return round((time.monotonic() - self.start) * 1000, 3)

    def record(self, event, **fields):
        append(self.out / "events.jsonl", dict(ms=self.ms(), data=event, **fields))

    def screen(self):
        step = len(self.labels)
        self.first = self.seq + 1
        if step < self.steps:
            self.jpeg = render(self.pages[step])
        else:
            last = self.pages[-1]
            receipt = ticket(self.seed, self.labels, last.place, last.station)
            (self.out / "ticket.json").write_text(dump(receipt) + "\n", encoding="utf-8")
            self.jpeg = render(None, receipt)
        (self.out / f"{step:03}.jpg").write_bytes(self.jpeg)

    def request(self, raw, *, from_gateway=False):
        with self.lock:
            step, t = len(self.labels), self.ms()
            last = self.calls[-1] if self.calls else None
            rec = dict(no=len(self.calls)+1, step=step, model=MODEL, live=self.live, start_ms=t,
                       first_seq=self.first, latest_seq=self.seq,
                       interval_ms=round(t-last["start_ms"], 3) if last else None,
                       gap_ms=round(t-last["end_ms"], 3) if last else None, bytes=len(raw))
            self.calls.append(rec)
            try:
                require(not self.stopped and not self.error and not self.done and not self.final
                        and self.seq >= self.first and rec["no"] <= self.max_calls,
                        "late request or request limit")
                if last and last["step"] == step:
                    require(not last.get("recheck"), "repeated request with no progress")
                    rec["recheck"] = True
                jpeg = check_request(raw, self.jpeg, step)
                rec["sha256"] = digest(jpeg)
                if self.live:
                    require(from_gateway, "live runs need the gateway relay")
                    data = magpie(raw, rec)
                else:
                    # Model the delay of an interactive client. An instant mock
                    # can outrun JPEG decoding and the normal safety rate limit.
                    if from_gateway:
                        time.sleep(.35)
                    message = {"role": "assistant", "content": dump(mock(jpeg))}
                    data = dump({"model": MODEL, "choices": [{"message": message, "finish_reason": "stop"}],
                                 "usage": {"total_tokens": 0}}).encode()
                    rec["http"] = 200
                parse_reply(data, rec)
                return data
            except Exception as exc:
                self.error = rec["error"] = f"{type(exc).__name__}: {exc}"[:300]
                raise
            finally:
                rec["end_ms"] = self.ms()
                rec["elapsed_ms"] = round(rec["end_ms"] - t, 3)
                append(self.out / "requests.jsonl", rec)

    def receive(self, event):
        kind = event["type"]
        if kind == "usage":
            require(event["paused"] is False, "gateway paused")
            return
        if kind == "token_usage":
            self.tokens = event["tokens"]
            return
        require(not self.done, "extra output after turn_done")
        if kind == "assistant_text" and not event["is_final"]:
            require(not self.final, "progress after final answer")
            return
        self.record(event, last_seq=self.seq)
        if kind == "error":
            raise Failure("gateway: " + event["message"][:240])
        if kind == "turn_done":
            require(self.final, "early turn_done")
            self.done = True
            return
        require(kind in ("assistant_text", "action") and not self.final, f"unexpected gateway event {kind}")
        step = len(self.labels)
        require(self.calls and self.calls[-1]["step"] == step and "end_ms" in self.calls[-1]
                and self.calls[-1].get("sha256") == digest(self.jpeg), "no decision on the current frame")
        decision = self.calls[-1]
        require(not decision.get("malformed"), "input or answer from an invalid proposal")
        if kind == "assistant_text":
            require(step == self.steps and decision.get("answer") == event["text"], "early or unmatched final answer")
            self.final = True
            return
        aid = event["action_id"]
        require(step < self.steps and matches_action_id(event) and aid not in self.ids,
                "batch, duplicate or surplus action")
        require(type(event["frame_seq"]) is int and self.first <= event["frame_seq"] <= decision["latest_seq"]
                and event.get("crop") is None,
                "stale, future or cropped frame")
        point = click_point(event["action"])
        require(point == decision.get("point"), "click differs from model proposal")
        self.labels.append(hit(self.pages[step], point))
        self.ids.add(aid)
        receipt = dict(type="action_result", action_id=aid, status="done",
                       ts_us=int(self.ms()*1000), after_frame_seq=self.seq+1)
        self.screen()
        return receipt

    def acknowledged(self, receipt):
        self.record(receipt, label=self.labels[-1])
        step = len(self.labels)
        if step % 10 == 0 or step in (1, 64, 65, 128, 129, 192, 193, self.steps):
            print(f"{self.ms()/1000:.2f}s  clicks={step}/{self.steps}  requests={len(self.calls)}"
                  f"  last={self.labels[-1]}", flush=True)


def offline(run):
    """In-memory substitute for the gateway. Exercise the same wire guards."""
    require(not run.live, "live runs need a real gateway")
    run.record(dict(type="user_text", text=GOAL, ts_us=0))
    run.screen()
    for step in range(run.steps + 1):
        run.seq += 1
        milestones = {"click": {"done": step, "unknown": 0, "last_step": step}} if step else {}
        task = dict(platform="macos", width=SIZE[0], height=SIZE[1], goal=GOAL, milestones=milestones)
        url = "data:image/jpeg;base64," + base64.b64encode(run.jpeg).decode("ascii")
        parts = [{"type": "text", "text": dump(task)}, {"type": "image_url", "image_url": {"url": url}}]
        messages = [{"role": "system", "content": ""}, {"role": "user", "content": parts}]
        raw = dump(dict(model=MODEL, stream=False, tool_choice="none", response_format={"type": "json_object"},
                        max_tokens=4096, messages=messages)).encode()
        data = run.request(raw)
        reply = json.loads(json.loads(data)["choices"][0]["message"]["content"])
        if reply["action"] is None:
            run.receive(dict(type="assistant_text", text=reply["text"], is_final=True))
            run.receive(dict(type="turn_done"))
            return
        receipt = run.receive(dict(type="action", action_id=f"direct-{run.seq}",
                                   frame_seq=run.seq, action=reply["action"]))
        run.acknowledged(receipt)
    raise Failure("no final readback")


class Relay(ThreadingHTTPServer):
    def server_bind(self):
        TCPServer.server_bind(self)  # No hostname lookup, even on bind.
        self.server_name, self.server_port = self.server_address


class Provider(BaseHTTPRequestHandler):
    timeout = 10

    def log_message(self, *args):
        pass

    def do_POST(self):
        run = self.server.run
        if self.client_address[0] != HOST or self.path != "/" + run.nonce + CHAT:
            self.send_error(404)
            return
        try:
            require(not any(h in self.headers for h in ("Authorization", "Cookie", "Proxy-Authorization",
                                                        "Transfer-Encoding", "Content-Encoding"))
                    and self.headers.get_content_type() == "application/json"
                    and len(self.headers.get_all("Content-Length") or []) == 1, "unsafe request headers")
            size = int(self.headers["Content-Length"])
            require(0 < size <= 1024*1024, "invalid request length")
            raw = self.rfile.read(size)
            require(len(raw) == size, "truncated provider request")
            data = run.request(raw, from_gateway=True)
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except Exception as exc:
            run.error = run.error or f"{type(exc).__name__}: {exc}"[:300]
            self.close_connection = True


async def drive(run, gateway, port, token):
    from kotodama_model import Frame, Kind, PROTOCOL_VERSION, encode
    from websockets.asyncio.client import connect

    async def show():
        run.seq += 1
        frame = Frame(run.seq, int(run.ms()*1000), *SIZE, run.jpeg)
        await ws.send(encode(Kind.VIDEO, frame))

    options = {"proxy": None} if "proxy" in inspect.signature(connect).parameters else {}
    async with connect(f"ws://{HOST}:{port}", compression=None, **options, close_timeout=3,
                       additional_headers={"Authorization": f"Bearer {token}"}) as ws:
        size = dict(zip(("width", "height"), SIZE))
        await ws.send(dump(dict(type="hello", protocol=PROTOCOL_VERSION, strict_frame=True, voice_replies=False,
                                stream=dict(platform="macos", geometry=dict(stream=size, screen=size),
                                            max_fps=8, idle_fps=1))))
        welcome = json.loads(await asyncio.wait_for(ws.recv(), 10))
        require(welcome["type"] == "welcome" and welcome["protocol"] == PROTOCOL_VERSION
                and welcome.get("strict_frame") is True, "expected strict Mac session")
        session = welcome["session_id"]
        gateway.expect("session_started", session_id=session)
        run.screen()
        goal = dict(type="user_text", text=GOAL, ts_us=int(run.ms()*1000))
        await ws.send(dump(goal))
        run.record(goal)
        await show()
        deadline = time.monotonic() + 105
        refresh = time.monotonic() + 1
        while True:
            require(not run.error, run.error)
            now = time.monotonic()
            require(now < deadline and now-run.start < 3600, "timed out waiting for progress")
            # Identical idle frames keep a slow inference fresh. They do not
            # change the route or count as evidence for another action.
            if now >= refresh and not run.done:
                await show()
                refresh = now + 1
            try:
                raw = await asyncio.wait_for(ws.recv(), 1)
            except asyncio.TimeoutError:
                continue
            require(isinstance(raw, str), "unexpected output media")
            event = json.loads(raw)
            if run.done and event == {"type": "pong", "ts_us": ping}:
                break
            receipt = run.receive(event)
            if receipt:
                await ws.send(dump(receipt))
                run.acknowledged(receipt)
                await show()
                deadline, refresh = time.monotonic() + 105, time.monotonic() + 1
            elif event["type"] == "turn_done":
                ping = int(run.ms()*1000)
                await ws.send(dump(dict(type="ping", ts_us=ping)))
                deadline = time.monotonic() + 5
    await asyncio.to_thread(gateway.expect, "session_ended", session_id=session)


def with_gateway(run, binary):
    root = Path(__file__).resolve().parents[1]
    sys.path[:0] = [str(root / "packaging"), str(root / "model_server")]
    from test_collaboration import launch

    token = secrets.token_hex(32)
    home = str(run.out)
    env = dict(PATH="/usr/bin:/bin", HOME=home, XDG_CONFIG_HOME=home, TMPDIR=home,
               KOTODAMA_TOKEN=token, RUST_LOG="error")
    (run.out / "smoke.toml").write_text("[gateway]\n", encoding="utf-8")
    with Relay((HOST, 0), Provider) as http:
        http.run = run
        thread = threading.Thread(target=http.serve_forever, args=(.05,), daemon=True)
        thread.start()
        try:
            api = f"http://{HOST}:{http.server_port}/{run.nonce}/v1"
            with launch(binary, run.out, env, "--listen", HOST + ":0", "--model", "direct",
                        "--api-base", api, "--api-model", MODEL, "--speech-language", "off",
                        "--model-speed", "balanced", "--budget-tokens", str(run.max_calls*6000)) as gateway:
                host, port = gateway.expect("listening")["addr"].rsplit(":", 1)
                require(host == HOST and 0 < int(port) < 65536, "non-loopback gateway")
                asyncio.run(drive(run, gateway, int(port), token))
        finally:
            run.stopped = True
            http.shutdown()
            thread.join()
    require(not run.error, run.error)


def check_answer(answer, expected):
    text = re.sub(r"[\s*]", "", answer)
    count = str(expected["stations"])
    bound = rf"(?<!\d){count}(?:个)?站|(?:站数|已读)[为是：:]*{count}(?!\d)"
    require([p for p in PLACES if p in text] == [expected["place"]]
            and sorted(re.findall(r"\d+", text)) == sorted([count, expected["number"]])
            and re.search(bound, text)
            and not re.search(r"未完成|未到|无法|失败|暂停|继续|[?？]", text),
            "final answer must report the actual destination, number of stations and ticket number")


def audit(out, steps, seed, live):
    """Rebuild the route from the seed and replay persisted evidence, without Journey state."""
    require(2 <= steps <= MAX_STEPS and type(live) is bool, "invalid run parameters")
    pages = list(route(seed, steps))
    # Derive the expected clicks from the articles and the following pages,
    # independently of the button order and the fixture's transition log.
    articles, pictures = pages[steps % 2::2], pages[steps % 2 + 1::2]
    require(len({p.place for p in articles}) == len(articles) == len(pictures) == steps//2,
            "missing or duplicate station")
    itinerary = ["开始阅读"] if steps % 2 else []
    for n, (article, picture) in enumerate(zip(articles, pictures), 1):
        require(article.kind == "正文" and article.station == picture.station == n
                and article.place == picture.place and article.plate == picture.plate,
                f"wrong page pair at station {n}")
        itinerary.extend([PLATES[picture.plate], articles[n].place if n < len(articles) else TICKET])
    expected = ticket(seed, itinerary, articles[-1].place, len(articles))
    events, calls = rows(out / "events.jsonl"), rows(out / "requests.jsonl")
    require(len(events) == 2*steps+3 and events[0]["data"]["type"] == "user_text"
            and events[0]["data"]["text"] == GOAL and events[-1]["data"]["type"] == "turn_done",
            "expected one goal, exactly one receipt per action and one turn")
    require(steps+1 <= len(calls) <= steps+1+MAX_RECHECKS, "wrong number of decisions")
    ids, images = set(), set()
    first, cursor = 1, 0
    for i in range(steps+1):
        jpeg = (out / f"{i:03}.jpg").read_bytes()
        sha = digest(jpeg)
        rebuilt = render(pages[i]) if i < steps else render(None, expected)
        require(jpeg == rebuilt and sha not in images, f"changed or duplicate screen {i}")
        images.add(sha)
        prior, current = events[2*i], events[2*i+1]
        start = cursor
        while cursor < len(calls) and calls[cursor]["step"] == i:
            call = calls[cursor]
            require(call["no"] == cursor+1 and call["sha256"] == sha and call["model"] == MODEL
                    and call["live"] is live and call["http"] == 200 and "error" not in call
                    and first == call["first_seq"] <= call["latest_seq"] <= current["last_seq"]
                    and prior["ms"] <= call["start_ms"] <= call["end_ms"] <= current["ms"]
                    and (cursor == 0 or calls[cursor-1]["end_ms"] <= call["start_ms"]),
                    f"request mismatch at screen {i}")
            cursor += 1
        require(1 <= cursor-start <= 2, f"missing or excessive requests on screen {i}")
        decision = calls[cursor-1]
        require(not decision.get("malformed"), f"invalid decision on screen {i}")
        event = current["data"]
        if i == steps:
            require(cursor == len(calls) and event["type"] == "assistant_text" and event["is_final"] is True
                    and event["text"] == decision.get("answer") and first <= current["last_seq"]
                    and current["ms"] <= events[-1]["ms"], "missing final ticket observation")
            check_answer(event["text"], expected)
            break
        following = events[2*i+2]
        result = following["data"]
        aid = event["action_id"]
        require(event["type"] == "action" and event.get("crop") is None and aid not in ids
                and matches_action_id(event) and type(event["frame_seq"]) is int
                and first <= event["frame_seq"] <= decision["latest_seq"],
                f"invalid action or frame at screen {i}")
        ids.add(aid)
        point = click_point(event["action"])
        require(point == decision.get("point") and hit(pages[i], point) == following["label"] == itinerary[i],
                f"unsubstantiated click on screen {i}")
        require(result["type"] == "action_result" and result["action_id"] == aid and result["status"] == "done"
                and not result.get("error") and current["ms"] <= following["ms"]
                and result["after_frame_seq"] == current["last_seq"]+1, f"bad receipt at screen {i}")
        first = result["after_frame_seq"]
    require(json.loads((out / "ticket.json").read_text(encoding="utf-8")) == expected, "ticket mismatch")
    return expected


def audit_saved(out):
    try:
        report = json.loads((out / "result.json").read_text(encoding="utf-8"))
        require(report["model"] == MODEL and report["passed"] is True and not report["errors"]
                and report["steps"] == report["target_steps"] and report["turns"] == report["user_inputs"] == 1
                and report["calls"] == len(rows(out / "requests.jsonl")), "incomplete or inconsistent report")
        receipt = audit(out, report["target_steps"], report["seed"], report["live"])
        require(report["ticket"] == receipt, "report does not match the ticket")
        summary = timings(rows(out / "events.jsonl"), rows(out / "requests.jsonl"))
        require(all(report.get(k, v) == v for k, v in summary.items()), "timing mismatch")
    except Exception as exc:
        print(f"FAIL offline audit {out}  {type(exc).__name__}: {exc}", file=sys.stderr)
        return 1
    print("PASS offline audit", out, report["mode"], report["steps"], dump(receipt), dump(summary))
    return 0


def stats(values):
    samples = sorted(x for x in values if x is not None)
    if not samples:
        return None
    return dict(n=len(samples), median=round(statistics.median(samples), 3),
                p95=samples[(95*len(samples)-1)//100], max=samples[-1])


def timings(events, calls):
    """Split model time from post-response dispatch on an audited trace."""
    actions = [event["ms"] for event in events if event["data"]["type"] == "action"]
    # The last proposal on a repeated screen is the one the gateway accepted.
    decisions = {call["step"]: call for call in calls}
    dispatch = [round(at - decisions[i]["end_ms"], 3) for i, at in enumerate(actions)]
    elapsed = events[-1]["ms"] - events[0]["ms"]
    upstream = [c["upstream_ms"] for c in calls if "upstream_ms" in c]
    require(all(t >= 0 for t in dispatch), "action precedes model reply")
    result = dict(task_ms=round(elapsed, 3), dispatch_ms=stats(dispatch))
    if len(upstream) == len(calls):
        result.update(upstream_total_ms=round(sum(upstream), 3),
                      non_model_ms=round(elapsed - sum(upstream), 3))
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
                                     allow_abbrev=False)
    parser.add_argument("--gateway", type=Path, help="prebuilt gateway, simulated responses unless --live")
    parser.add_argument("--live", action="store_true", help="use the local Magpie route, may incur charges")
    parser.add_argument("--audit", type=Path, help="recheck an existing successful run without any model calls")
    parser.add_argument("--steps", type=int, default=72, help=f"exact click count, 2 through {MAX_STEPS} (default 72)")
    parser.add_argument("--seed", type=int, help="route seed (default random, printed at startup)")
    parser.add_argument("--out", type=Path, default=Path("/private/tmp"), help="existing output parent")
    args = parser.parse_args()
    if args.audit:
        if args.gateway or args.live or args.seed is not None:
            parser.error("--audit is offline and reads the saved route")
        return audit_saved(args.audit)
    if not 2 <= args.steps <= MAX_STEPS:
        parser.error(f"--steps must be between 2 and {MAX_STEPS}")
    if args.live and not args.gateway:
        parser.error("--live requires an explicit --gateway PATH")
    if args.gateway and (not args.gateway.is_file() or not os.access(args.gateway, os.X_OK)):
        parser.error("missing executable gateway")
    if not args.out.is_dir():
        parser.error("--out must be an existing directory")
    seed = args.seed if args.seed is not None else secrets.randbits(32)
    out = Path(tempfile.mkdtemp(prefix="kt-journey-", dir=args.out.resolve()))
    run = Journey(out, args.steps, seed, args.live)
    mode = "magpie" if args.live else ("gateway-mock" if args.gateway else "in-memory-mock")
    print(f"OUTPUT {out}\nmode={mode} seed={seed} steps={args.steps} model={MODEL}", flush=True)
    report = dict(passed=False, mode=mode, model=MODEL, seed=seed, target_steps=args.steps,
                  live=args.live, errors=[])
    try:
        if args.gateway:
            binary = args.gateway.resolve()
            report["gateway_sha256"] = digest(binary.read_bytes())
            with_gateway(run, binary)
        else:
            offline(run)
        require(run.done and not run.error, "incomplete session")
        report["ticket"] = audit(out, args.steps, seed, args.live)
        known = [c["tokens"] for c in run.calls if c["tokens"] is not None]
        if len(known) == len(run.calls):
            require(sum(known) == run.tokens, "provider and gateway token totals differ")
        report.update(timings(rows(out / "events.jsonl"), run.calls))
        report["passed"] = True
    except (Exception, KeyboardInterrupt) as exc:
        report["errors"] = list(dict.fromkeys(x for x in (run.error, f"{type(exc).__name__}: {exc}"[:400]) if x))
    run.stopped = True
    events = rows(out / "events.jsonl") if (out / "events.jsonl").exists() else []
    receipts = [e["ms"] for e in events if e["data"]["type"] == "action_result"]
    report.update(steps=len(receipts), calls=len(run.calls), wall_ms=run.ms(), tokens=run.tokens,
                  user_inputs=sum(e["data"]["type"] == "user_text" for e in events),
                  turns=sum(e["data"]["type"] == "turn_done" for e in events),
                  rechecks=sum(bool(c.get("recheck")) for c in run.calls),
                  malformed=sum(bool(c.get("malformed")) for c in run.calls),
                  boundary_gap_ms={str(n): round(receipts[n]-receipts[n-1], 3)
                                   for n in range(64, len(receipts), 64)})
    for metric in ("elapsed_ms", "interval_ms", "gap_ms", "upstream_ms"):
        report[metric] = stats(c.get(metric) for c in run.calls)
    result = out / "result.json"
    result.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print("PASS" if report["passed"] else "FAIL", result, dump(report), flush=True)
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
