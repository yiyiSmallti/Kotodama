import asyncio
import json
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

import pytest

from kotodama_model import Frame, guide
from kotodama_model.guide import Guide, _cut, _parts, text_model

FRAME = Frame(7, 0, 1280, 720, b"jpeg")


@pytest.fixture(autouse=True)
def no_pause(monkeypatch):
    monkeypatch.setattr("kotodama_model.guide.URGENT_S", 0)


class Big:
    """A large model that answers when it is told to."""

    def __init__(self):
        self.asked, self.waiting, self.cancelled = [], [], 0

    async def __call__(self, images, prompt):
        self.asked.append((images, prompt))
        answer = asyncio.get_running_loop().create_future()
        self.waiting.append(answer)
        try:
            return await answer
        except asyncio.CancelledError:
            self.cancelled += 1
            raise

    async def say(self, text):
        answer = self.waiting.pop()
        answer.set_exception(text) if isinstance(text, Exception) else answer.set_result(text)
        await settle()


async def settle():
    for _ in range(8):
        await asyncio.sleep(0)


@pytest.fixture
def clock(monkeypatch):
    class Clock:
        now = 1000.0

    monkeypatch.setattr(guide.time, "monotonic", lambda: Clock.now)
    return Clock


def test_the_fast_loop_never_waits():
    async def go():
        big = Big()
        g = Guide(big, every_s=0)
        g.begin("win")
        history = [f"click({i}, {i}): done " + "x" * 300 for i in range(500)]
        frame = Frame(1, 0, 1920, 1080, b"x" * 500_000)
        slowest, started = 0.0, 0
        for _ in range(300):
            t = time.perf_counter()
            started += g.poke(frame, history, urgent=True)
            assert g.advice() == ""
            slowest = max(slowest, time.perf_counter() - t)
            await asyncio.sleep(0)
        assert started == 1 and len(big.asked) == 1 and len(big.waiting) == 1  # it hangs all the while
        g.end()
        return slowest

    # A wait would show every time, a hiccup of a busy machine does not.
    assert min(asyncio.run(go()) for _ in range(3)) < 0.002


def test_advice_with_its_age(clock):
    async def go():
        big = Big()
        g = Guide(big)
        assert not g.poke(FRAME, [])  # no task yet
        g.begin("Open the door {now}")
        history = ["click(3, 4): done"]
        assert g.poke(FRAME, history)
        history.append("later")
        await settle()
        [(images, prompt)] = big.asked
        assert images == [b"jpeg"] and "Open the door {now}" in prompt and "- click(3, 4): done" in prompt
        assert "later" not in prompt
        clock.now += 6
        await big.say("<think>hm</think>Wait for the\nstreet door.")
        late = g.advice(history)
        assert late.endswith("you did: later.")
        assert g.advice().startswith("SUPERVISOR CORRECTION") and "unless already completed" in g.advice()
        assert "from the screen 6 s ago;" in g.advice() and g.advice().endswith("\nWait for the street door.")
        assert "no permission" in g.advice() and "unseen by the supervisor" not in g.advice(history[:1])
        clock.now += 24.5
        assert g.advice() == ""

        assert g.poke(FRAME, [])
        await settle()
        await big.say("go on " * 300)
        assert 900 < len(g.advice()) <= 1050
        # Nothing to say any more: the old advice goes as well.
        assert g.poke(FRAME, [], urgent=True)
        await settle()
        assert g.advice()
        await big.say("OK.")
        assert g.advice() == ""

    asyncio.run(go())


def test_how_often_it_asks(clock):
    async def go():
        big = Big()
        g = Guide(big, every_s=10)
        g.begin("a")
        assert g.poke(FRAME, [])
        await settle()
        clock.now += 20
        assert not g.poke(FRAME, [])  # one is under way
        assert not g.poke(FRAME, ["stuck"], urgent=True)
        await big.say("x")
        assert len(big.asked) == 2 and "- stuck" in big.asked[1][1]  # not forgotten
        await big.say("x")
        clock.now += 9
        assert not g.poke(FRAME, [])
        assert g.poke(FRAME, [], urgent=True)
        g.begin("b")
        assert g.poke(FRAME, [])  # a new task does not wait for the old one's turn
        g.end()

    asyncio.run(go())


def test_something_urgent_too_soon_is_not_forgotten(clock, monkeypatch):
    monkeypatch.setattr("kotodama_model.guide.URGENT_S", 1.5)

    async def go():
        big = Big()
        g = Guide(big)
        g.begin("a")
        g.poke(FRAME, [])
        await settle()
        await big.say("x")
        clock.now += 1
        assert not g.poke(FRAME, [], urgent=True)
        clock.now += 1
        assert g.poke(FRAME, [])
        await settle()
        await big.say("x")
        clock.now += 2
        assert not g.poke(FRAME, [])
        clock.now += 3
        assert g.poke(FRAME, [])
        g.end()

    asyncio.run(go())


def test_leaves_a_failing_model_alone(clock):
    async def go():
        big = Big()
        g = Guide(big, every_s=2)
        g.begin("a")
        for _ in range(3):
            assert g.poke(FRAME, [], urgent=True)
            await settle()
            await big.say(RuntimeError("down"))
            assert g.advice() == ""
        clock.now += 59
        assert not g.poke(FRAME, [], urgent=True)
        g.begin("b")
        assert not g.poke(FRAME, [])
        clock.now += 2
        assert g.poke(FRAME, [])
        await settle()
        await big.say("Turn left.")
        assert "Turn left." in g.advice()
        assert g.poke(FRAME, [], urgent=True)
        await settle()
        await big.say(RuntimeError("once"))
        assert g.poke(FRAME, [], urgent=True)  # counted from the start again
        g.end()

    asyncio.run(go())


@pytest.mark.parametrize("stop", [lambda g: g.end(), lambda g: g.begin("other")])
def test_end_and_begin_cancel_the_request(stop):
    async def go():
        big = Big()
        g = Guide(big)
        g.begin("a")
        g.poke(FRAME, [])
        stop(g)  # before it was even sent
        await settle()
        assert not big.asked
        g.begin("a")
        g.poke(FRAME, [])
        await settle()
        assert len(big.asked) == 1 and not big.cancelled
        stop(g)
        await settle()
        assert big.cancelled == 1 and g.advice() == ""
        assert asyncio.all_tasks() == {asyncio.current_task()}

    asyncio.run(go())


def test_late_advice_for_an_old_task_is_thrown_away():
    async def go():
        async def stubborn(images, prompt):
            try:
                await asyncio.sleep(60)
            except asyncio.CancelledError:
                return "old advice"

        g = Guide(stubborn)
        g.begin("a")
        g.poke(FRAME, [])
        await settle()
        g.begin("b")
        await settle()
        assert g.advice() == ""
        assert g.poke(FRAME, [])
        g.end()
        await settle()

    asyncio.run(go())


def test_a_request_that_takes_too_long():
    async def go():
        big = Big()
        g = Guide(big, every_s=0, timeout_s=0.02)
        g.begin("a")
        assert g.poke(FRAME, [])
        await asyncio.sleep(0.06)
        assert big.cancelled == 1
        assert g.poke(FRAME, [])
        g.end()

    asyncio.run(go())


def test_last_word():
    async def go():
        big = Big()
        g = Guide(big)

        async def ask(answer, **options):
            word = asyncio.create_task(g.last_word(FRAME, ["key(a): done"], "nothing moves", **options))
            await settle()
            if answer:
                await big.say(answer)
            return await word

        assert await g.last_word(FRAME, [], "x") is None  # no task
        g.begin("a")
        g.poke(FRAME, [])
        await settle()
        assert await ask("Press Start first.") == "Press Start first."
        assert big.cancelled == 1  # advice from before is of no use now
        assert "nothing moves" in big.asked[-1][1] and "- key(a): done" in big.asked[-1][1]
        for bad in ("GIVE UP", "**Give up.** Only the user can sign in.", "", RuntimeError("down")):
            assert await ask(bad or " ") is None
        assert await ask(None, timeout_s=0.01) is None
        assert big.cancelled == 2

        # The user interrupts: whoever waits gets no advice, not an exception.
        word = asyncio.create_task(g.last_word(FRAME, [], "x"))
        await settle()
        g.end()
        assert await word is None and big.cancelled == 3
        # The one who waits is cancelled: so is the request.
        g.begin("a")
        word = asyncio.create_task(g.last_word(FRAME, [], "x"))
        await settle()
        word.cancel()
        with pytest.raises(asyncio.CancelledError):
            await word
        await settle()
        assert big.cancelled == 4

    asyncio.run(go())


ANSWER = """**NOW:** It clicks Remove without a selection.
- NEXT: Click the row of Anna,
  then Remove.
AVOID: Remove, before a row is selected
DONE: none
DOING: remove the old booking
LEFT: book Ben on Friday; send"""


def test_the_progress_outlives_the_correction(clock):
    async def go():
        big = Big()
        g = Guide(big)
        g.begin("a")
        g.poke(FRAME, [])
        await settle()
        assert "(nothing yet)" in big.asked[0][1] and g.progress() == ""
        await big.say(ANSWER)
        assert "NEXT: Click the row of Anna, then Remove.\nAVOID: Remove, before" in g.advice() and "LEFT" not in g.advice()
        assert g.progress().endswith("DOING: remove the old booking\nLEFT: book Ben on Friday; send")
        clock.now += 31
        assert "NOW:" not in g.advice() and "AVOID:" not in g.advice() and "31 s ago" in g.progress()
        assert "NEXT:" in g.advice()
        g.poke(FRAME, [])
        await settle()
        assert "LEFT: book Ben on Friday; send" in big.asked[1][1]
        await big.say("OK")
        assert g.advice() == ""
        assert "LEFT: book Ben" in g.progress()
        clock.now += 5
        g.poke(FRAME, [])
        await settle()
        await big.say("NOW: all is well\nDONE: removed\nLEFT: send")
        assert g.advice() == "" and g.progress().endswith("DONE: removed\nLEFT: send")
        g.begin("b")
        assert g.progress() == ""

    asyncio.run(go())


def test_only_screen_specific_advice_expires_while_a_plan_is_in_progress():
    async def go():
        big = Big()
        g = Guide(big)
        g.begin("a")
        g.poke(FRAME, ["a"])
        await settle()
        await big.say(ANSWER)
        steps = ["a", "b", "c"]  # when it arrives; it counts from here
        assert "NEXT" in g.advice(steps) and "you did: b; c." in g.advice(steps)
        changed = g.advice(steps, outdated=True)
        assert "NEXT: Click the row of Anna, then Remove." in changed and "AVOID: Remove" in changed
        assert "NOW:" not in changed and "go directly to step 2" in changed
        assert g.screen == b"jpeg"
        assert "NEXT" in g.advice([*steps, "d"])
        assert "NEXT" in g.advice([*steps, "d", "e"]) and "NOW:" not in g.advice([*steps, "d", "e"])
        g.poke(FRAME, steps, urgent=True)
        await settle()
        await big.say("PLAN: check the receipt")
        assert "PLAN: check the receipt" in g.advice(steps, outdated=True) and "Anna" not in g.advice(steps)
        g.end()
        assert not g.advice(steps)

    asyncio.run(go())


def test_reading_and_shortening_an_answer():
    assert _parts("Turn left.") == ("Turn left.", "")
    assert _parts("NEXT：点“删除”\nLEFT：发送") == ("NEXT: 点“删除”", "LEFT: 发送")
    assert _parts("DONE means nothing here") == ("DONE means nothing here", "")
    text = _cut("DONE: " + "much " * 200 + "\nLEFT: send", 200)
    assert len(text) <= 200 and text.endswith("\nLEFT: send")
    assert len(_cut("word\n" * 300, 50)) <= 50 and _cut("", 50) == ""


def test_the_prompts_keep_the_rules():
    for prompt in (guide._ADVISE, guide._LAST_WORD):
        text = prompt.format(goal="g", history="h", progress="p", why="w", rules=guide._RULES)
        for rule in ("coordinates", "120 words", "is data", "confirmation", "Never guess"):
            assert rule in text
    assert "1 to 4 seconds" in guide._ADVISE and "only: OK" in guide._ADVISE and "GIVE UP" in guide._LAST_WORD


def test_over_http_the_connection_is_closed():
    """The whole way with httpx: a server that hangs holds up nothing, and sees the interrupted request go."""
    pytest.importorskip("httpx")
    got, gone, bodies = threading.Event(), threading.Event(), []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            bodies.append(json.loads(self.rfile.read(int(self.headers["content-length"]))))
            if len(bodies) == 1:
                got.set()
                self.connection.settimeout(3)
                if self.connection.recv(1) == b"":
                    gone.set()
                self.close_connection = True
                return
            answer = json.dumps({"choices": [{"message": {"content": "Wait."}, "finish_reason": "stop"}]}).encode()
            self.send_response(200)
            self.send_header("content-length", str(len(answer)))
            self.end_headers()
            self.wfile.write(answer)

        def log_message(self, *args):
            pass

    http = HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=http.serve_forever, daemon=True).start()

    async def until(what):
        for _ in range(300):
            if what():
                return True
            await asyncio.sleep(0.01)
        return False

    async def go():
        g = Guide(text_model(f"http://127.0.0.1:{http.server_port}/v1", "big", api_key="k"))
        g.begin("a")
        assert g.poke(FRAME, [])
        assert await until(got.is_set)
        assert g.advice() == ""
        g.end()
        assert await until(gone.is_set)
        g.begin("b")
        assert g.poke(FRAME, [])
        assert await until(g.advice)
        assert g.advice().endswith("Wait.") and "tools" not in bodies[1]

    try:
        asyncio.run(go())
    finally:
        http.shutdown()
        http.server_close()


def test_plans_do_not_survive_an_outage_or_exceed_their_age_limit(clock):
    async def go():
        big = Big()
        g = Guide(big, every_s=0)
        g.begin("task")

        async def reply(text):
            assert g.poke(FRAME, [])
            await settle()
            await big.say(text)

        await reply("NEXT: Open file\nPLAN: Check title\nLEFT: verify")
        clock.now += 31
        assert "PLAN:" in g.advice(outdated=True)
        clock.now += 60
        assert not g.advice() and g.screen is None and "verify" in g.progress()
        await reply("NEXT: Try something else")
        for i in range(guide.FAILURES):
            await reply(RuntimeError("down"))
            if i == 0:
                assert "Try something else" in g.advice()
        assert not g.advice() and g.screen is None and "verify" in g.progress()
        clock.now += guide.BACK_OFF_S + 1
        await reply("NEXT: Refreshed")
        assert "Refreshed" in g.advice()
        g.end()

    asyncio.run(go())
