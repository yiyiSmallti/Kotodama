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
- `examples/vllm_sensevoice.py`：用 vLLM 或在线接口跑视觉语言模型，用 SenseVoice 做语音识别。
  模型调用 Qwen 式的 `computer_use` 工具，一次可以给出好几步，按顺序执行，有一步没成功就停下来重新看屏幕；
  目标太小时先 `zoom` 要高清裁剪，再在裁剪图里点。

```bash
pip install -e ".[bridge]"
vllm serve <你的 VL 模型> --port 8000 --enable-auto-tool-choice --tool-call-parser <解析器>
python examples/vllm_sensevoice.py --llm http://127.0.0.1:8000/v1 --model <served-model-name>
cargo run --release -p kotodama-gateway -- --model ws://127.0.0.1:9000 --record sessions
```

### 接不同的模型

一般只要给地址和模型名。接口、调用格式和坐标单位由 `kotodama_model/llm.py` 和 `computer_use.py` 处理，
最后都变成同样的 Kotodama 动作。

**接口**（`--api`，默认 `auto`）

| 接口 | 用在哪 | 什么时候要自己写 |
|---|---|---|
| `chat` | vLLM、SGLang、Ollama 和大多数在线服务 | 不用，默认就是它 |
| `responses` | OpenAI 的新接口 | 想用时加 `--api responses` |
| `anthropic` | Claude 的 Messages 接口 | 官方地址自动识别，中转地址要写 |
| `gemini` | Gemini 的 `generateContent` | 官方地址自动识别，中转地址要写 |

密钥从环境变量读：`OPENAI_API_KEY`、`ANTHROPIC_API_KEY`、`GEMINI_API_KEY`。

```bash
python examples/vllm_sensevoice.py --llm https://api.anthropic.com --model <Claude 模型名>
```

**调用格式**（`--tools`，默认 `auto`）

先用标准的工具参数，由服务端按模型自己的格式转换。服务端不支持、返回 400 时，自动改成把工具写进提示词，
再从文字里读出动作。能读的格式：

| 写法 | 模型 |
|---|---|
| JSON | Qwen2.5-VL、Qwen3-VL、InternVL、Llama、Mistral、Kimi K2、Cohere、混元 A13B、DeepSeek V3 |
| XML | Qwen3.5 以后（含 Qwen4）、MiMo、Step、Seed、DeepSeek V3.2 以后、MiniMax、GLM、混元 3 和 4、Kimi K3、MiniCPM、Muse |
| 函数 | UI-TARS、豆包、GLM-4.5V 桌面版、Llama 4、LFM2、Gemma 4 |

自己用 vLLM 跑时最好打开它的工具解析，例如 Qwen4 用 `--tool-call-parser qwen4 --reasoning-parser qwen4`，
Qwen3-VL 用 `hermes`。UI-TARS、豆包和 GLM-4.5V 桌面版直接加 `--tools prompt`。

读不懂或者没写完的调用不会执行，它后面的也不会。

**坐标**（`--coords`，默认 `auto`）

Claude、GLM-5、Qwen2.5-VL、UI-TARS-1.5 按图片像素，其余按 0..1000，看模型名判断。给模型起了别的名字、
点的位置整体偏移，或者记录里总出现 `is outside 0..1000` 时，自己指定 `--coords pixel` 或 `--coords 1000`。

会思考的模型反应慢，可以用 `--reasoning-effort` 调低（取值看模型）。`--max-tokens` 包含思考的部分，
回复被截断时，里面的动作一个都不执行。

> 测试只覆盖了 `vllm_sensevoice.py` 的协议流程，以及各种格式和接口的样例，模型是假的。funasr 和 vLLM 的调用方式
> 需要按你实际用的模型和版本再核对一遍。

### 跑 Realtime-Bench

`examples/realtime_bench.py` 让 Kotodama 参加 [Realtime-Bench](https://realtimeagents.org)。它代替桌面客户端：
从评测的 MCP 接口取画面、发鼠标键盘动作，网关、桥接和模型都照常用。

先在跑评测的 Linux 机器上开两个一直运行的程序，密钥放在桥接的环境变量里：

```bash
pip install -e ".[llm]" pillow
python examples/vllm_sensevoice.py --asr none --llm <模型接口地址> --model <模型名>
```

```bash
kotodama-gateway --unsafe-allow-all --model ws://127.0.0.1:9000
```

`--unsafe-allow-all` 会放行所有动作，只能用在评测这种沙盒里。

再用自带的小游戏试一局，不需要评测环境，一分钟左右出结果：

```bash
python tests/fake_bench.py --gateway ws://127.0.0.1:7878
```

通了以后，把 `examples/realtime_bench.yaml` 里的模型名改成实际用的，在评测目录里运行：

```bash
K=<Kotodama 目录>/model_server
uv run tide run -i <任务> -n 1 --job-name kotodama --agent-card $K/examples/realtime_bench.yaml \
  --agent-command "<装了依赖的 python> $K/examples/realtime_bench.py --env {address} --token {token}" \
  --ak interaction_mode=streaming --ak fps=5
```

- `interaction_mode=streaming` 必须加，否则评测按回合进行，适配层会在计时开始前退出。
- 评测默认每秒只给 1 帧，`fps=5` 改成 5 帧。帧率会记在成绩里，和别人比较时要用同样的设置。
- 模型提前说做完了，适配层会把目标再发一遍，直到评测宣布结束。
- 每局的过程记在评测的 `agent.log` 里，末尾有动作数，以及模型做决定时画面有多旧。
- 评测不给更清楚的局部画面，所以 `zoom` 只是裁剪，不会更清晰；声音也不会传给模型。
