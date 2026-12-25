# Kotodama 实时模型协议 (v1)

网关 `kotodama-gateway --model ws://HOST:PORT` 会为**每个客户端会话**向你的模型服务发起一条 WebSocket 连接。
模型服务支持 TLS 时用 `wss://HOST`，证书要求见 [`packaging/INSTALL.md`](../packaging/INSTALL.md#加密连接wss)。
这条连接上同时有两种帧：

| WebSocket 帧 | 内容 | 方向 |
|---|---|---|
| Text | JSON 控制消息（`ModelInput` / `ModelOutput`） | 双向 |
| Binary | 媒体包 `MediaPacket`（视频帧、麦克风音频、模型语音） | 双向 |

Rust 里的类型定义在 `crates/kotodama-proto/src/{control,media,action}.rs`，以代码为准。
最小可运行的模型端实现在 `crates/kotodama-gateway/examples/model_server_stub.rs`（Rust）和
[`model_server/`](../model_server/README.md)（Python 模板 + vLLM / SenseVoice 桥接例子），可以从它们改起。

## 1. 时序

```
gateway                                   model
   │── text  session_start ───────────────▶│   连接后的第一条消息
   │── bin   video (JPEG)  ───────────────▶│   持续推送，只保证"最新"
   │── bin   audio_in (s16le) ────────────▶│   持续推送，不丢包、按序
   │── text  speech_start / speech_end ───▶│   网关 VAD 的结果（可忽略）
   │── text  user_text ───────────────────▶│   用户打字输入
   │◀─ text  action ───────────────────────│   随时发；不用等一轮结束
   │◀─ text  text / user_transcript ───────│
   │◀─ bin   audio_out (s16le) ────────────│   模型语音，原样转给客户端
   │── text  action_result ───────────────▶│   每个 action 都会有且只有一个结果
   │── text  interrupt ───────────────────▶│   用户插话、按了停止或 Esc、关了麦克风：立刻停下
   │◀─ text  request_crop ─────────────────│   要一块原图 1:1 的高清裁剪
   │── text  crop + bin crop (JPEG) ──────▶│   裁剪结果：先元数据，紧跟图片
   │◀─ text  turn_done ────────────────────│   本轮说完、做完
   │── text  session_end ─────────────────▶│
```

模型应当把视频和音频当成**一条连续的流**来处理，而不是"一问一答"：画面一直在进来，
用户随时可能开口，模型可以在想清楚的那一刻就输出 action，执行效果会在后续帧里看到。

## 2. 媒体包（Binary）

20 字节小端头 + 负载：

```
offset size field
0      2    magic   = "KT"
2      1    version = 1
3      1    kind    1 = video/jpeg   2 = audio_in   3 = audio_out   4 = crop/jpeg
4      4    seq     u32，每种 kind 各自递增
8      8    ts_us   u64，发送方单调时钟（微秒，从会话开始计）
16     2    a       video/crop: width   audio: sample_rate / 10
18     2    b       video/crop: height  audio: channels
20     ..   payload video: 完整 JPEG     audio: 交错 i16 小端
```

- **视频**：分辨率就是 `session_start.stream.geometry.stream`，默认长边不超过 1280。
  客户端只在画面变化时按 `max_fps` 发帧，静止时按 `idle_fps` 发关键帧；动作执行完后会立刻补发一帧。
  模型处理慢时，网关**只保留最新一帧**，中间丢掉的帧会先发一条 `{"type":"frames_dropped","count":N}` 告诉你。
- **麦克风音频**：默认 16 kHz、单声道、每包 20 ms（320 个采样）。不会丢，和控制消息共用一个有序队列，
  所以 `speech_end` 一定排在它结束的那段音频后面。
- **模型语音**：`kind = 3`，采样率和声道数写在包头里，网关原样转发给客户端。
  网关按实时速度估算播放何时结束；在播放期间以及之后的 `--echo-tail-ms` 内，会把 VAD 门限抬高 `--echo-guard-db`，
  避免外放的模型语音被麦克风收回来后，被当成用户插话。
- **高清裁剪**：`kind = 4`，是对 `request_crop` 的回应，`seq` 等于对应 `crop` 消息里的 `crop_seq`。
  元数据 JSON 一定先于图片到达，按 `crop_seq` 配对即可。

## 3. 控制消息（Text, JSON）

### 网关 → 模型 (`ModelInput`)

```jsonc
{"type":"session_start","session_id":"s…-1","protocol":1,
 "stream":{"geometry":{"screen":{"width":2560,"height":1440},"stream":{"width":1280,"height":720}},
           "max_fps":8.0,"idle_fps":1.0,"audio":{"sample_rate":16000,"channels":1},"platform":"macos"},
 "instructions":"可选，用户给的常驻指令"}
{"type":"user_text","text":"把这个文件保存一下","ts_us":123}
{"type":"speech_start","ts_us":123}
{"type":"speech_end","ts_us":456}
{"type":"action_result","action_id":"a1","status":"done","ts_us":789,"after_frame_seq":42}
{"type":"interrupt","ts_us":800,"reason":"barge_in","interrupt_id":1}      // 或 "user_stop" / "new_user_text" / "physical_takeover" / "muted"
{"type":"frames_dropped","count":3}
{"type":"crop","req_id":"c1","crop_seq":0,"rect":{"x":100,"y":50,"w":320,"h":320},
 "screen_rect":{"x":300,"y":150,"w":960,"h":960},"width":960,"height":960,"scale":1.0,
 "frame_seq":41,"changed_since_request":false,"ts_us":900}           // 后面紧跟 kind=4 的 JPEG
{"type":"crop_failed","req_id":"c2","error":"no frame captured yet"}
{"type":"session_end"}
```

`interrupt` 的几种原因：`barge_in` 用户开口插话；`user_stop` 用户输入了 `/stop`；`new_user_text` 用户打了新的一句；
`physical_takeover` 用户按了 Esc（或者动了和模型共用的鼠标）；`muted` 用户关了麦克风，如果当时话说到一半，
前面会先有一条 `speech_end`，那半句话不用回答。模型发过 `turn_done` 之后也可能收到 `interrupt`：它的语音可能还在播。

从用户说完（`speech_end` 或 `user_text`）到模型发出 `turn_done`，都算模型的这一轮，哪怕它还在想、什么都没输出。
用户在这期间又开口或打字，模型就会收到 `interrupt`。所以每一轮结束都要发 `turn_done`，没什么可回答的也要发；
不发的话，用户的下一句会多带来一条 `interrupt`。被 `interrupt` 打断的那一轮不用再发。

`interrupt_id` 在一个会话里从 1 开始递增，用法见[动作和 interrupt 擦肩而过](#动作和-interrupt-擦肩而过)。

`action_result.status` 取值：

| status | 含义 |
|---|---|
| `done` | 已在桌面上执行。`after_frame_seq` 是执行后第一帧的序号，看到这一帧就能看到效果 |
| `failed` | 没做成，`error` 里写了原因：未知按键，或者用户正占着鼠标键盘（见下） |
| `cancelled` | 还没执行就被取消了（用户插话、按了停止，动作在 `interrupt` 之前发出、之后才到网关，或者前面一个动作被用户拒绝了） |
| `blocked` | 被安全策略拦截，或用户在确认框里点了"否" |
| `stale` | 没执行：动作依据的那一帧（`frame_seq`）之后，屏幕发生了大面积突变（弹窗、页面跳转），目标可能已经不在原处。客户端会马上补发一帧，看完新画面再重新决定 |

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
{"type":"action","action_id":"a1","action":{…},"frame_seq":41}   // frame_seq 可选：做决定时看的是哪一帧
{"type":"action","action_id":"a2","action":{…},"frame_seq":41,"crop":"c1"}   // 坐标用裁剪图 c1 的像素
{"type":"action","action_id":"a3","action":{…},"after_interrupt":1}   // 发出时收到的最后一条 interrupt 的 id，还没收到过就填 0
{"type":"request_crop","req_id":"c1","rect":{"x":100,"y":50,"w":320,"h":320},"frame_seq":41}
{"type":"escalate","reason":"登录需要二次验证","context":{"goal":"…","frame_seq":41}}   // context 可选，任意 JSON
{"type":"text","text":"好的，正在保存","is_final":true}
{"type":"user_transcript","text":"把这个文件保存一下","is_final":true}
{"type":"turn_done","after_interrupt":1}   // after_interrupt 和 action 的一样，可选
{"type":"error","message":"…"}
```

`action_id` 在一个会话里必须唯一，重复的 id 会被忽略。

`text` 和 `user_transcript` 可以边生成边发：没说完时 `is_final` 为 `false`，每条都带**到目前为止的全文**（不是增量），
说完再发一条 `is_final: true` 的。没说完的只用来在屏幕上显示。

### 动作和 interrupt 擦肩而过

网关发出 `interrupt` 时，模型之前发的动作可能还在路上。它到网关时已经过时了，但光看动作本身分不出来。
所以请给**每个** action 带上 `after_interrupt`：发出这个动作时，已经收到的最后一条 `interrupt` 的 `interrupt_id`，
还没收到过就填 `0`。如果网关在那之后又发过 `interrupt`，这个动作不会执行，回 `cancelled`
（`error` 是 `sent before the interrupt`）。

- 要填**做出这个动作的那一轮**所知道的 id。已经排队等着发的旧动作，不要在发送前改成新的 id。
- 这个字段可选，协议版本不变。不带它的动作照常执行，也就是说，旧的模型服务照样能用，
  但和 `interrupt` 擦肩而过的动作仍然会在用户的桌面上执行。
- `turn_done` 也请带上，规则相同。过时的 `turn_done` 说的是被打断的那一轮，网关会忽略它，也不会转告用户；
  不带的话，网关会以为模型现在这一轮也结束了，用户这时再改口，就可能打断不了还在想的模型。
- 旧网关的 `interrupt` 没有 `interrupt_id`，也会忽略 `after_interrupt`；这时一直填 `0` 即可。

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

## 5. 安全

每个 action 在发到客户端之前都会过一遍网关的安全策略（`SafetyPolicy`，可以用 TOML 配置）：

- **allow**：直接转发，不增加延迟；
- **confirm**：先让用户在客户端确认，用户同意后才执行，不同意就回 `blocked`。等用户决定时，后面的动作也排队等着；
  用户不同意的话，它们一起回 `cancelled`（`an earlier action was declined`）；
- **block**：永远不执行，直接回 `blocked`，原因写在 `error` 里。

默认规则会拦截 `ctrl+alt+delete` 这类组合键，以及 `rm -rf /` 这类文本；
关闭/锁屏类快捷键、含 `sudo`、`password` 的输入需要用户确认；越出画面的坐标、超过 40 个/秒的动作会被拦截。
模型应该把 `blocked` 当作正常反馈来处理：换一种做法，或者问用户。

## 6. 延迟建议

- 一 decode 出 action 就立刻发，不要攒到一轮结束。网关会统计 `speech_end → 第一个 action` 的延迟（会话结束时写进日志和录制的 `meta.json`）。
- 帧来得比你处理得快时直接用最新帧，不要排队。
- 收到 `interrupt` 后立刻停止生成，之后的 action 会被视为新一轮，`after_interrupt` 要换成新的 id。

## 可选的客户端工作目录工具

未在客户端明确指定工作目录时，不发送这些消息。工具由被控端实现，网关负责转发和中断，模型服务器不访问本机文件。客户端发送 hello 后，网关把声明转给模型。开启时三端均需支持这组扩展。

```json
{"type":"workspace_tools","tools":["read","ls","grep","find"]}
{"type":"workspace_call","req_id":"tool-1","after_interrupt":0,"name":"read","args":{"path":"summary.txt"}}
{"type":"workspace_result","req_id":"tool-1","result":{"text":"hello","next_offset":5,"truncated":false}}
```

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
