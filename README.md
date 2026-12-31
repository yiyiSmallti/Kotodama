<div align="center">

# Kotodama

**让 AI 模型和你同时用一台电脑：它看得见屏幕，听得见你说话，还有自己的鼠标。**

Real-time desktop computer use: your model watches the screen, listens, and works with a pointer of its own.

[![Release](https://img.shields.io/github/v/release/yiyiSmallti/Kotodama)](https://github.com/yiyiSmallti/Kotodama/releases/latest)
[![CI](https://github.com/yiyiSmallti/Kotodama/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/yiyiSmallti/Kotodama/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20macOS%20%7C%20Linux-555)

[下载](https://github.com/yiyiSmallti/Kotodama/releases/latest) · [快速开始](#快速开始) · [接入模型](#接入你的模型) · [文档](#文档)

<img src="docs/images/hero.svg" width="900" alt="示意图：你在左边的窗口写周报，模型在右边的窗口用自己的指针填报销单，屏幕顶部的灵动岛显示它正在说的话">

<sub>界面示意图</sub>

</div>

会话开始后，Kotodama 持续看选定的屏幕。你可以打字，也可以启用麦克风，边看边说，随时插话或叫停。

> [!IMPORTANT]
> **想先在本机试用？** 选“本机识字”，键入“圈出保存按钮”，无需 API 密钥。默认的 mock 还可以演示标注和固定指令。
> 要看懂图表、规划多步任务或听懂语音，请接入视觉模型或实时模型服务。安装包不含通用模型权重。体验下文的协作功能，请使用 v0.1.30 或更新版本。

## 功能

- **各用各的鼠标**：模型用自己的指针在它的窗口里点击、打字，你在自己的窗口里接着干活。
- **随时打断**。开启“说话打断模型”后，可以开口改要求。点“停手”取消本轮，按 Esc 可在本地紧急停手。
- **边说边看**。Mac 直连可用系统听写显示临时字幕和标注。遇到同名按钮，可以说“圈出最右边的保存按钮”。Python 桥接也支持语音预览，并可按明确要求提前移动指针。
- **连续协作**。先让它指出图例，再说“帮我把它挪到右边”。也可以打字追问，或用 `/reset` 清空短期对话上下文。
- **只教你操作**。教学模式下可画指示点、圈、箭头、高亮、线条、文字注释，也能清除标注。网关拦住桌面操作和工作目录工具。
- **[在 Mac 上按名称打开应用](docs/app.md#在-mac-上按名称打开应用)**。直连模式下，键入或说完指令后，客户端可以在本机查找并启动应用。后续任务等目标应用切到前台再继续。
- **可移动的灵动岛**。拖到屏幕上方的左侧、中央或右侧。Mac 默认用 `Ctrl+Option+K` 展开或收起快捷框，草稿会保留。全局语音快捷键可以单独设置。
- **核对进度**。快捷框会显示当前模型、画面来源和最近动作。点最近动作可看执行回执。在“对话记录”按 `⌘F`（其他系统 `Ctrl+F`）查找对话、动作或日志。
- **敏感操作先确认**。网关结合请求、动作和模型提供的意图，遇到可能发送消息、公开数据、支付或永久删除等操作时提醒你核对。
- **节奏和用量**。独立选择操作速度和推理偏好，编辑常驻指令。连接时长或模型上报的 Token 达到限额后，先暂停，等你决定是否继续。
- **核对画面**。检测到弹窗等明显变化时，客户端会跳过过期操作。在 Mac 上直连 GLM-5.3-Flash 时，最多 4 个标注可独立跟随移动的目标，失去目标会撤下对应标注。
- **连续浏览与[长任务](docs/app.md#长任务与中断)**。可说“向下翻三页”，中途说“只再翻一页”。Mac 直连 GLM-5.3-Flash 时，浏览、勾选、跨应用查找和填表等任务可根据操作回执和画面变化，每次再延长 64 步。
- **看得清小图标**：平时传缩小的画面来省时间，需要时模型可以要一块原始分辨率的局部图。
- **模型随你选**。网关可直连兼容 OpenAI Chat Completions 的视觉模型，也可通过 WebSocket 接入实时服务。
- **可以录下来训练**：把会话录在本地，再导出成训练数据集。默认不录。

## 快速开始

### 窗口 App

在 [Releases](https://github.com/yiyiSmallti/Kotodama/releases/latest) 选 `kotodama-app-v…` 开头的安装包。App 已带客户端和网关。打开 Kotodama，在快捷框里输入文字或从托盘开始会话。第一次建议用内置的 mock 模型和演练模式。

| 系统 | 安装 |
|---|---|
| macOS 14 及以上（Apple 芯片和 Intel） | 解压 `…-macos-universal.zip`，将 `Kotodama.app` 拖到“应用程序”。在“隐私与安全性”里给 Kotodama 开屏幕录制、辅助功能，用语音时再开麦克风。 |
| Windows x86_64 | 运行 `…-windows-x86_64-setup.exe`，从开始菜单打开。安装程序未签名。 |
| Linux x86_64 | 用 `sudo apt install ./kotodama-app-v…-linux-amd64.deb`，或给 `…AppImage` 加执行权限后直接运行。两种包均未签名。 |

macOS 缺少发布证书时只有临时签名。校验下载、系统依赖、配置文件位置和权限见[安装说明](packaging/INSTALL.md)。

### 试用实时协作

在“设置 → 模型”选择连接方式。切换模型后，保存并开始新会话。要看真实画面和标注，在设置中选择真实屏幕并启用屏幕提示，首次建议使用演练。

| 想体验什么 | 选择 | 试着发送 |
|---|---|---|
| 不连接服务，试试标注和追问 | 模拟 mock | “帮我圈出屏幕右上角”，再发“把它移到左下角” |
| 查找当前画面上的文字 | 本机识字 | “圈出保存按钮”或“点击‘保存’”。有多个结果时再说“第二个”。点击前仍会要求确认 |
| 对着当前画面用自然语言提问 | 直连 API | 填写基址和模型名，或点击“检测本机模型”选择已运行的视觉模型。先发 `/teach`，再问“更改图例位置要点哪里？” |
| 边说边定位、持续看图、跟着用户逐步教学 | WebSocket | 启动[实时桥接](model_server/README.md#实时协作)，用 `/guide 教我调整图例` 开始跟随指导 |

本机识字在 macOS 和 Windows 上调用系统 OCR，Linux 需要系统 Tesseract 和对应语言包。它按用户指定的文字定位，无法判断无文字图标的功能。详细示例见[桌面应用手册](docs/app.md)。

下图由浮层渲染器使用示例数据生成。三行分别展示教学标注、操作确认和预算暂停。

![灵动岛的三种停靠位置和教学标注、确认、暂停状态](docs/images/collaboration.jpg)

### 命令行

先用自带的 mock 模型跑一遍。这一步不需要 AI 模型，也不会动你的鼠标键盘。

**1. 下载并解压**

从 [Releases](https://github.com/yiyiSmallti/Kotodama/releases/latest) 下载对应系统的 `kotodama-v…` 命令行压缩包：

| 系统 | 文件 | 第一次打开 |
|---|---|---|
| Windows x86_64 | `…-windows-x86_64.zip` | 如果提示"未知发布者"，点"更多信息 → 仍要运行" |
| macOS（Apple 芯片和 Intel） | `…-macos-universal.zip` | 未公证的构建可能需要手动放行 |
| Linux x86_64 | `…-linux-x86_64.tar.gz` | 需要 glibc 2.39 以上，例如 Ubuntu 24.04 |

macOS 仅在确认来源、校验下载且未公证的程序被拦截时，在解压目录里运行：

```bash
xattr -d com.apple.quarantine kotodama kotodama-gateway kotodama-train
```

**2. 启动网关**

在解压出来的目录里打开一个终端（Windows 上写成 `.\kotodama-gateway.exe`）：

```bash
./kotodama-gateway
```

**3. 启动客户端**

再开一个终端，用测试画面启动：

```bash
./kotodama --screen synthetic
```

**4. 输入命令**

在客户端里输入下面这行，它会打印出每一步动作，但不会真的执行：

```text
click 640 360; type hello world; key ctrl+s; say done
```

再试试 `type sudo reboot`，它会先问你同不同意，输入 `y` 或 `n` 回答。输入 `/quit` 退出。

## 接入你的模型

### 直接连接视觉模型

在本机已有兼容的视觉模型服务时，可以直接启动网关。请把模型名和端口换成服务实际使用的值。

```bash
./kotodama-gateway --model direct --api-base http://127.0.0.1:11434/v1 \
  --api-model qwen3-vl:8b --teaching --budget-minutes 15
./kotodama --screen native --overlay on --dry-run
```

两条命令分别在两个终端运行。远程直连使用 HTTPS，需要认证时在网关启动前设置 `KOTODAMA_API_KEY`。

**Mac 上用语音协作**。macOS 26 及以上可用已安装的系统语言进行本机听写。若已运行 Magpie，在“设置 → 模型 → 快速演练”选“键盘演练”或“语音演练”，核对显示器后点“保存并开始”。两者都采集真实画面，只有语音演练启用麦克风和扬声器。可只同意一次，或为当前预设选择[一键待命](docs/app.md#一键待命)，授权到退出 App 为止。真实操作每次启动仍需确认。

使用其他直连服务时，填写地址和模型名，选择听写语言，在“屏幕与声音”开启麦克风、扬声器和“说话打断模型”。保存后点“开始说话”。可以先问“保存草稿在哪里？只圈出来”，再说“改成圈出预览按钮”。Mac 可在本机朗读回答，直连 GLM-5.3-Flash 时部分讲解可边生成边朗读。键入提问默认保持安静。[查看听写设置与使用限制](docs/app.md#mac-本机听写)

指定听写语言时，音频留在 Mac，文字和画面可能经模型服务转发到云端。自动模式若设置了 `KOTODAMA_TRANSCRIPTION_MODEL`，会把音频交给同一 API 转写。

Mac 直连 GLM-5.3-Flash 有以下独立选项，默认都关闭。

- [说话时预取](docs/app.md#说话时预取)可提前发送简短转写和一张画面，可能额外消耗 Token。单开预取不会提前动手。
- [提前滚动和提前导航](docs/app.md#提前滚动和提前导航)允许在说完前最多执行一步，如滚动、打开计算器、切换标签页或点击唯一匹配的“预览”。不会提前输入、发送或提交，已执行的动作不会自动撤销。
- [画面回顾](docs/app.md#短期画面回顾)仅在你明确问“刚才那个弹窗写了什么？”这类问题时，才可能把一张近期画面和当前画面一起发给模型，只用于回答。

还可以说“直接在屏幕上画一只兔子”。直连 GLM-5.3-Flash 时，单独的[简笔画](docs/app.md#屏幕简笔画)会显示在屏幕浮层里，可以整幅关掉，不会改动下方的文档。

### 连接实时模型服务

1. **让模型服务实现[实时模型协议](docs/realtime-model-protocol.md)。** 用 Python 的话，从 [`model_server/`](model_server/README.md) 的模板改起最快，
   里面有一个 vLLM + SenseVoice 的桥接例子；用 Rust 可以参考 [`model_server_stub.rs`](crates/kotodama-gateway/examples/model_server_stub.rs)。
2. **让网关连上它：**

   ```bash
   ./kotodama-gateway --model ws://127.0.0.1:9000
   ```

3. **先看它想做什么。** 客户端默认是演练模式，用真实屏幕，但只打印动作：

   ```bash
   ./kotodama --screen native --dry-run
   ```

4. **确认没问题，再让它动手：**

   ```bash
   ./kotodama --screen native --live
   ```

macOS 需要在"系统设置 → 隐私与安全性"里给启动它的终端打开屏幕录制、辅助功能和麦克风权限，改完重开终端。

## 用的时候

| 你想 | 怎么做 |
|---|---|
| 让它停手 | 点击浮层或输入框的“停手”，也可按 Esc。你自己刚打过字或点过鼠标时按两次，第一次留给你自己的程序 |
| 插话改口 | 开启“说话打断模型”后，直接说“改一下，雨衣也带上” |
| 暂停或追问直连任务 | 说“等一下”可暂停，问“做到哪了？”可查进度。说“顺便问一下，这个按钮是干什么的？”可临时提问，答完后原任务暂停。核对画面后点“继续执行”或说“继续” |
| 结束会话，稍后接着做 | 仅符合安全条件的暂停任务可点[保留进度并结束](docs/app.md#暂停追问与续跑)。进度只留作草稿，需核对后重新发送，退出 App 即丢弃 |
| 打字告诉它 | 在快捷框、对话记录或客户端终端里输入 |
| 同意或拒绝一步操作 | 点灵动岛上的按钮，或在终端输入 `y` / `n` |
| 暂停收音 | 点麦克风，或在窗口内按 `⌘D`（其他系统 `Ctrl+D`）。配套版本在你没说话时关麦会保留任务和朗读，说到一半关麦会丢弃未说完的话 |
| 只想看文字 | 在快捷框或对话记录里关闭扬声器，收音和任务不受影响 |
| 只看指导、恢复操作 | 单独发送 `/teach`、`/act`。恢复后仍遵守演练或真实操作的设置 |
| 清除标注 | 点击“清除标注”，右键点击灵动岛，或发送 `/clear`。直连时也可说“把刚才的标注清掉” |
| 改变推理偏好 | `/speed fast`、`/speed balanced`、`/speed thorough`。具体效果取决于模型 |
| 继续因预算暂停的会话 | 点击“追加额度并继续”，或在终端输入 `/continue-budget` |
| 取消当前任务 | 在终端输入 `/stop` |

你和模型不能同时用同一个窗口。它要用你正在用的窗口时，会等你停下来。细节见[虚拟鼠标](docs/virtual-mouse.md)。

## 平台支持

| | Windows | macOS | Linux X11 | Linux Wayland |
|---|:---:|:---:|:---:|:---:|
| 看屏幕、听声音 | ✅ | ✅ | ✅ | ✅ ² |
| 虚拟鼠标 | ✅ | ✅ | ✅ | ❌ |
| Esc 急停 | ✅ | ✅ | ✅ | ❌ |
| 屏幕提示 | ✅ | ✅ | ✅ ¹ | ❌ |

¹ 需要窗口管理器开着合成。GNOME、KDE 和 Cinnamon 上默认不显示，因为提示会被截进模型看到的画面。<br>
² Wayland 不让程序控制鼠标，所以模型只能看和听，不能动手。想让它干活，请用 X11 会话登录。

各系统的权限和依赖见[安装说明](packaging/INSTALL.md)。

**还没有充分验证的地方**：这是早期版本。自动测试在真实的 Windows 和 macOS 桌面上跑过，但还没有在日常使用的电脑上长期试用，
也没有试过真实的喇叭和麦克风、Retina 屏、带刘海的屏幕和第三方输入法。遇到问题欢迎[提 issue](https://github.com/yiyiSmallti/Kotodama/issues)。

## 安全

模型的每个动作都要先过网关的安全策略：

| 处理 | 默认包括 |
|---|---|
| **直接拦下** | `ctrl+alt+delete` 这类组合键、`rm -rf /` 这类命令、画面以外的坐标、过快的连续动作 |
| **先问你** | 关闭窗口、退出或锁屏的快捷键，含 `sudo`、`password` 等字样的输入，以及你划定的屏幕区域 |
| **放行** | 其他动作 |

规则见 [`policy.example.toml`](config/policy.example.toml)。本地意图检查结合中英文请求、动作特征和模型意图标签，可能误判或遗漏。重要操作请核对实际目标和后果。模型的意图标签不能把被拦截的操作改成放行。

使用外部模型时，画面、消息、常驻指令以及启用的语音可能发送给该服务。请先确认数据去向。远程 WebSocket 推荐使用 `wss://`，证书说明见[加密连接](packaging/INSTALL.md#加密连接wss)。

> [!NOTE]
> `wss://` 从 v0.1.1 开始支持。还在用 v0.1.0 的话，请先升级。

## 配置

窗口 App 使用用户配置目录下的 `kotodama.toml`。命令行压缩包自带一份，放在程序旁边就会生效。常改的几项：

```toml
[client]
live = false          # true：真的操作鼠标键盘
mouse = "virtual"     # "real"：直接移动你的光标
mic = true            # 使用麦克风
overlay = "auto"      # 屏幕提示："auto" / "on" / "off"
action_speed = "balanced"  # deliberate / balanced / fast
instructions = "用中文说明下一步，提交前让我核对。"

[gateway]
model = "mock"        # local / direct / ws://127.0.0.1:9000 / wss://…
model_speed = "balanced"  # fast / balanced / thorough
teaching = false
budget_minutes = 0    # 每次会话的分钟数，0 不限
budget_tokens = 0     # 仅统计提供方上报的实际值，0 不限
# record = "sessions" # 录制会话
```

命令行参数优先于配置文件，`--print-config` 打印实际生效的配置。全部选项和查找顺序见
[`kotodama.example.toml`](config/kotodama.example.toml)。

## 工作原理

```mermaid
flowchart LR
    subgraph PC["你的电脑"]
        C["客户端 kotodama<br/>截屏 · 麦克风 · 虚拟鼠标"]
    end
    G["网关 kotodama-gateway<br/>语音检测 · 打断 · 安全检查"]
    M["你的模型"]
    C -- "画面、声音" --> G
    G -- "画面、声音" --> M
    M -- "动作、语音" --> G
    G -- "检查过的动作" --> C
```

网关优先传递最新画面。开启画面回顾并明确追问时，可附上一张近期画面。音频按顺序传输，模型长时间跟不上时会优先保留中断等控制消息。客户端和网关用 Rust 编写。更多见[架构与低延迟设计](docs/architecture.md)。

## 文档

| 文档 | 内容 |
|---|---|
| [安装说明](packaging/INSTALL.md) | 各系统的权限、依赖和第一次运行 |
| [虚拟鼠标](docs/virtual-mouse.md) | 你和模型怎么共用一台电脑，有哪些限制 |
| [实时模型协议](docs/realtime-model-protocol.md) | 接入模型要实现的接口 |
| [可选工作目录工具](model_server/README.md#在被控端使用工作目录工具) | 在被控端查找、读取、编辑文件或执行命令，默认关闭 |
| [Python 模型模板](model_server/README.md) | 几行代码写一个模型服务 |
| [架构与低延迟设计](docs/architecture.md) | 各个 crate 的分工和关键取舍 |
| [录制与训练数据](docs/training.md) | 录制格式、统计和导出 |
| [桌面应用手册](docs/app.md) | 模型设置、协作与教学、预算、权限和 JSON 通信 |
| [开发与发布](docs/development.md) | 从源码运行、测试、打包和签名 |

## 许可

[MIT](LICENSE)。屏幕上的光效、圆点球和指针按 Jakub Antalik 的开源组件重画，出处和许可见 [THIRD-PARTY.md](THIRD-PARTY.md)。
