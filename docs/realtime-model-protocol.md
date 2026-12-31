# Kotodama 实时模型协议 (v1)

网关 `kotodama-gateway --model ws://HOST:PORT` 会为**每个客户端会话**向你的模型服务发起一条 WebSocket 连接。
模型服务支持 TLS 时用 `wss://HOST`，证书要求见 [`packaging/INSTALL.md`](../packaging/INSTALL.md#加密连接wss)。
这条连接上同时有两种帧：

| WebSocket 帧 | 内容 | 方向 |
|---|---|---|
| Text | JSON 控制消息（`ModelInput` / `ModelOutput`） | 双向 |
| Binary | 媒体包 `MediaPacket`（视频帧、麦克风音频、模型语音） | 双向 |

协议定义见 [控制消息](../crates/kotodama-proto/src/control.rs)、[标注和速度](../crates/kotodama-proto/src/collaboration.rs)、
[媒体包](../crates/kotodama-proto/src/media.rs)和[动作](../crates/kotodama-proto/src/action.rs)。
最小可运行的模型端实现在 `crates/kotodama-gateway/examples/model_server_stub.rs`（Rust）和
[`model_server/`](../model_server/README.md)（Python 模板 + vLLM / SenseVoice 桥接例子），可以从它们改起。

## 1. 协商与时序

客户端先向网关发送 `hello`。网关校验 `protocol: 1`，连接模型服务并发送 `session_start`，随后向客户端返回 `welcome`。
模型端收到 `session_start` 即可接收媒体，无需回复 `welcome`。下文每条 JSON 消息各占一个 WebSocket 文本帧。

客户端协议版本不匹配时，网关返回 `error` 并断开。v1 按扩展分别声明能力，握手成功无法证明对端支持所有扩展。
`audio_routes`、`strict_frame` 由客户端和网关协商，`app_lookup` 声明客户端支持本机应用查找，`voice_replies` 是客户端的请求。`audio_out_epoch` 只出现在网关发给模型的 `session_start` 中。
旧版 Python 模型会忽略陌生消息，旧版网关和客户端会记录警告并跳过无法解析的消息。
旧网关可能把 `/teach` 当作普通输入转发，不能依赖它限制操作。启用预算前应确认客户端支持 `continue_budget`，模型支持 `resume_budget` 才能自动续跑。

```
网关                                       模型
   │── text  session_start ───────────────▶│   连接后的第一条消息
   │── text  preferences ─────────────────▶│   可选，教学模式和模型速度
   │── bin   video (JPEG)  ───────────────▶│   只保留最新画面
   │── bin   audio_in (s16le) ────────────▶│   按序推送
   │── text  speech_start / speech_end ───▶│   网关 VAD 的结果（可忽略）
   │── text  user_text ───────────────────▶│   用户打字输入
   │◀─ text  token_usage ──────────────────│   可选，本次请求的词元用量
   │◀─ text  annotation ───────────────────│   屏幕标注，无动作回执
   │◀─ text  intent ───────────────────────│   可选，紧跟着发对应的动作
   │◀─ text  action ───────────────────────│   请求执行桌面动作
   │◀─ text  text / user_transcript ───────│
   │◀─ bin   audio_out (s16le) ────────────│   模型语音，通过校验后转给客户端
   │── text  action_result ───────────────▶│   按 action_id 配对
   │── text  interrupt ───────────────────▶│   立即停止当前轮
   │── text  resume_budget ───────────────▶│   仅在获准续跑时发送
   │◀─ text  request_crop ─────────────────│   要一块原图 1:1 的高清裁剪
   │── text  crop + bin crop (JPEG) ──────▶│   裁剪结果：先元数据，紧跟图片
   │◀─ text  turn_done ────────────────────│   本轮说完、做完
   │── text  session_end ─────────────────▶│
```

音视频持续到达，用户随时可能插话。模型可以随时标注画面，在允许操作时发出动作，再从后续帧检查效果。
协作消息分属模型和客户端两条连接，详见[实时协作](#实时协作)。

## 2. 媒体包（Binary）

20 字节小端头 + 负载：

```
offset size field
0      2    magic   = "KT"
2      1    version = 1
3      1    kind    1 = video/jpeg   2 = audio_in   3 = audio_out   4 = crop/jpeg   5 = tagged_audio_out
4      4    seq     u32，每种 kind 各自递增
8      8    ts_us   u64，发送方单调时钟（微秒，从会话开始计）
16     2    a       video/crop: width   audio: sample_rate / 10
18     2    b       video/crop: height  audio: channels
20     ..   payload video/crop: 完整 JPEG   audio: 交错 i16 小端（kind 5 在 PCM 前加 u64 轮次）
```

- **视频**：分辨率就是 `session_start.stream.geometry.stream`，默认长边不超过 1280。
  客户端只在画面变化时按 `max_fps` 发帧，静止时按 `idle_fps` 发关键帧；动作执行完后会立刻补发一帧。
  模型处理慢时，网关**只保留最新一帧**。例如中间丢了 3 帧，网关先发 `{"type":"frames_dropped","count":3}`。
- **麦克风音频**默认 16 kHz、单声道、每包 20 ms（320 个采样）。它和控制消息共用有序队列，
  `speech_end` 排在该段已入队的音频之后。队列剩余位置不超过 16 个时，网关会丢弃新音频，为控制消息留出空间。
- **模型语音**使用 `kind = 5` 携带轮次，旧模型使用 `kind = 3`。采样率和声道数写在包头里，网关向客户端统一发送 `kind = 3`。
  网关按实时速度估算播放何时结束；在播放期间以及之后的 `--echo-tail-ms` 内，会把 VAD 门限抬高 `--echo-guard-db`，
  避免外放的模型语音被麦克风收回来后，被当成用户插话。
- **高清裁剪**：`kind = 4`，是对 `request_crop` 的回应，`seq` 等于对应 `crop` 消息里的 `crop_seq`。
  元数据 JSON 一定先于图片到达，按 `crop_seq` 配对即可。

### 语音轮次

网关在模型连接的 `session_start` 中声明 `audio_out_epoch: true`。初始编号为 0。每次 `user_text`、`speech_end`、`interrupt` 和 `resume_budget` 都带有新的 `audio_epoch`。为每个语音合成任务保存启动它的请求编号，所有分包都用这个编号。发送时读取最新编号会把旧声音混入新回答。动作和标注仍用原有的 `after_interrupt`。

`kind = 5` 的 20 字节包头后跟 8 字节小端无符号 `audio_epoch`，再跟完整、非空的单声道或双声道 s16le PCM。采样率为 8–192 kHz，须是 10 Hz 的整数倍。网关丢弃与当前轮次不符的音频。收到首个带编号的包或发生首次打断后，网关也会丢弃无编号音频。旧网关未声明扩展时发送 `kind = 3`。Python SDK 的 `Session.speak` 自动选择编码。

### 麦克风与播报

客户端有音频输入和播放器时发送 `hello.voice_replies: true`，省略默认为 `false`。它请求 Mac 直连网关为语音问题合成本机朗读，要求 `speech_language` 未设为 `off`。直连 GLM-5.3-Flash 可在只读讲解中收到明确的空动作和通过检查的完整短句后开始合成。只有完整且有效的答复才能提交字幕、标注或动作。其他语音问题等待最终答复通过检查。画面变化时，网关可发送 `action_ids` 为空且 `reason` 为 `screen_changed_audio` 的 `cancel`，新版客户端仅清空语音队列，保留标注及接管状态。

双方分别在 `hello` 和 `welcome` 中声明 `audio_routes: true` 后，客户端用 `audio_route` 报告开关或设备变化。只发送 `input`、`output` 中发生变化的布尔值，省略的方向保持原状。设备名、设备 ID 和这些控制消息均不转给模型。

- `{"type":"audio_route","input":false}` 停止传入音频。若正在说话，网关丢弃未完语音，不补发 `speech_end`，向客户端发 `cancel`（`audio_input_lost`），向模型发 `interrupt`（`user_stop`）。未在说话时关麦保留桌面任务和播报。恢复后从新语音段开始。
- `{"type":"audio_route","output":false}` 停止本轮播报。客户端立即清空播放队列，麦克风、动作和审批保持原状。网关按序为每条关闭通知返回一条 `{"type":"audio_route_ack"}`。即使已发 `output: true`，客户端也要等所有确认到齐才可播放。新一轮才允许出声。
- 未协商时不发送路由消息。关麦沿用 `stop`（`reason: "muted"`），会打断当前轮。要明确取消任务，使用独立的 `stop`，即使两路声音都已关闭也有效。

## 3. 控制消息（Text, JSON）

### 网关 → 模型 (`ModelInput`)

```jsonc
{"type":"session_start","session_id":"s…-1","protocol":1,"audio_out_epoch":true,
 "stream":{"geometry":{"screen":{"width":2560,"height":1440},"stream":{"width":1280,"height":720}},
           "max_fps":24.0,"idle_fps":2.0,"audio":{"sample_rate":16000,"channels":1},"platform":"macos"},
 "instructions":"可选，用户给的常驻指令"}
{"type":"user_text","text":"把这个文件保存一下","ts_us":123,"audio_epoch":1}
{"type":"speech_start","ts_us":123}
{"type":"speech_end","ts_us":456,"audio_epoch":2}
{"type":"action_result","action_id":"a1","status":"done","ts_us":789,"after_frame_seq":42}
{"type":"interrupt","ts_us":800,"reason":"barge_in","interrupt_id":1,"audio_epoch":3}
{"type":"frames_dropped","count":3}
{"type":"crop","req_id":"c1","crop_seq":0,"rect":{"x":100,"y":50,"w":320,"h":320},
 "screen_rect":{"x":300,"y":150,"w":960,"h":960},"width":960,"height":960,"scale":1.0,
 "frame_seq":41,"changed_since_request":false,"ts_us":900}           // 后面紧跟 kind=4 的 JPEG
{"type":"crop_failed","req_id":"c2","error":"no frame captured yet"}
{"type":"session_end"}
```

`interrupt` 的几种原因：`barge_in` 用户开口插话；`user_stop` 用户输入了 `/stop`；`new_user_text` 用户打了新的一句；
`physical_takeover` 表示用户按了 Esc 或动了和模型共用的鼠标。`muted` 用于旧式关麦。协商路由后的中断原因见[麦克风与播报](#麦克风与播报)。
`mode_change` 表示切换协作偏好，`budget` 表示预算用尽或触发了可选的半程暂停。
直连网关在操作下发后等待匹配的 `action_result`。等候审批期间不计时。通常等待 30 秒，`type_text` 每个字符另加 30 毫秒，总时长上限 150 秒。超时后网关用 `action_timeout` 中断本轮，告知客户端操作结果未知。它不会代填操作结果，也不会因迟到的成功回执重启任务。
模型发过 `turn_done` 之后也可能收到 `interrupt`，此时语音可能还在播放。

从用户说完（`speech_end` 或 `user_text`）到模型发出 `turn_done`，都算模型的这一轮，哪怕它还在想、什么都没输出。
默认情况下，用户在这期间又开口或打字会触发 `interrupt`。每轮正常结束时都要发 `turn_done`，即使没有回复内容。
被中断的轮次无需补发。预算暂停时已经在途的最终回复按[暂停与续跑](#暂停与续跑)处理。

`interrupt_id` 在一个会话里从 1 开始递增，用法见[动作和 interrupt 擦肩而过](#动作和-interrupt-擦肩而过)。

`action_result.status` 取值：

| status | 含义 |
|---|---|
| `done` | 执行器报告成功。`after_frame_seq` 是动作后可用于核验的帧序号下限，应用界面可能稍后才更新 |
| `failed` | 没做成，`error` 里写了原因：未知按键，或者用户正占着鼠标键盘（见下） |
| `cancelled` | 已取消，例如用户插话、停手或拒绝前一个动作。执行中接管可能已有部分输入生效 |
| `blocked` | 被安全策略拦截，或用户在确认框里点了"否" |
| `stale` | 动作未执行。画面大幅变化，或启用 `strict_frame` 后检测到局部变化，原目标可能已失效。客户端会马上补发一帧 |

Mac 虚拟指针在目标处遇到人工输入时，检查 `action_result.error` 的实际字符串。若为 `stale` 和 `user input at action target; recheck fresh frame`（`ACTION_TARGET_BUSY`），尚未派发输入，须根据新画面重新判断。若为 `cancelled` 和 `user took over during input; check partial action before continuing`（`ACTION_PARTIAL_TAKEOVER`），可能已执行一部分，停手并核对结果，禁止自动重放。

用户和模型同时用一台电脑（见[虚拟鼠标](virtual-mouse.md)），所以动作有时要等用户停下来，多半不到一秒。
等不到就回 `failed`，`error` 是下面几种之一：

| `error` | 该怎么办 |
|---|---|
| `the user is busy at the desktop` | 用户 12 秒里一直没停手。过一会儿再试，或者先问用户 |
| `the user holds a mouse button or a key` | 用户正在拖东西。过一会儿再试 |
| `the user has the keyboard; click into the window first` | 用户在忙自己的事，而你还没点过任何窗口。先点进要打字的地方 |
| `cannot get back to the window that the model worked in; click into it first` | 你之前用的窗口关了或者藏起来了。看一眼画面，再点进去 |
| `no window has the keyboard; click into one first` | 桌面上没有窗口能收到按键。先点进一个 |
| `the user has the keyboard` | `hold_key` 刚要按下时用户按了键。再发一次 |
| `the client's own window is in the way` | 目标正好在客户端自己的提示下面，而且没能让开。过一会儿再试 |

所以要往一个窗口里打字，先 `click` 进去，再 `type_text`。之后不用每次都点：客户端记得你在哪个窗口里干活。

### 模型 → 网关 (`ModelOutput`)

```jsonc
{"type":"action","action_id":"a1","action":{"type":"key","combo":"ctrl+s"},"frame_seq":41,"after_interrupt":0}
{"type":"action","action_id":"a2","action":{"type":"click","at":{"x":25,"y":60}},"frame_seq":41,"crop":"c1","after_interrupt":0}
{"type":"request_crop","req_id":"c1","rect":{"x":100,"y":50,"w":320,"h":320},"frame_seq":41}
{"type":"escalate","reason":"登录需要二次验证","context":{"goal":"…","frame_seq":41}}   // context 可选，任意 JSON
{"type":"text","text":"好的，正在保存","is_final":true}
{"type":"user_transcript","text":"把这个文件保存一下","is_final":true}
{"type":"turn_done","after_interrupt":0}
{"type":"error","message":"…"}
```

`action_id` 在一个会话里必须唯一，重复的 id 会被忽略。

`text` 和 `user_transcript` 可以边生成边发。每条都带**到目前为止的全文**，用 `is_final: false` 更新预览，
说完再发一条 `is_final: true` 的。网关只将最终转写用于语义风险判断。

### 动作和 interrupt 擦肩而过

推理开始时记下最近收到的 `interrupt_id`，首次中断前用 `0`。本次推理中下表各类消息的 `after_interrupt` 都填这个值。
收到中断就取消旧任务，丢弃待发动作，保留已发生的用量上报。给旧动作换上新序号会让它误通过检查。
下表适用于未暂停的会话。

| 模型输出 | 网关收到与当前序号不相等的 `after_interrupt` 时 |
|---|---|
| `action` | 取消动作，回 `action_result`，状态为 `cancelled` |
| `turn_done` | 忽略，保留当前轮 |
| `annotation`、`intent` | 忽略，无回执 |
| `workspace_call` | 拒绝调用，回带错误的 `workspace_result` |

`annotation`、`intent`、`workspace_call` 必须带序号。新模型也应给每条 `action` 和 `turn_done` 带上序号。
为兼容旧模型，网关起初接受后两类消息省略序号，期间无法识别跨中断到达的旧消息。
一旦网关发出 `mode_change` 或 `budget` 中断，本会话后续缺少序号的动作会被取消，缺少序号的 `turn_done` 会被忽略。
旧网关若未提供 `interrupt_id`，沿用 `0`。

### 实时协作

协作扩展沿用 v1。接入时先区分两条连接，同名消息的字段可能不同。

| 方向 | 协作消息 |
|---|---|
| 网关 → 模型 | `preferences`、`interrupt`、`resume_budget` |
| 模型 → 网关 | `annotation`、`intent`、`token_usage` |
| 网关 → 客户端 | `preferences`、`annotation`、`caption_style`、`cancel`、`usage`、`token_usage`、`budget_notice`、`text_accepted`、`audio_route_ack`、可带 `note` 的 `error` |
| 客户端 → 网关 | `user_text` 中的协作命令、独立的 `stop`、`continue_budget`、`audio_route` |

客户端可给 `user_text` 附加 `receipt`（u64）。网关接受后回送同号的 `text_accepted`，仅表示已接收输入。不要用它判断操作成功或批准动作。

#### 教学模式与模型速度

网关通过 `ModelInput::Preferences` 向模型下发两项会话偏好。默认值为 `teaching: false`、`model_speed: "balanced"`。
启动时仅在有非默认值时发送。模型无需等待或回复这条消息。

```json
{"type":"preferences","teaching":true,"model_speed":"thorough"}
```

- **教学模式**下只讲解和标注。网关拦截桌面动作，返回 `action_result.status = "blocked"`，工作目录调用也会收到带错误的 `workspace_result`。即使只发了标注，结束本轮时也要发 `turn_done`。
- **模型速度**可选 `fast`（快速）、`balanced`（均衡）、`thorough`（深入）。Python 桥接分别尝试低推理强度、保留原配置、尝试高推理强度。具体效果取决于后端。鼠标和键盘的操作节奏由客户端的 `action_speed` 单独控制。

用户可单独输入 `/teach` 开启教学，输入 `/act` 退出教学并沿用当前权限，或用 `/speed fast`、`/speed balanced`、`/speed thorough` 调整速度。
如果教学状态改变，或当时正在说话、处理任务、执行动作、等待确认、播放语音或调用工具，网关先发 `reason: "mode_change"` 的 `interrupt`。
模型应停止旧任务，按新偏好处理下一轮。

模式命令对应的 `preferences` 成功进入模型输入队列后，网关向客户端依次发送同样字段的 `GatewayMsg::Preferences`、最终 `assistant_text` 和 `turn_done`。
客户端将确认转成同名的 `Event::Preferences` 交给 App。该事件确认网关已接受设置，模型实际采用的推理强度仍取决于后端。
预算暂停期间，客户端仍会转发先前命令的确认，App 更新显示并保持暂停。此时发送的新模式命令会被丢弃。
初始握手和 `/clear` 都不会触发这条确认。`/clear` 只清除标注，保留任务和待处理的审批。语音转写不会切换模式。

键入完整指令“清除标注”或 `clear annotations` 与 `/clear` 使用相同的处理路径。直连语音在完整转写后处理清标注和字幕配色，网关不会为这些指令额外请求视觉推理。开口时已触发的打断仍然有效。

字幕配色单独使用 `caption_style`，仅影响普通字幕。用户键入 `/caption #FFFFFF #1A2434` 时，网关向客户端发送 `{"type":"caption_style","text_color":[255,255,255],"background":[26,36,52]}`。`/caption reset` 将两个字段都设为 `null`。刚结束的语音若最终转写为完整的自然语言配色请求，也可能触发 `mode_change` 中断，不会更改权限或确认教学模式。

#### 直连任务控制

直连网关对键入文字和最终转写按整句识别。疑问、否定、引用、条件和带目标的操作都不能单凭关键词触发控制，例如“继续？”“不要暂停”“点击暂停按钮”。外部 WebSocket 服务自行解释收到的普通输入。

| 示例 | 直连行为 |
|---|---|
| “暂停”“停一下”“等我一下”、`hold on` | 有可保留的非敏感任务时，发以“任务已暂停。”开头的 `error` 和 `turn_done`。主动暂停不产生 `model_failed` |
| “继续执行”“接着刚才的做”、`keep going` | 仅在同一连接有暂停任务时恢复。等待新画面，重新判断剩余工作，不沿用旧坐标或批准，不追加预算 |
| “停手”“取消任务”“算了”、`stop` | 放弃旧任务。再次说“继续”不能重启它。已执行的操作无法撤销 |
| “做到哪一步了？” | 本地汇总成功回执和结果未知的步数。任务进行中且没有待处理语音时，键入查询不打断在途动作或审批，也不结束本轮 |
| “顺便问一下，这个按钮是干什么的？” | 任务中途单独按只读问题处理，不把原任务交给这次问答。答完后保留可恢复的原任务，等用户明确继续 |

开口查进度仍可能触发插话。若原任务已经暂停、上一步结果不明或需审查，报告后等待用户确认。结果明确且可继续时，按原步数从新画面判断。预算暂停另走 [`continue_budget`](#暂停与续跑)。

#### 暂停任务摘要 TaskNote

直连任务暂停时，网关可在发给客户端的 `error` 中附加 `note`。这要求已协商 `strict_frame`，进度中只有点击或滚动、至少一步成功，没有未知结果、待批或在途操作。教学、敏感内容、固定坐标或经过审批的点击都会排除摘要。客户端将带摘要的暂停转为 App 事件 `paused_task`，保留 `message` 和 `note`。普通错误仍走 `error`。外部模型不能提供此摘要。

- `note.lines` 是按原目标、后续修正排列的 u64 索引，由 `TaskNote::index` 对去除首尾空白的文本计算。仅用于查找本连接已有的最终用户发言，不含原文、截图、模型回复、动作或授权。
- `note.done` 是成功操作的回执数（u32），可能含翻页，不能当成完成项数或验收结果。App、客户端和网关版本一致且处于正式操作模式时，App 只接受能按顺序找回的 1–4 条发言，还要核对本地回执和暂停状态。缺少 `note` 时不能从聊天记录猜测任务。
- “保留进度并结束”把原目标、修正和待核实的步数放入可编辑的本地草稿。用户须核对后在新会话重新发送。新请求需重新看图、重新审批，不能自动重放。

#### 直连单步回复与同屏勾选

- 直连 Chat Completions 的单步 JSON 在没有动作时可省略 `intent` 或返回 `"intent": null`。有可执行动作时，显式的空值会使本步被拒绝。直连和配套 Python 桥接在教学时优先使用正文，正文留空时会提取经过校验的标注文字，忽略清除指令并去掉重复内容。
- 直连看图按请求用途协商结构化输出，模型名和别名使用相同逻辑。没有可调用工具时首个视觉请求带 `response_format={"type":"json_object"}`，不另发探测请求。只有 HTTP 400 或 422 明确拒绝该选项时才移除它，保持原图和任务不变。回退成功后，本次连接的后续请求省略该选项。单独的语音转写和简笔画请求不受影响。
- 服务对一次请求报告的词元用量会计入预算，重试前须通过额度和中断检查。普通请求失败、超时、限流和不完整的 HTTP 回复不会触发参数回退。仅在允许重新观察的普通步骤中，若工具请求明确以输出长度上限结束，且既没有正文也没有工具调用，网关可以取新画面重试一次。只读文件工具参数错误时，只能重新请求同一工具一次，纠正时不发送截图。有可用工具时，直连请求使用 `tools`。工具列表包含可用于回答或澄清的 `finish_task` 时，优先使用 `tool_choice="required"` 和 `parallel_tool_calls=false`，允许模型选择不操作。服务明确拒绝该参数组合时，改用相同工具列表和 `tool_choice="auto"`。没有 `finish_task` 的工具请求直接使用 `auto`。仅接受当前步骤声明的一个函数调用。伴随调用的简短说明被丢弃，并行调用和与结构化动作混合的回复被拒绝。若 HTTP 400 或 422 明确表示不支持工具，网关改用同一组参数约束的 JSON 提案。工具名、参数、用户授权和动作策略仍须通过检查。若原生桌面工具以本地语言给出可识别的敏感操作标签，网关只允许转换为对应的强制审批类别，无法据此获得免审。工作区执行结果只在当前任务中使用，模型的纯文字结论只作为最终答复显示。
- 收到完整回复但本步格式不合规时，网关会丢弃整条提案。对于非敏感、无需确认且没有不确定执行结果的任务，若动作的 `intent` 明确为空，或点击附带的圈选或高亮只给出一个角，网关可等新画面再判断一次。其他格式错误仅在已成功执行普通点击的连续任务，或协商了 `strict_frame` 的 Mac 快速或均衡模式下的独立浏览首步，才可能触发这次重看。教学、使用历史画面回答和需要审批的任务不会因此重问。两次用量分别计入预算，第二次仍失败时暂停。重看不会继承旧坐标、文字或审批，动作仍须通过本地校验。
- GLM-5.3-Flash 把推理和输出计入同一次生成，快速、均衡和深入的单次生成上限分别为 2048、4096 和 8192 个词元。
- 在协商了 `strict_frame` 的 Mac 直连会话中，GLM-5.3-Flash 可对明确要求勾选多项的普通列表，一次返回同屏候选编号。网关把 `empty_boxes` 作为本帧局部的 `[编号, x, y]` 列表交给模型，通常只接受 `{"check":[1,3]}`，编号从 1 起、严格递增、不超过本帧候选数（最多 12 项）。当用户明确要求跨页且本机识别到唯一可用的下一页按钮并提供 `next_page_available: true` 时，模型还可用 `{"check":[1,3],"next_page":true}` 表示这些编号已覆盖本页所有匹配项，完成并核对后再翻一页。带 `next_page` 的格式允许空的 `text` 占位，不接受其他文字、坐标、混合动作或下一页的候选。这个格式只用于内置直连后端，外部 WebSocket 模型仍使用原协议。
- 网关每次只发送一个普通左键单击，逐项执行安全检查并计入步数。前一项必须有匹配的 `done`、动作后的帧序号和可核对的新画面。收到回执后至少留出 100 毫秒，并等变化后的画面稳定。每步限时 6 秒，整组时限按所选项数乘以 6 秒计算。遇到审批、中断、意外状态变化或无法核验时丢弃剩余候选。可选翻页要重新核对本页选中状态、页码和控件。保存和最终结果由模型另行判断。
- 严格勾选排队等待发送时仍可撤销。停手或改口会撤回尚未交给传输层的点击，已发送的点击以客户端回执为准。遇到采集失败或点击需要先激活其他窗口时，Mac 客户端会拒绝旧坐标并要求重新采集。
- 直连模型随动作返回的简短提示用 `assistant_text.is_final = false` 表示进度。新提示或最终答复可覆盖它。暂停期间不保留这类提示。客户端回传 `action_result` 时会设置帧序号下限。满足下限的截图必须在动作结束后开始采集。

#### Mac 提前动作

macOS 本机听写接收 16 kHz 单声道有符号小端 PCM，按句发送可替换的 `user_transcript`。听写中的临时标注只在当前画面上提示位置，不能作为动作依据。说话时关麦、停手和打字打断会丢弃未完语音。配置见 [Mac 本机听写](app.md#mac-本机听写)。

以下 `[gateway]` 开关彼此独立，默认均关闭。三项都需要 Mac 本机听写、直连 GLM-5.3-Flash、快速或均衡模式、没有常驻指令，且没有正在执行或待恢复的任务。

| 配置和命令行 | 说完前允许的行为 |
|---|---|
| `speech_prefetch` / `--speech-prefetch` | 可向接口预发整理后的临时请求和一张当前画面，每段话最多预取一次。可能产生费用。候选动作要等最终转写、目标和画面匹配后再检查 |
| `early_scroll` / `--early-scroll` | 单次滚动口令稳定至少 180 毫秒，可在画面中心向上或向下滚动 3 格。后续只读问题限于页码和标题 |
| `early_navigation` / `--early-navigation` | 首步稳定至少 300 毫秒，可打开指定系统应用、切到上一个或下一个标签页，或单击本机识字唯一定位的“预览”“详情”“上一页”“下一页”等限定标签 |

两个提前动作开关还要求已协商 `strict_frame`、开启说话打断、退出教学和只读指导。**每段话合计最多提前发一个动作**。当前画面须与候选画面一致且到达未满 1.5 秒。需确认的提案直接拦截。改口、停手或语音结束会撤销尚未发出的候选，已执行的动作不会回滚。

已发出的首步要同时等最终转写和匹配的 `done`（无错误且带更新的 `after_frame_seq`），两者可先后到达。改口、低置信度或结果不明时停手，不重发首步。核对成功后只在动作后的新画面上处理明确的剩余请求。导航后续操作仍逐步检查，临时字幕不能触发第二步、拖动或文本输入。

#### 画面回顾与隐私

`visual_recall` / `--visual-recall` 默认关闭。Mac 直连 GLM-5.3-Flash 协商 `strict_frame` 后可独立启用，键入提问也可用。关闭时，画面变化分析仅保留局部统计和变化提示。开启后，网关还会在本会话内存中采样 JPEG，空闲时也可采样。离开当前视图后，历史候选最多 6 张，合计容量上限 8 MiB，只查找最近 12 秒内的画面，优先选择短暂弹窗。

只有完整的只读回顾问题（如“刚才那个弹窗写了什么？”）才可取图。候选缺失、本机 OCR 失败、无文字、结果截断或检出敏感文字、`@` 时，不发送历史图。通过后，所选直连接口会依次收到**至多一张历史图和一张当前图**。筛查可能漏判，整张画面仍可能含隐私，服务也可能转发上游。会话录制由 `--record` 单独控制。

回顾仅接受经过检查的文字回答，拒绝动作和标注。旧图不能证明当前状态或授予权限。停手、重置对话、文本输入动作、预算中断或画面尺寸变化、时间戳倒退等都会重置采样历史。

#### 直连长任务的滚动审查

直连默认每轮 64 个动作。Mac 直连 GLM-5.3-Flash 在 `strict_frame`、快速或均衡模式下，可为独立、非敏感、无常驻指令的任务逐段续跑。每次到达上限时，网关最多自动增加 64 步，段内每步仍检查。时长和词元预算、用户打断与安全策略始终有效。

- **共同条件**。按动作 ID 核对无错误的 `done` 和递增的 `after_frame_seq`，再检查下一次决策真正使用的新画面。重复采集同一画面只能维持时效，不能累计进度。跨段回到旧画面、回执不符、审批或中断会使自动续跑失效。若模型把图片名称写进浏览意图，网关可丢弃整条提案，在新图上重问一次，两次用量都计入预算。
- **浏览与勾选**。浏览每段至少识别出 8 次新页面布局，连续 8 步没有新布局即失去续跑资格。普通勾选每段须有实际选择和不同点击位置，仅翻页不够。仅用户明确要求的本地草稿可作为最后一次保存操作，保存后不再自动输入。
- **跨过 192 步**。从第 193 步起，浏览和勾选都要有连续的本机视觉证据，包括上述新布局要求。此前每段至少 48 步有实质变化，段末一步也须有变化。严格审查期间连续两步变化微弱即失效。勾选还须验证选中行附近的变化，缺少这类视觉证据的列表最多续两段。
- **混合任务**。从切换窗口、搜索、填写或格式操作等步骤起就执行严格审查，每步须有实质变化。快捷键须与用途匹配。输入只允许用户原话中与查找或填写指令绑定的带引号短文本，须先确认相应字段刚获得焦点，再核验同一区域的变化。焦点只用一次，不能据此提交或执行任意命令。

另有独立的**明确浏览序列**，可解析 2–192 步，仍受上述逐段审查。首步由模型和本机共同核对，以后逐步从新画面定位。翻页核对文档标题和相邻页码，滚动核对至少两行正文共同移动。每步验证限时 5 秒，计划按步数分配时间，最长 600 秒。插话时冻结余下步骤，只有匹配的局部改口可修改已确认步骤之后的内容。

#### 控制消息投递失败

网关向模型队列写入控制消息或裁剪图时最多等待 250 毫秒。队列已关闭或入队超时，网关向客户端发
`{"type":"cancel","action_ids":[],"reason":"model_unavailable"}` 和 `error`，向 App 报告 `model_failed`，然后结束会话。
偏好投递失败时不会确认切换，`resume_budget` 投递失败时不会追加额度或报告已恢复。继续操作前需重新连接。

#### 屏幕标注 `annotation`

标注只在客户端叠加层绘制，不移动鼠标、不注入按键，也没有 `action_result`。
例如在 1280 × 720 的视频上圈出“保存”，再添加文字提示。下面是模型发给网关的四个独立示例，后两条分别清除单个标注和全部标注。

```json
{"type":"annotation","after_interrupt":1,"annotation":{"kind":"circle","id":"save","points":[{"x":940,"y":610},{"x":1040,"y":656}],"color":"#3488FF","ttl_ms":5000}}
{"type":"annotation","after_interrupt":1,"annotation":{"kind":"note","id":"tip","points":[{"x":940,"y":560}],"text":"点击这里保存","ttl_ms":5000}}
{"type":"annotation","after_interrupt":1,"annotation":{"kind":"clear","id":"save"}}
{"type":"annotation","after_interrupt":1,"annotation":{"kind":"clear"}}
```

每个点是含整数 `x`、`y` 的对象，如 `{"x":940,"y":610}`。画面尺寸取自 `session_start.stream.geometry.stream`，左上角为原点。
要求 `0 ≤ x < width`、`0 ≤ y < height`。裁剪图坐标和归一化坐标须先换算成视频帧像素。

| `annotation.kind` | `points` 个数 | 含义 |
|---|---:|---|
| `point` | 1 | 指示位置 |
| `note` | 1 | 文字锚点，`text` 去掉首尾空白后须有内容 |
| `circle`、`highlight` | 2 | 圈选或高亮区域的两个对角点 |
| `arrow` | 2 | 起点、箭头终点 |
| `draw` | 2–128 | 按顺序连接的笔迹 |
| `clear` | 0 | 省略 `points` 或传空数组 |

- `id` 最多 64 个 UTF-8 字节，禁止控制字符。非空同名标注会替换旧标注。`clear` 省略 `id` 或传空串时清除全部。
- `text` 最多 256 个 Unicode 字符，控制字符只允许换行符 `\n`。`color` 可省略或留空，指定颜色时用 `#RRGGBB`。
- `ttl_ms` 取 0 到 3,600,000 的整数。省略或填 0 表示不按时间自动清除。叠加层最多保留 32 条，超过时移除最早的一条。
- 网关按会话每秒最多转发 32 条标注，丢弃越界、格式错误、序号不符或超限的标注。转发时只保留 `type` 和 `annotation`，客户端再次校验坐标并映射到屏幕。建议同时发送简短的文字说明，方便未开启叠加层的用户。

#### 动作意图 `intent`

模型可先发一条 `intent`，紧接着发送对应的 `action`。网关按接收顺序处理，两条消息沿用同一个中断序号。

```json
{"type":"intent","intent":"send_message","after_interrupt":2}
{"type":"action","action_id":"send-1","action":{"type":"click","at":{"x":990,"y":632}},"frame_seq":58,"after_interrupt":2}
```

意图使用简短标签，如 `send_message`、`submit_form`、`purchase`、`permanent_delete`、`share`、`sensitive_input`。
网关忽略超过 128 个 UTF-8 字节的标签。提示仅用于下一次语义检查。移动鼠标、松开鼠标按钮、滚动或等待也会消耗提示，但不会因此等待确认。
网关还会参考用户输入、最终转写和动作内容。风险提示只能把原本放行的动作改为请求确认，不能替用户批准、取消已有风险或放宽拦截规则。
`intent` 本身没有回执，确认结果随对应动作的 `action_result` 返回。

#### 用量上报与预算

网关按会话分别设置时长和词元预算。`[gateway]` 中的 `budget_minutes` 取 0 到 1440 分钟，`budget_tokens` 取 0 到 1,000,000,000 个词元。
两项默认均为 0，各自表示不限。**任一启用的预算达到或超过上限，网关就暂停会话。**

模型服务收到供应商报告的用量后，在发出相应动作前向网关发送一次 `token_usage`。`tokens` 只填**单次请求的增量**，取正整数。
一个任务有多次请求时分别上报。此消息无需 `after_interrupt`。

```json
{"type":"token_usage","tokens":26}
```

供应商未报告用量时省略此消息。网关无法统计缺失的用量，也不会根据时间或文本长度估算。最后一次请求可能超出剩余额度，词元预算无法保证费用上限。

网关向客户端发送**会话累计量**。假设已用 79 个词元，收到上例的 26 后，累计值为 105。
客户端按最新值覆盖显示，暂停状态只看 `usage.paused`。客户端以 JSON 模式运行时，向桌面应用转发 `usage` 和 `token_usage` 同名事件。

```json
{"type":"token_usage","tokens":105,"budget_tokens":100}
{"type":"cancel","action_ids":[],"reason":"budget"}
{"type":"usage","elapsed_s":12,"budget_s":60,"actions":3,"paused":true}
```

| 字段 | 含义 |
|---|---|
| `token_usage.tokens`、`budget_tokens` | 会话累计上报量和当前词元上限。配置词元预算时，初始累计值为 0。上限为 0 表示不限 |
| `usage.elapsed_s`、`budget_s` | 已连接秒数和当前时长上限，计入空闲时间，扣除预算暂停时间。上限为 0 表示不限 |
| `usage.actions` | 网关已下发给客户端的桌面动作总数，执行失败的也计入 |
| `usage.paused` | `true` 表示会话已暂停，等待用户决定是否继续 |

网关启用应用事件输出（`--json`）或任一预算时，连接建立后发送 `usage`，运行中约每 5 秒更新一次，暂停和恢复时立即更新。

可选的 `gateway.budget_checkpoints` 默认关闭。开启后，时长和词元按各自的初始上限每 10% 提醒一次，首次达到一半时分别暂停确认。不限的项目不参与。一次跨过多档只报最高档，触发暂停时不另发提醒。

```json
{"type":"budget_notice","tokens":true,"percent":30}
```

`budget_notice.tokens` 是布尔值，`true` 表示词元，`false` 表示时长。`percent` 表示已达到的百分比。提醒本身不暂停会话。

#### 暂停与续跑

1. 网关先向客户端发送 `cancel`，再向模型发送 `interrupt`，并清空旧画面和裁剪缓存。即使用户刚批准了动作，网关也会在下发前复查预算。模型收到中断后停止生成，丢弃未执行的动作，保留可安全恢复的进度。

   ```json
   {"type":"interrupt","ts_us":12000000,"reason":"budget","interrupt_id":3,"audio_epoch":8}
   ```

2. 暂停期间连接保持打开。客户端暂停截屏、关麦、停止播放并撤销待确认项。网关仍处理 `ping`、`stop`、`action_result`、`continue_budget` 和已协商的 `audio_route`。整句停手口令按 `stop` 处理，其余普通输入和媒体丢弃。模型的动作、工具调用、标注、临时文字和音频也会被丢弃，不会排队补发。

   - **迟到的用量**仍按增量累计。网关把新的 `token_usage` 总数发给客户端，暂停状态保持不变。即使原轮已结束或用户已停手，已发生的用量仍要上报。
   - **最终文字最多放行一条**。默认只有暂停时词元已用尽且本轮仍在进行，网关才将第一条 `is_final: true` 的 `text` 转为 `assistant_text`。仅因时长暂停时不放行，迟到的词元报告也不会开启这条例外。
   - **本轮结束以匹配的 `turn_done` 为准**。`after_interrupt` 必须等于**暂停前**的序号。网关转发匹配的 `turn_done`，停止接收该轮文字并取消续跑。序号不符或缺失时忽略。用户发送 `stop` 后，网关丢弃该轮后续文字和结束通知，也不再续跑。以上消息都不会解除暂停。

   启用可选的 `budget_checkpoints` 后，当前网关在词元用到一半触发暂停时也允许上述一条最终文字。仅时长过半时仍会丢弃文字。

   例如，本次预算中断的 `interrupt_id` 为 3。若同一次回复的用量先到，以下两条在途消息仍可结束序号为 2 的旧轮。v1 的 `text` 没有序号，模型须先发最终文字，再发匹配的 `turn_done`。

   ```json
   {"type":"text","text":"保存按钮在右下角。","is_final":true}
   {"type":"turn_done","after_interrupt":2}
   ```

3. 用户在桌面应用选择继续或在终端输入 `/continue-budget`，客户端向网关发送独立控制消息。普通 `user_text` 和模型输出不能恢复会话。

   ```json
   {"type":"continue_budget"}
   ```

4. 只有暂停前仍在处理、且暂停期间未结束也未被用户停止的任务，网关才先向模型发送 `resume_budget`。上例中若已收到匹配的 `turn_done`，网关跳过这一步，恢复后等待新输入。

   ```json
   {"type":"resume_budget","audio_epoch":9}
   ```

5. 每次暂停只接受一次继续请求。只有已用尽的项目才会上调上限，新上限为**恢复时的累计用量加原配置额度**。半程暂停时若两项均未用尽，继续后上限不变。上例中若暂停后又上报 3 个词元，恢复时累计为 108，新上限为 208，时长上限仍为 60 秒。

   ```json
   {"type":"token_usage","tokens":108,"budget_tokens":208}
   {"type":"usage","elapsed_s":12,"budget_s":60,"actions":3,"paused":false}
   ```

客户端发出 `continue_budget` 并收到 `usage.paused: false` 后才恢复截屏，补发新帧。普通继续保持静音。用户明确选择语音继续时，App 在确认恢复并复查权限后另发 `{"type":"listen","on":true}` 给客户端。
模型收到 `resume_budget` 后先等新画面，检查已下发动作的实际效果，再决定下一步。不要重放旧动作或复用旧裁剪。
沿用最近的中断序号，本例为 `after_interrupt: 3`。若没有可恢复的任务，直接发 `turn_done`。
Python 模板通过 `Session.on_resume_budget()` 处理续跑，默认实现结束本轮。

### 升级（escalate）

快执行器拿不准、卡住了，或者任务需要先做规划时，可以发 `escalate`，把局面交给更慢更强的推理端（"慢大脑"）或者人。
网关会记录下来（录制里的 `escalate` 事件），转给客户端显示，训练导出时作为上下文事件。
网关**不会**因此暂停或取消任何东西：要等慢大脑接手，模型自己停止输出动作、发 `turn_done` 即可。
慢大脑怎么接入（比如由它通过 `user_text` 或单独的通道下发新指令）留给部署方决定，协议只预留这个入口。

### 高清裁剪（zoom-in crop）

视频流默认缩到长边 1280，4K 屏上的小图标只剩几个像素。需要精确定位时，模型可以发
`request_crop`，`rect` 用**视频帧像素**表示想放大的区域。客户端从**最新一次原始截屏**里按 1:1 物理像素切出这块
（超过 `--crop-max-edge`，默认 1280，才会等比缩小，缩小比例写在 `scale` 里），回一条 `crop` 加一张 JPEG。

- `rect` / `screen_rect`：实际覆盖的视频帧区域 / 物理屏幕区域（越界部分会被裁掉）；
- `frame_seq`：和这张裁剪内容相同的那一帧视频；屏幕在发出那一帧后又变了的话为空；
- `changed_since_request`：请求里的 `frame_seq` 之后屏幕是否发生过大面积突变（变了的话，裁到的已经是新画面）。

之后的 action 可以带 `"crop":"c1"`，坐标直接用这张裁剪图上的像素。客户端会直接换算成物理屏幕像素，
不经过视频帧那一层取整，所以 4K 屏上也能点到单个像素。网关会检查这些点都在裁剪图范围内，超出范围的回 `blocked`。
安全检查和录制用的是换算回视频帧坐标后的动作。每个会话保留最近 32 张裁剪。

## 4. 动作 (`action`)

所有坐标都是**视频帧像素坐标**（就是模型看到的那张图，左上角为原点），客户端会自己换算回物理屏幕坐标。

```jsonc
{"type":"click","at":{"x":100,"y":200},"button":"left","count":1,"modifiers":["shift"]}  // at 可省略 = 当前光标处；count 1/2/3
{"type":"mouse_move","to":{"x":100,"y":200}}
{"type":"mouse_down","button":"left"}
{"type":"mouse_up","button":"left"}
{"type":"drag","from":{"x":1,"y":2},"to":{"x":3,"y":4},"modifiers":[]}
{"type":"scroll","at":{"x":100,"y":200},"direction":"down","amount":3}      // 滚轮格数
{"type":"type_text","text":"hello"}
{"type":"key","combo":"ctrl+s","repeat":1}     // 也支持 Return、cmd+shift+t、alt+Tab、F5 …
{"type":"hold_key","combo":"shift","duration_ms":500}
{"type":"wait","duration_ms":300}
```

动作在客户端**严格按顺序**执行。可以连发多个（不用等上一个的结果），
但要知道：一旦发生 `interrupt`，队列里还没执行的都会变成 `cancelled`。

**过期帧防误点**：请尽量给每个 action 带上 `frame_seq`。客户端每次轮到执行一个动作时，
都会检查：从 `frame_seq` 那一帧之后，屏幕有没有出现过一次大面积突变（默认 ≥30% 的画面同时变化，
客户端 `--stale-threshold` 可调，0 为关闭）。有的话，这个动作不执行，回 `stale`。
`wait` 和不带 `frame_seq` 的动作不受这条检查。

Mac 客户端可在 `hello` 中声明 `"strict_frame":true`。网关在平台为 `macos`、启用语义安全检查、无常驻指令且使用直连模式时通过 `welcome` 回传 `true`，与模型名称无关。省略字段默认为关闭。网关可对格式重看后的替代动作、同屏勾选、导航、提前动作及长任务中的单个动作标记 `strict_frame: true`。客户端要求有效的 `frame_seq` 且不允许裁剪坐标，执行前复核局部变化，失效时回 `stale`。这项保护独立于大面积变化阈值。各项提前动作和连续执行功能仍须分别满足其启用条件。

`launch_app` 仅供网关内置直连模式向 Mac 客户端下发。两种用法均要求严格画面检查，均不接受文档、网址、启动参数、路径、坐标或额外字段。外部模型不能提议启动应用，动作 ID 本身不能授予权限。

- 完整指令需要客户端在 `hello` 中声明 `"app_lookup":true`，省略时默认关闭。网关核对本轮键入或最终转写中明确指定的目标，首步可发一次 `{"type":"launch_app","app":{"installed":"Calendar"}}` 或 `{"type":"launch_app","app":"default_browser"}`。客户端按本机应用名称或 Bundle ID 查找唯一匹配，或通过系统的 HTTPS 处理程序确定默认浏览器。真实执行时须核对前台应用包路径。只有收到匹配的成功回执和操作后的新画面，才继续处理剩余请求。若未安装指定名称且本轮允许网页查询，网关根据同一动作 ID 和后续帧下限在本机发出一次默认浏览器启动请求。明确限定使用本机应用、同名冲突、用户接管或没有回执时无法转用浏览器。按名称启动不依赖像素坐标，客户端保留帧序号、提交时间、用户接管和大幅变化检查，允许轻微像素变化。启动前帧失效且确认指令未发送时最多刷新一次。模型无权指定安装路径或启动参数。浏览器刚切到前台时，网关暂不提供文字输入。点击或按键须有完成回执，焦点检查也可通过可输入的控件类型让模型继续。
- [提前导航](#mac-提前动作)仍使用 `{"type":"launch_app","app":"calculator"}` 这类固定系统目标。临时转写只可使用 `text_edit`、`calculator`、`freeform`、`preview`、`notes`、`safari`、`finder`。

`edit_document` 只用于 Mac 本机直连的前台文稿操作。真实客户端需先声明 `inspect_focus` 和 `inspect_document`，启用真实屏幕、真实操作、应用查找和严格检查。仅网关可发起 `inspect_document`，参数为空对象或包含用户明确给出的文件名 `name`。客户端仅返回 `ready` 布尔值，本地保留短期窗口和内容凭据。不会将辅助功能返回的文稿原文或路径添加到模型输入。

模型可在授权后提议 `edit_document`，包含 `operation`（`append_line`、`prepend_line` 或 `replace`）、唯一原文 `anchor` 和新文字 `text`。客户端按相同前台窗口、文件、完整内容和 UTF-16 选区校验。定位允许未改动的上下文中连续半角空格数量不同，歧义、正文差异和换行差异都会导致拒绝。编辑成功回执要求本机先比对全文。用户要求保存且已收到匹配的新帧回执时，`save_document` 由网关本地调度，发送受保护的单次 `cmd+s`。客户端再次检查文稿，确认编辑器的 `AXEdited` 标记已清除。文稿凭据随中断、回合结束或超时失效。外部 WebSocket 模型不能直接调用这些功能。

## 5. 安全

网关在下发动作前检查安全策略（`SafetyPolicy`，可用 TOML 配置），并根据当前会话和用户请求限制操作。

| 最终判定 | 网关处理 |
|---|---|
| `allow` | 按队列顺序下发 |
| `confirm` | 发 `confirm_action` 并等待用户决定，后续动作排队。用户拒绝时该动作回 `blocked`，后续队列回 `cancelled` |
| `block` | 不执行，回 `blocked`，原因写在 `error` 中 |

- **只读指导**。网关从键入的请求和最终转写识别 `/guide`、“教我”“只告诉我”“不要操作”等表达。命中时本轮按教学模式限制桌面动作和工作目录工具，不改变会话的 `teaching` 设置。明确委托后紧跟的“然后只告诉我结果”仅限制汇报内容。要求全程只读时使用 `/teach`。
- **纯数字答复**。直连 GLM-5.3-Flash 在未执行动作的非敏感只读问答中，如果用户要求数字或编号，网关也接受 1 到 32 位的纯 ASCII 数字。答复按原样显示，保留前导零，不会解释成坐标、操作或批准。
- **语音输入**。用户说话时，网关拒绝工作目录调用，外部模型只能请求 `mouse_move`、`mouse_up`、`wait`。直连网关可按 [Mac 提前动作](#mac-提前动作)的条件另行派发一个本机动作。其余安全检查仍适用。
- **动作格式**。`click.count` 只能为 1、2 或 3。点击和拖动的 `modifiers` 只允许修饰键。`key` 和 `hold_key` 的 `combo` 最多含一个非修饰键。默认策略还拦截越界坐标、每秒超过 40 个的动作和 `ctrl+alt+delete` 等快捷键。
- **风险确认**。用户在任务中途纠正要求时，保留已识别的提交、分享、付款、删除和敏感输入等风险。键入 `/new` 或 `/reset` 开始新任务时重新判断。迟到的最终转写只能增加风险，不能清除已有风险或待检查的 `intent`。带修饰键的点击、连击和敏感场景中的粘贴也受检查。

## 6. 延迟建议

- 一 decode 出 action 就立刻发，不要攒到一轮结束。网关会统计 `speech_end → 第一个 action` 的延迟（会话结束时写进日志和录制的 `meta.json`）。
- 帧来得比你处理得快时直接用最新帧，不要排队。
- 收到 `interrupt` 后立刻停止生成，之后的 action 会被视为新一轮，`after_interrupt` 要换成新的 id。

## 可选的客户端工作目录工具

未在客户端明确指定工作目录时，不发送这些消息。直连从客户端声明的工具中选择 `ls`、`find`、`grep`、`read`、`write`、`edit`，不提供 shell。App 的授权只适用于一次会话。文件写入和编辑须本地确认。工具由被控端实现，网关负责转发和中断，模型服务器不访问本机文件。客户端发送 hello 后，网关把声明转给模型。开启时三端均需支持这组扩展。

```json
{"type":"workspace_tools","tools":["read","ls","grep","find"]}
{"type":"workspace_call","req_id":"tool-1","after_interrupt":0,"name":"read","args":{"path":"summary.txt"}}
{"type":"workspace_result","req_id":"tool-1","result":{"text":"hello","next_offset":5,"truncated":false}}
```

本机应用查找返回精确的未安装回执，且原始指令已允许公开网页查询时，网关在确认默认浏览器启动后可先用 `Cmd+L` 定位地址栏。必须等到成功回执和新画面才能继续。此时只提供不带输入参数的 `type_service_name` 和可结束任务的 `finish_task`。前者只能输入从用户本轮指令中重新核对的服务名称，不能自选网址或自动提交。确认该次输入后，在新画面上仅提供 `press_key` 与 `finish_task`。此时键盘工具只能请求一次 Return，不能追加内容或指定其他按键。提交继续单独审核，不享受字面搜索的免审条件。服务名查询的成功回执只能证明已提交。若还有后续操作，模型紧接着就返回结论时，网关可丢弃该答复，在新画面上重新核对一次。该检查不重放提交，也不强制执行点击。

Mac 网关取得明确授权的服务名查询提交回执后，会在模型看图时并行检查当前画面的文字。仅对唯一、高置信度匹配用户所说名称的文字区域进行位置核对。识别文本不会交给模型。普通单击的落点在区域外时，丢弃提议并最多重新观察一次。纠正后的点击必须有新画面的匹配证据，不能修正坐标或跳过审核。模型提议点击时若本帧识别还在运行，先丢弃坐标并重新观察一次。已完成的识别没有匹配或有多个候选时，首次提议保留原有点击校验。纠正时若没有执行点击，不能将前一页的内容作为目标页面的结果。

当单击得到有效回执、只读焦点检查确认搜索框（或在聚焦搜索框后确认单行文本框）、模型以查询意图输入用户原文中的非敏感短文本，并且输入有成功回执时，下一次决策可申请一次单独审核的 Return、等待实时结果或结束。没有自动提交，不把坐标点击转换成按键。等待后恢复正常工具。普通输入框、多行控件和未确认的输入不适用。

Mac 本机客户端还可在 `workspace_tools` 通道声明 `inspect_focus`。仅在真实屏幕、真实操作、回环连接、直连和严格画面检查生效时可用。它接受空参数并且只返回控件类别 `role`，无需工作区目录。未知类别按 `unknown` 处理，结果只供下一帧参考。上次单击已经确认且画面发生变化时，如果模型再次请求在相同位置单击，网关可以先丢弃该提议，查询一次焦点类别，再基于新画面决策。此能力不提供网页 DOM、控件文本或键盘输入权限。

模型调用单击和输入工具时，网关通过参数枚举列出常用动作和须审核的意图类别。旧格式的意图继续按原规则解析并审核。读取焦点后，下一次观察包含工具返回的控件类别和 `focus_check`，说明该角色是否可编辑、检查是否发送过输入。正常的只读检查不会被标成提议失败。该记录不能代替当前画面或输入权限。

网关与客户端共享组合键解析规则。无法识别的键名和包含多个主键的组合不会作为快捷键下发。结束工具的文字字段若包含嵌套动作或工具调用，网关会拒绝该提案。

直连工具提案中的可选 `remaining` 最多包含 5 条短目标。网关先剥离清单再检查工具参数，清单只作为不可信参考。工作区写入的成功回执须有 `verified=true` 和整数 `bytes`。在已有文件结果且只提供工作区证据的步骤，网关也识别单个 `action.type` 形式的 `ls`、`find`、`grep`、`read` 查询，仍须匹配当轮工具和参数定义。写入、修改和命令无法使用这个兼容格式。文件结果后的请求省略截图，`observe_screen` 只触发重新观察。工作区根目录、动作 ID、回执和权限均由本机管理。

`finish_task` 可在只含文件结果的步骤中返回最终答复或说明阻碍，不会向客户端派发操作。连续两次读取相同路径和偏移量且取得完全相同的未截断内容后，如果模型再次提出相同读取，网关会丢弃该提议，提供一次仅回复的机会。不同路径、内容发生变化、失败或分页中的查询不适用。

单击可能把界面切换到新页面。本机已授权焦点检查时，普通单击后直接提出的文字输入会先被丢弃，再读取当前控件类别。只有文本框、文本区域、搜索框或组合框允许在新画面上重新提出输入。检查结果不包含字段值，后续操作使旧焦点结果失效。若重复单击触发了检查且控件可编辑，下一次判断不提供单击动作。意图格式纠正也会在收窄工具范围前完成同一检查。对用户原文中可核对的非敏感短文本，确认焦点后，只允许再次提出同一段文字或结束。若控件不可输入，可重新定位，不会回放原提议。

较早的审批不会阻止后续已确认的普通单击触发只读焦点检查。涉及当前点击的审批和整段历史的安全限制仍然有效。较早的审批后，只有收到后续普通单击的成功回执，才可按原有规则对与用户原文字面相同的非敏感文本进行一次意图格式纠正，不能更换内容。

严格检查下，单击工具的意图标签若出现大小写或语言格式错误且符合重试条件，网关会丢弃原提议、坐标和待办，在新画面上最多再请求一次。纠正步骤只能回答或提出单次无修饰的左键单击，坐标、意图与审批仍按正常流程校验。

请求 ID 在会话中唯一，`after_interrupt` 必须和当前中断序号相同。一次只允许一个请求，操作桌面、审批和工具调用不应交叠。中断撤销未完成请求，丢弃晚到的结果。失败结果带 `error`。Python 端可通过 `session.workspace_tools` 查看已声明的工具，用 `await session.workspace_call(name, args)` 调用。桥接示例只向 director 模式的 Guide 暴露这些工具。

|名称|args|结果|
|---|---|---|
|ls|可选的目录 path|目录下的相对路径|
|find|文件名 glob pattern，可选目录 path|递归匹配的相对路径|
|grep|字面子串 pattern，可选目录 path|匹配的文件、行号和行片段|
|read|文件 path，可选 UTF-8 字节 offset|text、next_offset 和 truncated|
|write|文件 path 和完整 content|原子替换已有文件或新建，返回字节数和写后比对结果|
|edit|文件 path、唯一匹配的 old 和 new|替换一处，返回字节数和写后比对结果|
|bash、powershell|command|exit_code、stdout、stderr 和 truncated|

文件工具使用相对路径，拒绝父目录、绝对路径和符号链接。只读 UTF-8 文本，单文件上限 2 MiB。搜索每次最多检查 4096 项和 16 MiB 内容，结果带 skipped 和 truncated，截断或跳过时不能据此认定不存在。读取和命令的每个输出流上限为 16 KiB。网关还会检查写入与命令参数的文本策略。

只对可信工作目录和可信服务开启。文件内容和命令输出会发送到模型，可能含敏感信息。文件路径检查不构成对抗并发文件替换的安全沙箱。命令以客户端用户权限运行，可以访问目录外的文件和网络。执行超时为 20 秒，中断尝试停止进程，不能撤销已发生的修改，也不能保证终止脱离进程组的后台任务。不要在不可信环境启用 shell。
