# Kotodama

Real-time multimodal desktop computer-use client, low-latency vision + voice gateway, and training pipeline.

实时多模态桌面操控：屏幕和麦克风**持续流式**送进一个实时视频流模型，模型边看边听，
随时输出鼠标/键盘动作，用户可以随时开口打断。模型有自己的虚拟鼠标，不抢用户的光标和键盘。思路类似 OpenAI Skydive：
不再是"截图 → 推理 → 执行 → 再截图"的回合制，而是一条一直开着的视频 + 语音流。

纯 Rust 实现，不依赖任何模型厂商的 SDK。模型通过一个开放的 WebSocket 协议接入
（[docs/realtime-model-protocol.md](docs/realtime-model-protocol.md)），
自带一个 mock 模型，不接真模型也能把整条链路跑通。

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

## 下载

[Releases](https://github.com/yiyiSmallti/Kotodama/releases) 里有打包好的 Linux x86_64、macOS（通用二进制）和 Windows x86_64 版本。
每个包里有 `kotodama`、`kotodama-gateway`、`kotodama-train`、一份默认的 `kotodama.toml`，以及各平台说明 `INSTALL.md`。
Python 模型服务模板 `kotodama_model` 的 wheel 也放在 Release 里。

## 配置文件

所有程序共用一个 `kotodama.toml`，各读各的段：`[client]`、`[gateway]`（安全策略可以内联在 `[gateway.policy]`）。
完整示例见 [`config/kotodama.example.toml`](config/kotodama.example.toml)。

查找顺序：`--config` → `$KOTODAMA_CONFIG` → 当前目录的 `kotodama.toml` → 可执行文件旁边 →
用户配置目录（Linux `~/.config/kotodama/`，macOS `~/Library/Application Support/kotodama/`，Windows `%APPDATA%\kotodama\`）。
命令行参数优先于配置文件，配置文件优先于内置默认值；写错字段名会直接报错。
`--print-config` 打印实际生效的配置。配置里的相对路径相对于配置文件所在目录。

## 快速开始

```bash
cargo build --workspace
```

终端 1，启动网关，接 mock 模型并开启录制：

```bash
cargo run -p kotodama-gateway -- --record sessions
```

终端 2，启动客户端。默认用合成画面，而且是演练模式：动作只打印，不会真的操作鼠标键盘：

```bash
cargo run -p kotodama-client --bin kotodama
```

然后在客户端里输入（mock 模型能听懂的命令，多条之间用 `;` 分隔）：

```
click 640 360; type hello world; key ctrl+s; say done
type sudo reboot        ← 会弹出确认，输入 y 或 n
wait 5000; type later   ← 执行期间输入 /stop 可以取消
/quit
```

### 控制真实桌面

```bash
cargo run --release -p kotodama-client --features native,mic,speaker,overlay --bin kotodama -- --screen native --live --mic
```

- `--live` 才会真的操作鼠标键盘；不加就只打印。
- **虚拟鼠标**（默认）：模型有自己的指针，你的光标和键盘还是你的，可以一边在自己的窗口里干活，一边让模型在另一个窗口里操作。
  怎么分鼠标和键盘、各系统有哪些限制，见 [docs/virtual-mouse.md](docs/virtual-mouse.md)。`--mouse real` 换回直接移动你的光标。
- **Esc 急停**（默认开，`--no-kill-switch` 关掉）：客户端**在本地立刻**清空动作队列，不经过网络，之后 1.5 秒内不执行新动作，
  再通知网关以 `physical_takeover` 为原因打断模型。你自己正在打字、点鼠标的时候要按两次，第一次留给你自己的程序。
  用 `--mouse real` 时，动一下鼠标也会停。
- **屏幕上的提示**（`overlay` 编译特性，`--overlay off` 关掉）：模型的指针；屏幕四边一圈很淡的光，你说话时和它说话时颜色不同；
  屏幕顶部中间的灵动岛显示双方说的话，要你确认的动作也在那里点按钮。平时点一下灵动岛，可以关掉或打开麦克风。
  模型看到的画面里没有这些。
- macOS 需要给终端开"屏幕录制"和"辅助功能"权限。
- Linux 编译 `native` / `mic` / `speaker` / `overlay` 需要这些系统库：`libwayland-dev libpipewire-0.3-dev libdbus-1-dev libgbm-dev libegl-dev libclang-dev libxcb1-dev libxcb-randr0-dev libasound2-dev libx11-dev`。
- `--audio-file x.wav` 可以用一个 16-bit WAV 文件代替麦克风，方便测 VAD 和打断。

## 接入你的实时视频流模型

1. 让模型服务实现 [docs/realtime-model-protocol.md](docs/realtime-model-protocol.md) 里的协议。Python 的话直接用
   [`model_server/`](model_server/README.md) 里的模板（含一个 vLLM + SenseVoice 的桥接例子）；Rust 可以从
   `crates/kotodama-gateway/examples/model_server_stub.rs` 改，把 `on_frame` / `on_audio` / `on_text` 换成你的模型调用。
2. 让网关连过去：

```bash
cargo run -p kotodama-gateway --example model_server_stub -- 127.0.0.1:9000
```

```bash
cargo run -p kotodama-gateway -- --model ws://127.0.0.1:9000 --record sessions
```

模型能拿到：持续的 JPEG 帧（坐标系就是帧本身）、16 kHz 的 PCM 音频、网关 VAD 给出的
`speech_start` / `speech_end`、打字输入、每个动作的执行结果，以及 `interrupt`。
模型需要输出：`action` / `text` / `turn_done`，如果模型会说话，还可以输出 `audio_out` 语音包。

## 安全

模型输出的每个动作都要先过网关的安全策略，见 [`config/policy.example.toml`](config/policy.example.toml)，用 `--policy` 指定：

- **block**：危险组合键（例如 `ctrl+alt+delete`）、危险文本（例如 `rm -rf /`）、越出画面的坐标、超过限速的动作；
- **confirm**：关闭/锁屏类快捷键、含 `sudo` / `password` 的输入、配置里划定的屏幕区域。这些要用户在客户端按 `y` 同意才执行；
- 其他动作直接放行。

此外，客户端默认是演练模式；真的操作时，用户可以随时按 Esc 在本地立刻停下模型，输入 `/stop` 或者开口说话也会打断它。
`--unsafe-allow-all` 会关闭所有策略，只建议在沙箱里用。

## 训练管线

网关加上 `--record DIR` 后，会按会话录下所有数据：

```
sessions/<session_id>/
  meta.json          流配置、模型、时长、延迟汇总
  events.jsonl       帧、音频偏移、VAD、用户输入、模型动作、安全判定、确认、执行结果、打断 …（统一网关时间轴）
  frames/00000042.jpg
  crops/00000003.jpg 模型要过的 1:1 高清裁剪
  audio_in.pcm       16 kHz s16le 原始麦克风音频
```

```bash
cargo run -p kotodama-train -- stats sessions
```

```bash
cargo run -p kotodama-train -- export sessions --out dataset
```

```bash
cargo run -p kotodama-train -- wav sessions/<id> --out mic.wav
```

`export` 会生成：

- `dataset.jsonl`：
  - `act` 样本：锚定在模型开始一串**执行成功**的动作的时刻。上下文是之前的 N 帧、之前一段时间的音频和对话，目标是这串动作及每个动作的相对时间。
  - `idle` 样本：附近没有任何动作的时刻，目标为空。用来教流式模型"什么时候不该动"。
- `rejected.jsonl`：被策略拦截或被用户拒绝的动作，附带同样的上下文，可以用于安全训练或偏好训练。
- `manifest.json`：媒体根目录、导出参数、统计数据。

被打断而取消、因过期帧被拒（`stale`）的动作，既不算正样本也不算负样本。

目标动作的坐标默认是视频帧像素。加 `--normalized-coords` 会导出成 0–1000 的归一化坐标
（Qwen-VL、UI-TARS 和 OS-Atlas 等开源数据集用的都是这个约定），这样就和分辨率无关了。
模型用裁剪图像素给出的动作，导出时一律换算成整帧坐标。

## 发布

打 `vX.Y.Z` 标签就会触发 [`.github/workflows/release.yml`](.github/workflows/release.yml)：三个平台各自编译
（带 `native,mic,speaker,overlay`）、打包、冒烟测试，再连同 Python wheel 和 `SHA256SUMS` 发到 GitHub Release。
改到打包相关文件的 PR 只构建不发布。本地打包：`packaging/package.sh linux-x86_64 x86_64-unknown-linux-gnu`。

签名不是必须的，但没签名时用户第一次打开会被拦一下：

| 平台 | 不签名会怎样 | 怎么签 |
|---|---|---|
| macOS | 构建时做 ad-hoc 签名，Apple 芯片能跑；但下载后 Gatekeeper 会拦，要 `xattr -d com.apple.quarantine` 或在设置里放行 | 在仓库 Secrets 配 `MACOS_CERTIFICATE_P12`（base64）、`MACOS_CERTIFICATE_PASSWORD`、`MACOS_SIGN_IDENTITY`（Developer ID Application），再加 `APPLE_ID`、`APPLE_TEAM_ID`、`APPLE_APP_PASSWORD` 就会自动公证。需要 Apple 开发者账号（99 美元/年） |
| Windows | SmartScreen 提示"未知发布者"，点"仍要运行"即可 | 需要代码签名证书（如 Azure Trusted Signing），工作流里还没接 |
| Linux | 无影响 | 不需要；`SHA256SUMS` 用来校验下载 |

## 开发

```bash
cargo test --workspace
```

```bash
cargo clippy --workspace --all-targets -- -D warnings
```

虚拟鼠标在真的桌面上还有一组测试：模型和用户各用一个窗口，同时点击、打字。它会占用鼠标键盘，所以只在没人用的
Windows 或 macOS 机器上跑，CI 里每次都跑：

```bash
KOTODAMA_DESKTOP=1 cargo test -p kotodama-client --features native,overlay --test desktop
```

测试覆盖：协议编解码、坐标映射、变化检测、VAD、帧节拍、安全策略、执行器取消、
WAV 和重采样、mock 模型；端到端测试会在本机起真实的网关、mock 模型和客户端，覆盖动作链路、
确认流程、语音打断和录制；外部模型协议用一个假模型服务做了测试；训练导出也有测试。

## License

[MIT](LICENSE)。屏幕上的光效和圆点球按 Libraries.dev 的组件重画，出处和许可见 [THIRD-PARTY.md](THIRD-PARTY.md)。
