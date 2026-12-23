# kotodama-model：Python 模型服务模板

这是 Kotodama 实时协议（[docs/realtime-model-protocol.md](../docs/realtime-model-protocol.md)）的 Python 模型端。
网关（`kotodama-gateway --model ws://HOST:PORT`）会为每个桌面会话连一条 WebSocket 过来。
你只需要继承 `Session`，在钩子里接上自己的模型。

```bash
cd model_server
pip install -e ".[dev]"          # 核心只依赖 websockets
pytest
```

## 最小例子

```python
from kotodama_model import Session, run

class MyAgent(Session):
    async def on_text(self, text):
        self.start_turn(self.think(text))       # 慢活放进一轮；插话、停止或接管会立刻取消它

    async def think(self, text):
        img = self.latest_frame.image()         # PIL 图，尺寸就是 self.frame_size
        x, y = my_model(img, text)              # 输出 0..1000 坐标的话，用 self.norm_to_stream(x, y) 换算
        await self.act({"type": "click", "at": {"x": x, "y": y}})
        await self.turn_done()

run(MyAgent, port=9000)
```

| 钩子 | 什么时候调用 |
|---|---|
| `on_start` | 收到 `session_start` 之后 |
| `on_frame(frame)` | 每来一帧视频（`self.latest_frame` 已经更新） |
| `on_audio(audio)` | 每 20 ms 一包麦克风音频（16 kHz 单声道 s16le） |
| `on_speech_start` / `on_speech_end` | 网关 VAD 判断用户开口 / 说完 |
| `on_text(text)` | 用户打字输入 |
| `on_action_result(r)` | 动作结果：`done` / `failed` / `cancelled` / `blocked` / `stale` |
| `on_interrupt(reason)` | `barge_in` / `user_stop` / `new_user_text` / `physical_takeover`，此时这一轮已经被取消 |

| 输出 | 说明 |
|---|---|
| `act(action, frame_seq=None, crop=None)` | `frame_seq` 默认填最新帧，客户端借此做过期帧检查（画面大变时返回 `stale`，不会盲点）。还会自动带上 `after_interrupt`：发出后、到达网关前用户插了话的动作会回 `cancelled`，不会执行。绕过 `act` 自己用 `send` 发 action 的话，要自己填 |
| `request_crop(x, y, w, h)` | 要一块原图 1:1 的高清裁剪，返回 `Crop`；之后 `act(..., crop=crop)` 可以直接用裁剪图里的像素坐标 |
| `say` / `transcript` / `speak(pcm)` | 文字回复 / 用户语音的识别结果 / 模型语音（s16le） |
| `escalate(reason, context)` | 交给更慢的规划器或人来处理 |
| `turn_done()` | 这一轮说完、做完，每一轮都要调用。同样会自动带上 `after_interrupt` |

## 例子

- `examples/echo_agent.py`：不需要模型，只认几条打字命令（`click X Y`、`zoom X Y W H CX CY`、`escalate 原因`），用来联调。
- `examples/vllm_sensevoice.py`：用 vLLM（OpenAI 兼容接口）跑视觉语言模型，用 SenseVoice 做语音识别。
  模型输出 0..1000 坐标的 JSON；目标太小时先 `zoom` 要高清裁剪，再在裁剪图里点。
- [`examples/realtime_bench/`](examples/realtime_bench/README.md)：把网关接到 Realtime-Bench 上，用 Claude 玩它的任务。

```bash
pip install -e ".[bridge]"
vllm serve <你的 VL 模型> --port 8000
python examples/vllm_sensevoice.py --llm http://127.0.0.1:8000/v1 --model <served-model-name>
cargo run --release -p kotodama-gateway -- --model ws://127.0.0.1:9000 --record sessions
```

> 测试只覆盖了 `vllm_sensevoice.py` 的协议流程，模型部分用的是假的。提示词、funasr 和 vLLM 的调用方式
> 需要按你实际用的模型和版本再核对一遍。
