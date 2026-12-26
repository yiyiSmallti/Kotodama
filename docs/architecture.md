# 架构与低延迟设计

客户端把画面与已启用的音频传给网关。下图展示连接实时模型时的数据流。直连模式按决策发送单张图，语音转写需单独配置。本机识字只在收到文字定位请求时识别当前画面。录制默认关闭。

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
| `kotodama-gateway` | 会话循环、实时 WebSocket、直连视觉模型、本机识字、mock、动作审核、打断、用量和录制 |
| `kotodama-ocr` | 按平台调用本机文字识别，验证文字位置和审批后的目标区域 |
| `kotodama-client` | 桌面客户端 `kotodama`：截屏流、麦克风和喇叭、动作执行器、虚拟鼠标、终端交互 |
| `kotodama-overlay` | 绘制模型指针、边缘提示、教学标注和可拖动的灵动岛，处理本地确认和关闭标注 |
| `kotodama-app-core` | 桌面会话的进程管理、命令与事件、设置读写和本机模型列表 |
| `kotodama-train` | 训练管线 `kotodama-train`：会话统计、导出数据集、PCM 转 WAV |

## 低延迟设计

- **流式输入**：画面变了才按 `--fps` 发帧，静止时按 `--idle-fps` 发关键帧；模型随时拿得到当前画面，不用每一步都去截图。
- **只保留最新帧**：客户端到网关、网关到模型两段都用 latest-only 槽，模型慢的时候丢旧帧，绝不排队；丢了几帧会告诉模型。
- **控制消息优先**。音频和控制消息共用有序队列。网关在模型输入端为中断、偏好和动作结果预留位置。队列拥堵时可丢弃音频，控制消息在 250 毫秒内仍无法入队则取消操作并终止会话。
- **动作执行完立刻补帧**：执行器做完一个动作后，会让截屏线程马上补发一帧，模型可以更快看到效果。
- **打断（barge-in）**：用户在模型操作时开口，网关会立刻打断模型，并清空客户端里还没执行的动作。
- **回声保护**：模型的语音（`audio_out`）在播放期间，以及播完后 300 ms 内，网关的 VAD 门限会抬高 12 dB（`--echo-guard-db`、`--echo-tail-ms` 可调，戴耳机或开了系统回声消除时可以设为 0）。这样外放的模型语音被麦克风收回来，也不会把模型自己打断。这只是兜底，真机外放时建议同时开系统级 AEC。
- **过期帧防误点**：动作带着模型做决定时看的帧号。如果那一帧之后屏幕出现过大面积突变（比如突然弹窗），客户端不执行这个动作，回 `stale`。
- **按需高清裁剪**：平时推流缩到 1280，模型需要看清小图标时，可以要一块原图 1:1 的裁剪，并直接用裁剪图坐标下动作。
- **全程统计延迟**：包括 `speech_end → 第一个动作`、动作往返时间、收到/丢弃的帧数，会话结束时写进日志和 `meta.json`。
