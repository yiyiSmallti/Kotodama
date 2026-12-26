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

常见的电脑操控是一问一答：截一张图，想一想，点一下，再截一张图。Kotodama 把屏幕和麦克风做成一条一直开着的流，
模型边看边听，想好了就动手，你也可以随时开口打断它。

> [!IMPORTANT]
> Kotodama 是连接模型和桌面的客户端与网关，**不包含 AI 模型**。要让它真正干活，需要接入你自己的实时多模态模型。
> 自带的 mock 模型只认固定命令，用来试跑整条链路。

## 功能

- **各用各的鼠标**：模型用自己的指针在它的窗口里点击、打字，你在自己的窗口里接着干活。
- **随时打断**：你一开口，它就停下手里的事。按 Esc 会在本地立刻停手，不经过网络。
- **看得到它在干什么**：屏幕顶部的灵动岛显示双方说的话，四边的光表示谁在说话。这些提示不会进入模型看到的画面。
- **敏感操作先问你**：含 `sudo`、`password` 的输入和关闭窗口之类的快捷键，要你点头才执行；`rm -rf /` 这类命令直接拦下。
- **不点错地方**：如果画面在模型做决定之后突然大变，比如弹出窗口，这一步会作废，让它看清新画面再来。
- **看得清小图标**：平时传缩小的画面来省时间，需要时模型可以要一块原始分辨率的局部图。
- **模型随你选**：通过开放的 WebSocket 协议接入，不绑定任何厂商，附带 Python 模板。
- **可以录下来训练**：把会话录在本地，再导出成训练数据集。默认不录。

## 快速开始

### 窗口 App

在 [Releases](https://github.com/yiyiSmallti/Kotodama/releases/latest) 选 `kotodama-app-v…` 开头的安装包。App 已带客户端和网关，打开 Kotodama 后在灵动岛下的输入框里说一句话，或从托盘开始会话。第一次建议用内置的 mock 模型和演练模式。

| 系统 | 安装 |
|---|---|
| macOS 14 及以上（Apple 芯片和 Intel） | 解压 `…-macos-universal.zip`，将 `Kotodama.app` 拖到“应用程序”。在“隐私与安全性”里给 Kotodama 开屏幕录制、辅助功能，用语音时再开麦克风。 |
| Windows x86_64 | 运行 `…-windows-x86_64-setup.exe`，从开始菜单打开。安装程序未签名。 |
| Linux x86_64 | 用 `sudo apt install ./kotodama-app-v…-linux-amd64.deb`，或给 `…AppImage` 加执行权限后直接运行。两种包均未签名。 |

macOS 缺少发布证书时只有临时签名。校验下载、系统依赖、配置文件位置和权限见[安装说明](packaging/INSTALL.md)。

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

1. **让模型服务实现[实时模型协议](docs/realtime-model-protocol.md)。** 用 Python 的话，从 [`model_server/`](model_server/README.md) 的模板改起最快，
   里面有一个 vLLM + SenseVoice 的桥接例子；用 Rust 可以参考 [`model_server_stub.rs`](crates/kotodama-gateway/examples/model_server_stub.rs)。
2. **让网关连上它：**

   ```bash
   ./kotodama-gateway --model ws://127.0.0.1:9000
   ```

3. **先看它想做什么。** 客户端默认是演练模式，用真实屏幕，但只打印动作：

   ```bash
   ./kotodama
   ```

4. **确认没问题，再让它动手：**

   ```bash
   ./kotodama --live
   ```

macOS 需要在"系统设置 → 隐私与安全性"里给启动它的终端打开屏幕录制、辅助功能和麦克风权限，改完重开终端。

## 用的时候

| 你想 | 怎么做 |
|---|---|
| 让它停手 | 按 Esc。你自己刚打过字或点过鼠标时按两次，第一次留给你自己的程序 |
| 插话 | 直接开口，它会停下来听 |
| 打字告诉它 | 在客户端的终端里输入 |
| 同意或拒绝一步操作 | 点灵动岛上的按钮，或在终端输入 `y` / `n` |
| 关掉或打开麦克风 | 空闲时点一下灵动岛 |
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

规则都可以改，见 [`policy.example.toml`](config/policy.example.toml)。这套检查按关键字和快捷键匹配，不理解操作的含义，
所以重要的事情请看着它做。

屏幕画面和麦克风音频会发给你接入的模型服务。如果它不在本机上，请确认你信任它，并用 `wss://` 加密连接。
程序只连接证书受操作系统信任的服务器，自建服务的证书怎么配见[加密连接](packaging/INSTALL.md#加密连接wss)。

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

[gateway]
model = "mock"        # 或者 "ws://127.0.0.1:9000"、"wss://你的模型服务"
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

画面只保留最新一帧，模型慢的时候不会越积越多；声音则一段不丢。客户端和网关用 Rust 编写。更多见[架构与低延迟设计](docs/architecture.md)。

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
| [窗口 App 设计](docs/app.md) | App 的结构、JSON 通信和安全规则（开发中） |
| [开发与发布](docs/development.md) | 从源码运行、测试、打包和签名 |

## 许可

[MIT](LICENSE)。屏幕上的光效、圆点球和指针按 Jakub Antalik 的开源组件重画，出处和许可见 [THIRD-PARTY.md](THIRD-PARTY.md)。
