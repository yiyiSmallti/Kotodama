"""A model-free agent for wiring tests: understands a few typed commands.

    click X Y                  click at stream pixels
    zoom X Y W H CX CY         1:1 crop of a stream rectangle, then click at crop pixels (CX, CY)
    escalate REASON            hand over to the slow brain
    anything else              echoed back

Run it, then point the gateway at it:

    python examples/echo_agent.py --port 9000
    cargo run -p kotodama-gateway -- --model ws://127.0.0.1:9000
"""

from __future__ import annotations

import argparse
import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from kotodama_model import CropError, Session, run  # noqa: E402


class EchoAgent(Session):
    async def on_start(self) -> None:
        w, h = self.frame_size
        await self.say(f"echo agent ready, stream {w}x{h}")

    async def on_text(self, text: str) -> None:
        self.start_turn(self.handle(text))

    async def on_speech_end(self, ts_us: int) -> None:
        await self.say("(echo agent has no ASR; type commands)")
        await self.turn_done()

    async def handle(self, text: str) -> None:
        cmd, *args = text.split()
        if cmd == "click" and len(args) == 2:
            x, y = map(int, args)
            await self.act({"type": "click", "at": {"x": x, "y": y}})
        elif cmd == "zoom" and len(args) == 6:
            x, y, w, h, cx, cy = map(int, args)
            try:
                crop = await self.request_crop(x, y, w, h)
            except CropError as e:
                await self.say(f"no crop: {e}")
            else:
                info = crop.info
                await self.say(
                    f"crop {info['width']}x{info['height']} of screen {info['screen_rect']}"
                )
                await self.act({"type": "click", "at": {"x": cx, "y": cy}}, crop=crop)
        elif cmd == "escalate":
            await self.escalate(" ".join(args) or "stuck", {"frame_seq": self.latest_seq()})
        else:
            seq = self.latest_seq()
            await self.say(f"you said {text!r} (latest frame {seq}, dropped {self.frames_dropped})")
        await self.turn_done()

    def latest_seq(self) -> int | None:
        return self.latest_frame.seq if self.latest_frame else None

    async def on_action_result(self, result: dict) -> None:
        if result["status"] != "done":
            await self.say(f"action {result['action_id']}: {result['status']} {result.get('error') or ''}")


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=9000)
    a = ap.parse_args()
    run(EchoAgent, a.host, a.port)
