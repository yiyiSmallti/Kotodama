# 架构与低延迟设计

屏幕和麦克风持续流式送进模型，模型边看边听，随时输出动作。网关在中间负责语音检测、打断、安全检查和录制。

```
┌──────────── kotodama (client) ────────────┐        ┌──────── kotodama-gateway ────────┐        ┌── your model ──┐
│ screen ─▶ change detect ─▶ scale ─▶ JPEG ─┼─video─▶│ latest-only slot ────────────────┼─video─▶│                │
│ mic ─▶ 16 kHz mono 20 ms chunks ──────────┼─audio─▶│ VAD ─┬─ speech_start/end ────────┼─audio─▶│  realtime      │
│                                           │        │      └─ barge-in: interrupt +    │        │  video-stream  │
│ executor (ordered, cancellable) ◀─action──┼────────│         cancel client queue      │        │  model         │
│   └─ result + "send a frame now" ─────────┼─result▶│ safety: allow / confirm / block ◀┼─action─│                │
│ overlay: pointer, light, island, y/n      │        │ recorder ─▶ sessions/ (training) │        └────────────────┘
└───────────────────────────────────────────┘        └──────────────────────────────────┘
```

## 组成

| crate | 作用 |
|---|---|
| `kotodama-proto` | 线协议：二进制媒体包、JSON 控制消息、动作定义、坐标映射、录制格式 |
| `kotodama-media` | 画面变化检测、缩放/JPEG、帧节拍、只保留最新帧的槽、能量 VAD |
| `kotodama-gateway` | 网关：会话循环、模型后端（外部 WebSocket / mock）、安全策略、打断、延迟统计、会话录制 |
| `kotodama-client` | 桌面客户端 `kotodama`：截屏流、麦克风和喇叭、动作执行器、虚拟鼠标、终端交互 |
| `kotodama-overlay` | 客户端画在屏幕上的东西：模型的指针、屏幕四边的一圈光、顶部的灵动岛 |
| `kotodama-train` | 训练管线 `kotodama-train`：会话统计、导出数据集、PCM 转 WAV |

## 低延迟设计

- **流式输入**：画面变了才按 `--fps` 发帧，静止时按 `--idle-fps` 发关键帧；模型随时拿得到当前画面，不用每一步都去截图。
- **只保留最新帧**：客户端到网关、网关到模型两段都用 latest-only 槽，模型慢的时候丢旧帧，绝不排队；丢了几帧会告诉模型。
- **音频不丢、有序**：音频和控制消息共用一条有序队列，而且优先级高于视频。
- **动作执行完立刻补帧**：执行器做完一个动作后，会让截屏线程马上补发一帧，模型可以更快看到效果。
- **打断（barge-in）**：用户在模型操作时开口，网关会立刻打断模型，并清空客户端里还没执行的动作。
- **回声保护**：模型的语音（`audio_out`）在播放期间，以及播完后 300 ms 内，网关的 VAD 门限会抬高 12 dB（`--echo-guard-db`、`--echo-tail-ms` 可调，戴耳机或开了系统回声消除时可以设为 0）。这样外放的模型语音被麦克风收回来，也不会把模型自己打断。这只是兜底，真机外放时建议同时开系统级 AEC。
- **过期帧防误点**：动作带着模型做决定时看的帧号。如果那一帧之后屏幕出现过大面积突变（比如突然弹窗），客户端不执行这个动作，回 `stale`。
- **按需高清裁剪**：平时推流缩到 1280，模型需要看清小图标时，可以要一块原图 1:1 的裁剪，并直接用裁剪图坐标下动作。
- **全程统计延迟**：包括 `speech_end → 第一个动作`、动作往返时间、收到/丢弃的帧数，会话结束时写进日志和 `meta.json`。
