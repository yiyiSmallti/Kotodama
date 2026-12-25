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

安装 Release 提供的 wheel 后，可在源码目录外运行 `python -m kotodama_model.examples.vllm_sensevoice --help`。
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

Claude、GPT、GLM-5、Qwen2.5-VL、UI-TARS-1.5 按图片像素，其余按 0..1000，看模型名判断。给模型起了别的名字、
点的位置整体偏移，或者记录里总出现 `is outside 0..1000` 时，自己指定 `--coords pixel` 或 `--coords 1000`。

会思考的模型反应慢，可以用 `--reasoning-effort` 调低（取值看模型）。`--max-tokens` 包含思考的部分，
回复被截断时，里面的动作一个都不执行。

### 反应更快、越用越熟

模型看一次画面再回答要几秒。下面几个开关让它跟得上、记得住，默认都关着，可以一起用。原理和取舍见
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
- 本轮工作记忆默认开启。只读 `zoom` 和 `checkpoint` 可保留屏幕上的事实。插话会补充当前目标，输入 `/new 打开日历` 可直接切换到新任务。正常完成或手动停止后清空本轮状态。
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
