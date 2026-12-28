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
| `on_speech_start(ts_us)` / `on_speech_end(ts_us)` | 网关 VAD 判断用户开口 / 说完。中断可能丢弃未完的语音段，不能假设两者总是成对到达 |
| `on_text(text)` | 用户打字输入 |
| `on_action_result(r)` | 动作结果：`done` / `failed` / `cancelled` / `blocked` / `stale` |
| `on_interrupt(reason)` | 收到 `barge_in`、`user_stop`、`new_user_text`、`physical_takeover`、`mode_change` 或 `budget` 等中断。此时这一轮已取消，`budget` 还会清空 `latest_frame` |
| `on_resume_budget()` | 用户确认恢复预算暂停前的任务。基类只发 `turn_done()`，自定义服务要自行保存进度、等新画面再判断。半程确认可能不增加额度 |

| 输出 | 说明 |
|---|---|
| `act(action, frame_seq=None, crop=None)` | `frame_seq` 默认填最新帧，客户端借此做过期帧检查（画面大变时返回 `stale`，不会盲点）。还会自动带上 `after_interrupt`：发出后、到达网关前用户插了话的动作会回 `cancelled`，不会执行。绕过 `act` 自己用 `send` 发 action 的话，要自己填 |
| `request_crop(x, y, w, h)` | 要一块原图 1:1 的高清裁剪，返回 `Crop`；之后 `act(..., crop=crop)` 可以直接用裁剪图里的像素坐标 |
| `annotate(annotation)` | 在客户端浮层标注，坐标用视频帧像素，例如 `{"kind":"point","points":[{"x":120,"y":80}],"ttl_ms":1500}`。不发送鼠标或键盘输入 |
| `intent(intent)` | 在相关动作前单独发送用途提示，如 `send_message`。网关可据此加强审查，提示不授予权限。它和 `annotate` 都自动带上 `after_interrupt` |
| `token_usage(tokens)` | 自定义模型可上报服务商给出的单次请求 token 数。使用内置 `Model` 时由服务自动上报，避免重复计数 |
| `say` / `transcript` / `speak(pcm)` | 文字回复 / 用户语音的识别结果 / 模型语音（s16le） |
| `escalate(reason, context)` | 交给更慢的规划器或人来处理 |
| `turn_done()` | 这一轮说完、做完，每一轮都要调用。同样会自动带上 `after_interrupt` |

用 `start_turn()` 启动的旧轮次及其子任务在被打断或替换后，即使迟到的推理仍返回结果，也不能再通过 `send()` 或 `speak()` 发出普通消息和语音。已完成请求的 `token_usage` 仍可上报。

新网关在 `session_start` 声明 `audio_out_epoch`。请在对应的输入回调或其子任务内调用 `Session.speak()`。SDK 以请求开始时的 `audio_epoch` 发送 `kind = 5`，旧网关使用 `kind = 3`。中断或正常换轮后，旧任务再调用 `speak()` 会抛出 `asyncio.CancelledError`，应丢弃余下音频。自行编码时请遵循[语音轮次](../docs/realtime-model-protocol.md#语音轮次)。

麦克风与播报独立控制。`voice_replies`、`audio_route` 和 `audio_route_ack` 只在客户端与网关之间传递。外部服务不能据此判断用户是否听到了回答。说话时关麦或输入断开，协商路由的网关会发 `interrupt`（`user_stop`），旧式关麦可能收到 `muted`。在 `on_interrupt` 中清理未完转写，不要等待 `on_speech_end`。

## 例子

安装包含此示例的 wheel 后，可在源码目录外运行 `python -m kotodama_model.examples.vllm_sensevoice --help`。下文的 Python 命令在 `model_server/` 目录中运行。
只用文字输入时安装 `llm` 可选依赖并传 `--asr none`，使用语音识别时安装 `bridge` 可选依赖。

- `examples/echo_agent.py`：不需要模型，只认几条打字命令（`click X Y`、`zoom X Y W H CX CY`、`escalate 原因`），用来联调。
- `examples/vllm_sensevoice.py`：用 vLLM 或在线接口跑视觉语言模型，用 SenseVoice 做语音识别。
  模型调用 Qwen 式的 `computer_use` 工具，一次可以给出好几步，按顺序执行，有一步没成功就停下来重新看屏幕；
  看不清时用 `zoom` 要高清裁剪，默认只看不点；目标太小、要在裁剪图里点时，模型在 `click` 里写明点什么。

```bash
pip install -e ".[bridge]"
vllm serve <你的 VL 模型> --port 8000 --enable-auto-tool-choice --tool-call-parser <解析器>
python examples/vllm_sensevoice.py --llm http://127.0.0.1:8000/v1 --model <served-model-name>
cargo run --release -p kotodama-gateway -- --model ws://127.0.0.1:9000 --record sessions
```

上例的 `--record sessions` 会录制会话，不需要录制时省略。

### 实时协作

准备好视觉模型接口后，分别启动 Python 桥接、支持协作消息的网关和客户端。将 `MODEL` 换成接口公布的模型名。示例先开启教学模式，客户端也只演练动作。

```bash
# 模型服务，已有视觉模型接口，SenseVoice 在本机 CPU 上运行
python examples/vllm_sensevoice.py --llm http://127.0.0.1:8000/v1 --model MODEL \
  --asr iic/SenseVoiceSmall --asr-device cpu --stream-speech --live-vision

# 网关，任一已设额度用完就暂停
kotodama-gateway --model ws://127.0.0.1:9000 --teaching --model-speed balanced \
  --budget-minutes 15 --budget-tokens 50000

# 客户端，需要 native、mic 和 overlay 功能及相应的录屏和麦克风权限
kotodama --screen native --mic --overlay on --dry-run
```

#### 语音和画面

| 需要什么 | 如何部署 |
|---|---|
| 只打字 | Python 用 `llm` 依赖和 `--asr none`，客户端关闭麦克风。禁用识别时，语音预览和提前移动都不会运行 |
| 说完再识别 | Python 用 `bridge` 依赖，默认 `--asr iic/SenseVoiceSmall --asr-device cuda:0`。可把模型名换成本地模型目录，或用 `--asr-device cpu`。客户端用 `--mic`，也可改用 `--audio-file sample.wav` 发送 16 位 PCM WAV |
| 边说边看识别结果 | Python 加 `--stream-speech`。两次识别一致的开头可用于看图定位，每段话最多尝试 6 次预览，只显示临时指示点。说完再识别整段，普通任务只使用最终文本 |
| 说完前允许移动指针 | 额外加 `--early-move`，必须配合 `--stream-speech`。仅在非教学模式、没有正在执行或被插话打断待续的任务时，才考虑连续两次识别一致的单独移动指令，如“把鼠标移到搜索框”。每段至多发一次移动，不提前点击、拖动或输入 |
| 推理时跟进画面变化 | Python 加 `--live-vision`，纯文字输入也可用。前台看屏或语音预览时，检测到明显变化会放弃旧结果、重新看图。为避免动画导致反复取消，会保护紧接着的一次推理。该开关不控制 Guide 和高清裁剪 |

三个实时开关默认都关闭。SenseVoice 在运行 Python 桥接的机器上识别语音，视觉模型可以部署在其他机器上。开启 `--stream-speech` 后，SenseVoice 会反复识别已收到的音频，预览会把部分转写和画面发给视觉模型，可能增加计算量、请求数和费用。该示例没有内置语音合成。

**提前移动会发送实际的动作请求**，改口不会撤销已执行的移动。最终转写仍为同一移动指令时，即便没收到成功回执也不重发。只需要提示时保持教学模式，省略 `--early-move`。

[Mac 提前动作](../docs/realtime-model-protocol.md#mac-提前动作)和[画面回顾](../docs/realtime-model-protocol.md#画面回顾与隐私)属于内置直连后端。Python 桥接的 `--early-move` 只允许提前移动指针，不能请求 `launch_app`。直连的 `visual_recall` 不控制 WebSocket 视频流、Guide 历史图或 `--memory`。

#### 教学和会话控制

可在客户端终端逐行输入下列命令。网关的模式和速度命令要用文字发送，忙碌时切换可能中断当前轮。上面示例即使退出教学模式仍是 `--dry-run`，要实际操作需另用 `--live` 启动客户端，并遵守网关审批。

| 命令 | 作用 |
|---|---|
| `/mic off`、`/mic on` | 关闭或恢复已有音频输入。协商路由后，在未说话时关麦会保留任务和播报。旧网关可能同时停手 |
| `/speaker off`、`/speaker on` | 关闭或恢复已有播放器，不影响麦克风或桌面任务。重新开启不补播旧回答。以 `--no-speaker` 启动时无法中途开启 |
| `/stop` | 客户端直接请求停手，取消当前轮并保持连接。两路声音都关闭时仍可使用 |
| `/teach`、`/act` | 开启或退出教学模式，默认关闭。教学时只标注或解释，禁用桌面动作和工作区工具。也可单独问“教我怎么导出”，这类中英文提示只按关键词识别本轮，要求全程只读时请显式开启教学模式 |
| `/clear` | 只清除浮层标注，保留对话和任务 |
| `/new`、`/reset` | 单独发送时清空本连接的对话上下文并请求清除标注。带目标时，如 `/new 打开日历`，直接另起任务。两种用法都不会删除 `--memory` 目录 |
| `/resume` | 恢复同一连接中有恢复点的暂停任务。没有恢复点时会提示。普通追问如“刚才那个呢”只引用近期对话，不能恢复执行进度 |
| `/continue-budget` | 确认恢复网关的预算暂停，只对已用尽的项目追加额度。有被暂停的工作时，桥接层等新画面再继续 |
| `/speed fast`、`/speed balanced`、`/speed thorough` | 设置当前会话的模型推理偏好，对应网关启动参数 `--model-speed`。客户端的 `--action-speed` 单独控制鼠标键盘节奏 |

表中的麦克风、播报和停手命令由客户端解析，不会进入 `on_text`。自然语言控制由各后端识别。例如直连把“停一下”识别为暂停，本示例的 `spoken_stop` 会将这句完整语音视为停手。桥接的 `/resume` 只恢复自身保留的任务，不读取 App 的 `TaskNote`。步数由 `--max-steps` 控制，不采用[直连长任务的滚动审查](../docs/realtime-model-protocol.md#直连长任务的滚动审查)。

例如先发 `/teach`，再问“请指出图例位置”。等回答后发 `/act`，再说“帮我把它挪到右边”。桥接层默认只在识别到追问时带上近期对话，最多 4 轮，每轮请求和回答各取前 240 个字符。旧内容只帮助理解“它”指什么，不能代替当前画面或用户批准。详见[追问、插话与恢复](../docs/memory.md#追问插话与恢复)。

#### 跟随画面逐步指导

发送 `/guide 教我给图表添加图例`，模型会先解释并标出当前步骤，等你操作、画面发生变化后再看下一步。启用 `--live-vision` 后，“一步一步教我……”和 “walk me through…” 也会进入此流程。静止时不会反复请求模型。每轮最多给出 8 步提示，每步等待画面变化最多 45 秒。模型判断已经完成、需要澄清或你按下停止时结束。本轮始终只读，追加预算也不会让指导变成实际点击。

#### 会话额度与用量上报

在网关设置 `--budget-minutes`（0 至 1440）或 `--budget-tokens`（0 至 1000000000），也可在 `kotodama.toml` 的 `[gateway]` 下填写 `budget_minutes` 和 `budget_tokens`。两项默认均为 0，各自表示不限。时长按连接分钟数计，包含空闲时间，扣除暂停时间。任一上限达到就暂停，继续时只给已用完的项目按原设值追加额度。

**token 用量只取服务商返回的数值**。每次模型 API 调用完成且能取得有效的正整数总量时，Python 桥接向网关发送一次增量，例如 `{"type":"token_usage","tokens":1234}`。网关按会话累计，服务商未返回可用数据时不估算。若所有请求都缺少用量，单设 token 额度无法触发暂停。

最后一次请求可能超出剩余额度，不能据此保证费用上限。`--max-tokens` 和 `--guide-max-tokens` 另行限制单次回复。支持的返回字段和续用规则见[会话用量](../docs/memory.md#哪些用量会让会话暂停)。

#### 自定义教学和标注

自定义服务收到 `preferences` 后，可读取 `self.teaching` 和 `self.model_speed`。教学模式下 `Session.act()` 和 `workspace_call()` 会抛出 `ValueError`。模型可用以下 `computer_use` 参数高亮一个区域，桥接层按 `--coords` 转为视频帧像素后调用 `annotate`。

```json
{"action":"annotate","annotation":{"kind":"highlight","points":[[100,80],[260,140]],"id":"legend","color":"#4080FF","ttl_ms":3000}}
```

- `point` 和 `note` 用一个点，`note` 需要文字。`circle` 和 `highlight` 用两个对角点，`arrow` 用起点和终点，`draw` 用 2 到 128 个点。
- 同一 `id` 会替换旧标注，`clear` 不带点，省略 `id` 时清除全部。文字最多 256 个字符，`id` 最多 64 个 UTF-8 字节。可选颜色为 `#RRGGBB`，`ttl_ms` 最大 3600000，省略或为 0 时不设自动过期。
- 显示标注需要客户端浮层，建议同时给出文字说明。普通操作模式也支持标注，单个标注不会让后续动作自动转为只读。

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

GLM-5.3-Flash 建议保留默认的 `--tools auto`。当服务端不接受原生工具，或手动选用
`--tools prompt` 时，桥接会要求这个模型用单行 JSON 表达调用，避免部分网关处理 XML 标记后返回空回复。

读不懂或者没写完的调用不会执行，它后面的也不会。

**坐标**（`--coords`，默认 `auto`）

Claude、GPT、GLM-5、Qwen2.5-VL、UI-TARS-1.5 按图片像素，其余按 0..1000，看模型名判断。给模型起了别的名字、
点的位置整体偏移，或者记录里总出现 `is outside 0..1000` 时，自己指定 `--coords pixel` 或 `--coords 1000`。

默认的 `balanced` 沿用前台的 `--reasoning-effort` 和 Guide 的 `--guide-effort`，未配置就不传。`fast` 和 `thorough` 分别尝试 `low` 和 `high`。接口用 400 或 422 明确拒绝这类偏好时，桥接层用原配置重试，成功后记住该组合不兼容。模型可能忽略偏好，实际耗时取决于服务。`--max-tokens` 包含思考的部分，回复被截断时，里面的动作一个都不执行。

通过 `run()` 或 `server()` 建立的连接会自动为 `kotodama_model.llm.Model` 绑定当前会话的速度偏好和用量上报回调。调用模型或 `guide_turn` 时显式传入的 `model_speed="fast"` 等参数优先，不会改写共享模型的默认值。在模板以外使用 `Model` 时，可用 `model_speed(...)` 和 `report_usage(异步回调)` 两个上下文管理器为当前任务和子任务设置偏好和回调。

### 反应更快、越用越熟

条件动作、Guide 和持久化记忆默认关闭，可以按任务需要选择。原理和取舍见
[长期记忆和远程指导](../docs/memory.md)。

| 开关 | 作用 |
|---|---|
| `--reflex` | 模型提前说好“这里一变就点那里”，画面变了立刻执行，不用再问模型；可以附带条件，时钟这类一直在变的地方会自动忽略 |
| `--reflex-check-tokens <数量>` | 只对 `only_if` 用原尺寸局部图并限制回答长度。非推理模型可试 `4`，默认沿用普通看图配置 |
| `--guide-model <大模型>` | 大模型确定上层交付目标，按材料补充子项，异步逐项核验。普通任务纠偏后主动展示结果。同一项连续两次不可见时接管取证，确认两次修复失败时接管修复。实时任务保持异步选路。结束时独立验收 |
| `--guide-mode plan\|director\|advice` | `plan` 默认异步规划。实验模式 `director` 由大模型独占决策、按交付物逐项验收。`advice` 使用文字指导 |
| `--guide-max-tokens <数量>` | Guide 单次回复的上限，包含思考和它写的脚本，默认 4096。回复被截断时整条作废并要求缩短。请按模型支持的输出长度设置 |
| `--guide-timeout <秒>` | Guide 单次请求的时限。`director` 默认 240 秒，其余模式默认 45 秒 |
| `--autonomous` | 仅用于 `director` 的无人值守运行。非关键信息缺失时采用合理默认值继续，并在最终回复里列出假设。审批和权限不变 |
| `--memory <目录>` | 记下出错的教训；把做成过的步骤存下来，你同意后可以直接重放 |
| `--max-steps <次数>` | 每轮主循环的步数上限，`0` 不限。`director` 默认 200 步，因为每次工作区决策也占一步，其余模式默认 50 步 |

```bash
export KOTODAMA_GUIDE_KEY=<大模型的密钥>
python examples/vllm_sensevoice.py --llm <小模型地址> --model <小模型> --max-steps 0 --reflex \
  --guide-llm <大模型地址> --guide-model <大模型> --memory ~/.kotodama/memory
```

- 试用长任务实验模式时，将上面命令中的 `--reflex` 换成 `--guide-mode director`。大模型先看材料和桌面，指定当前子任务、验收条件和可用动作。小模型可在授权范围内连续导航、执行预设输入，遇到分支、异常或完成时交回大模型核验。此模式会等待决策，不使用实时反射。需要抢时机的任务请用 `plan` 配合 `--reflex`。
- `director` 在复杂选材任务中仍可能选错文件，或在首项交付后超时。复制后的哈希校验只能证明目标与选定来源一致。请按原始要求复核文件内容。
- 本轮工作记忆默认开启。只读 `zoom` 和 `checkpoint` 可保留屏幕上的事实。插话会补充当前目标，输入 `/new 打开日历` 可直接切换到新任务。任务结束后，符合条件的问答仍可供同一连接内追问。
- `plan` 模式会在内存中共享并压缩任务历史。普通交付任务每六次操作或阶段转换后可暂停反思，前台也可用 `checkpoint` 的 `reflect` 提问。因步数上限或无法核验暂停后，在同一连接内发送 `/resume` 或“继续”可根据新画面重新规划。另起任务或断线即清除。历史关键帧可能被再次发送给 Guide。
- 操作后要看到新帧才能报告成功。`plan` 模式下，大模型还会检查最终结果，单次最多等待 20 秒。无法验证时发出 `escalate`。`turn_done` 只表示结束本轮。详见[长任务规划](../docs/memory.md#长任务规划)。
- 同一个动作做了两次、画面都没变化时，第三次不会执行，模型要换个办法。这一条不用开关。
- 仅统计已执行成功的动作。即使画面有变化，20 秒内相同文本或快捷键也最多执行两次。出现 A→B→A→B 后，两种动作都会暂停 20 秒。有 Guide 时会请求紧急指导。
  成功按下 Tab 或 Shift+Tab 后，文本按新字段计数，可在连续表单字段中填写相同的值。
- `when` 可用 `hold_ms` 设置 0 到 1000 毫秒的防抖时间。普通变化默认 150 毫秒，指定颜色默认 0。每个 `only_if` 条件同时只跑一次校验，变化期间只保留最新画面。信号消失、内容变化或条件到期时，迟到的判断不会触发动作。
- 模型会看到目标系统和最近动作的画面变化。Linux 下 `cmd` 和 `command` 会转成 `super`。输入末尾有换行时，桥接层会先输入正文，成功后再按一次回车。
  同一批动作里紧跟其后的单独回车会合并，避免重复提交。如果确实要按两次，请去掉文本末尾的换行并明确给出两次按键。
- 即使重复输入间隔较长，同一位置连续输入相同的多字符文本三次后，第四次也会被拦截。相邻两次间隔达到 60 秒时重新计数。
- 大模型和小模型在同一个地址时，可以不写 `--guide-llm`。大模型也会收到你的屏幕截图。
- `--memory` 需要 numpy：`pip install -e ".[memory]"`。

学到的步骤要你看过、同意了才会用，教训则直接用，都可以随时查看和删除：

```bash
python -m kotodama_model.memory --dir ~/.kotodama/memory list
python -m kotodama_model.memory --dir ~/.kotodama/memory show <名字>      # 每一步做什么，截了哪些图
python -m kotodama_model.memory --dir ~/.kotodama/memory approve <名字>
python -m kotodama_model.memory --dir ~/.kotodama/memory forget <名字>    # 连截图一起删掉
```

目标里没有出现过的打字内容（例如密码）不会存，但截下的小图里可能有屏幕上的其他内容，同意前请看一眼。
多人共用一个模型服务时，不要共用记忆目录。

模型的表现不对时，加 `--verbose` 可以看到它每次的回复，里面包括它要打的字。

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

音效台这类要等待时机的任务，再加上 `--reflex --max-steps 0`。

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
- 用了 `--reflex`、`--guide-model` 或 `--memory`，要在评测名片里写明；带着以前的记忆跑出的成绩要单独报告。
- 模型提前说做完了，适配层会把目标再发一遍，直到评测宣布结束。
- 每局的过程记在评测的 `agent.log` 里，末尾有动作数，以及模型做决定时画面有多旧。
- 评测不给更清楚的局部画面，所以 `zoom` 只是裁剪，不会更清晰；声音也不会传给模型。

## 在被控端使用工作目录工具

在模型服务上配置 `--guide-model <模型> --guide-mode director`。客户端一旦声明工作目录工具，Guide 会优先用工具完成材料读取、计算、文件处理和验收。工作目录由客户端选择。例如在启动客户端时使用以下参数。

```sh
kotodama --screen native --live --workspace /path/to/project
```

默认只开放 `read`、`ls`、`find`、`grep`。需要更改文件时加 `--workspace-write` 开放 `write` 和 `edit`。需要执行命令时单独加 `--workspace-shell` 开放 `bash` 和 `powershell`，依赖目标机安装相应解释器（Windows PowerShell 或非 Windows 下的 pwsh）。命令在工作目录启动，拥有客户端用户的完整权限。每次写入、编辑和命令执行都要在客户端终端检查参数，30 秒内输入 `/allow-tool 序号` 批准，或 `/deny-tool 序号` 拒绝。拒绝、过期或中断不会自动重试。详见[协议及权限边界](../docs/realtime-model-protocol.md#可选的客户端工作目录工具)。

使用 OpenAI Chat Completions 或 Responses 连接 Guide 时，`director` 通过原生函数调用请求工作区工具。返回结果按 `tool_call_id` 或 `call_id` 关联。前台的 `--tools prompt` 设置不会改写后台工具。服务端需支持原生工具和 `tool_choice=required`。助手正文中的指令或伪造工具调用不会执行。独立选材与终局复核不开放工具。其他 API 和自定义纯文本回调保留原有协议。

普通工作区调用只更新取证记录，无需声明桌面子任务或切换当前交付项。原生 `declare_outputs` 可附 `input_paths`，把固定目标和读取指定输入目录合在一次决策里。只提供获准递归读取的明确路径，不能扫描整个工作区。多个已有依据的候选可用 `copy_files` 一次提交 1 至 6 项，独立复核可以仅放行部分候选。客户端仍逐项审批，任一操作失败就停止本批。未通过复核的候选不能提交。进入交付预留阶段后不再提供当前不允许的重复目录探索选项，命令超时后的只读检查仍保留。

拒绝诊断包含 `stage`、`reason` 和 `action`，分别说明环节、原因代码与纠正办法。日志不写入原始参数、文件摘录或复核模型的原文。Guide 会收到本轮反馈、最近六次原因代码、未通过的选材依据和当前可用函数。一次提案可能同时产生工具错误和交付凭据缺失，两种情况分别记录，不能简单相加当作拒绝轮数。

连续两个空文档范围后，会先提示登记交付目标，同时仍允许只读文件查询。同一空范围不会因改变关键词或页码而重复扫描。

首轮可以先 `read`、`ls`、`find`、`grep`、`read_files` 或 `documents`。用 `declare_outputs` 固定交付目标，选材任务可同时列出 `rules`。之后才能申请通用命令、写入、`copy_file` 或界面交接。可用一轮多个原生调用提交最多六个独立请求。格式错误会反馈给模型修正，连续三次后提示简化，仍受步数、重复操作和用户中断限制。

原生对话保留本任务此前的调用和结果，总量约 48000 字符，超出时整轮丢弃最早的记录，最近一轮始终保留。只有最新结果能作为当前内容的凭据。

工作区工具的结果本身就是凭据，执行后不要求出现新画面。截图早于最近一次写入或命令时会告知 Guide，让它以工具结果为准。

在纯桌面评测时省略上述三个客户端选项。开启后请单独报告成绩。Guide 可在一次决策中安排单项工具调用、批量调用或文件复制。小模型无权请求工具。只有确实依赖视觉或应用状态、用户明确要求界面操作、或现有工具无法完成某步时，Guide 才能把这一步交给小模型。交还后再次优先使用工具。是否确实需要界面仍由模型判断。未开放工具时保留纯桌面路径。

- 参数都已确定时，Guide 可以用 `batch` 一次安排 2 至 6 项调用。桥接层先检查整批请求，再逐项发送。每个写入和命令仍单独审批。错误、超时、截断或结果过长时丢弃余下请求。已完成的更改不会回滚。
- `documents` 通过已授权的 Bash 和 Python 3 读取指定文件、目录直属文件和 ZIP 内的 PDF、DOCX 正文、TXT、Markdown、CSV、TSV 摘录。指定输入目录可加 `recursive: true` 读取子目录，跳过符号链接和隐藏子目录。PDF 还需要 `pdftotext`，默认只读前两页。每份输入上限 32 MiB，每次决策最多推进 6 段，每段执行命令前仍需审批。摘录不完整、无文本或提取失败时需要继续取证。
- 工具自动把列举路径、文本读取和文档摘录按路径归入当前任务的证据表，提供给规划和复核请求。只保留最多 512 条路径、每条最近两段摘录，每次注入约 32000 字符。只列出名称、截断或提取失败的行不能证明选材正确。
- 原样选取单个集合的文件时，先在调查阶段用 `rules` 确定每项要求，如 `{"first":"最早批准版本","last":"最后批准版本"}`。后续用相同 ID 逐项提交 `children` 和 `copies`。复核可单独放行部分选择，其余项保留待查。每个放行项独立申请审批、复制并比对，后续失败不会抹掉已通过的凭据。规则未全部覆盖时禁止终局验收。数量未知的集合仍可一次声明全部子项。
- `--delivery-seconds` 指定 director 的规划时长，默认 600 秒，0 关闭预留。前 60% 用于探索，后 40% 优先交付，最后 15% 提示纠偏。进入交付阶段后文档扫描每次只读一段，已设规则时限制递归扫描和重复列目录。它不会强行中断模型或替代客户端超时，也不会停止任务。`--max-steps 0` 时，仍会因连续重复无进展或 Guide 连续无回答而暂停，但没有总时长上限。
- 使用工具并新增集合成员或发起 `copies` 时，另发一次选材复核请求。复核用原始目标、当前画面、工具结果摘录和候选清单，逐项检查依据与相似备选。缺少依据会退回重新调查。复核用同一个强模型的新请求，仍可能判断错误。
- 原样复制可用 `copies` 指定交付项 ID 到来源路径的映射，ZIP 成员写为 `archive.zip::member/path`。目标取自交付清单。需要被控端有 Bash、Python 3 和支持硬链接的工作目录，并启用 `--workspace-shell`。已存在的文件不会被覆盖。复制后重新打开目标，比对来源和目标的 SHA-256。没有使用 `rules` 时一次审批整组命令，整组匹配才自动记录凭据。已满足全部子项时直接发起独立终局复核。文件内容相同仍需检查来源是否符合要求。
- `write` 或 `edit` 返回写后比对成功且允许 `read` 时，桥接层立即回读相同路径。长文件需继续分段检查。
- 只有最新的工具结果可直接作为证据。Guide 可参考最近三条历史结果的前 4000 个字符来对照来源。命令可一次核对多份输出，每项需引用当次完整输出中的独立比对行。最终仍需单独复核所有交付项。
- 固定的只读文档扫描明确超时后可缩小范围继续。其他命令明确报告执行超时时，先用只读文件工具核对影响，同一命令不能原样重放。下一条命令仍需批准。写入或编辑的普通失败（如原文匹配不到、路径不存在）会连同错误信息交给 Guide 修正后重试。写后比对不一致或结果不明时，也要先用只读工具核对影响。审批被拒或过期、网关策略拦截、客户端边界拒绝和通信超时时暂停，不换方式重试。
- 网关默认的 `max_text_len` 为 4000 字符，写入和命令的参数超过它会被策略拦截并停止任务。Guide 会被提示拆分长脚本。需要更长的单次写入时，由你在网关策略里调整该值。

## X11 长输入和超时

Linux 原生 X11 客户端对至少 80 个字符的输入优先使用剪贴板。依赖 xclip、xprop、awk、cmp、timeout 和 Bash。该操作会覆盖剪贴板，内容可能留在剪贴板历史中。设置 `KOTODAMA_NO_CLIPBOARD=1` 可关闭。Wayland、macOS 和 Windows 仍走各自的原生输入。隔离 X11 评测机可用 `examples/x11_input.py` 的 `type_text(run, text)`，传入在目标机执行 argv 且失败时抛异常的函数。评测机还需安装 xdotool，非 ASCII 或含控制字符的输入也走剪贴板。

输入超时后桥接层停止连带的回车和后续操作，取新画面核对完整可见文本。内容不清、输入框失焦或无法验证时暂停。只有 director 收到精确匹配时才可重新决策，不能直接重复该输入。剪贴板暂存比对成功也无法证明目标应用已写入。读取集合材料时，滚动前的一页可随当前页一同交给 Guide 取证。只有当前页可作为实时验收依据。
