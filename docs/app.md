# 窗口 App 设计

窗口 App 负责启动和管理客户端 `kotodama` 与网关 `kotodama-gateway`，三者用 JSON 通信。截屏、操作和安全检查仍由原来的
程序做，命令行用法不变。

```text
Kotodama App
 ├─ app/                         界面：托盘、输入框、对话记录、设置（NSH，纯 Rust，单独的 Cargo 工作区）
 └─ crates/kotodama-app-core     核心：会话管理、JSON 通信、配置保存（不依赖 NSH，在主工作区里测试）
      ├─ 启动 kotodama-gateway
      └─ 启动 kotodama
```

`app/` 单独成工作区，因为 NSH 要求较新的 Rust，在 Linux 上还要 GTK，不能让它们影响主工作区的编译和 CI。NSH 锁定版本。

## 会话

1. 检查权限和配置。
2. 启动网关：`--listen 127.0.0.1:0 --json --quit-on-eof`。它用 `listening` 事件报告实际地址。
3. 启动客户端：`--gateway ws://<实际地址> --json --quit-on-eof --keep-off-pid <App 的进程号>`。
4. 结束时先让客户端退出（`quit`，超时才强制结束），再关掉网关的标准输入。

- 状态：未运行、启动中、待命、工作中、等待确认、出错。
- App 总是用 `--config` 指明配置文件，不依赖当前目录。
- 意外断开后最多自动重试 3 次，而且一律用演练模式（`--dry-run`）恢复，不会自动回到真实操作。
- 子进程的标准输入由 App 握着，不能让别的子进程继承，否则 `--quit-on-eof` 失效。

## JSON 通信

`--json`：标准输入每行一条命令，标准输出每行一条事件，都是 UTF-8 的 JSON 对象，用 `type` 区分。日志和其他文字只写标准错误。
第一条事件是 `hello`，带协议版本 `v`（现在是 1）和程序版本 `version`。双方都忽略不认识的 `type` 和字段；坏掉的一行只产生
`error` 事件，不结束会话。

App → 客户端：

| 命令 | 字段 | 含义 |
|---|---|---|
| `say` | `text` | 对模型说一句话，可以有换行。**从来不算对确认的回答** |
| `confirm` | `action_id`, `approved` | 回答一个待确认的操作；已经有答案的忽略 |
| `stop` | | 停手 |
| `tool_reply` | `number`, `approved` | 回答一个待批准的工作区工具；已经有答案或过期的忽略 |
| `listen` | `on` | 开关麦克风 |
| `quit` | | 结束会话并退出 |

客户端 → App：

| 事件 | 字段 |
|---|---|
| `connected` | `session_id` |
| `user_text` / `model_text` | `text`, `final` |
| `hearing` | `speaking` |
| `working` | `on` |
| `action` | `action_id`, `action` |
| `action_result` | `action_id`, `status`, `error` |
| `confirm` | `action_id`, `action`, `reason`, `question`, `yes`, `no`（后三个是给人看的文字，和灵动岛一致） |
| `settled` | `action_id`；这个确认已有答案，不论在哪里回答，或已作废 |
| `tool_confirm` | `number`, `name`, `args`, `root`, `timeout_s`；工作区工具要批准，和终端里的 `/allow-tool` 是同一个问题 |
| `tool_settled` | `number`；已回答、过期或作废 |
| `cancelled` | `reason` |
| `turn_done` | |
| `stopped` | `by`：`escape` / `mouse` |
| `escape_once` | 再按一次 Esc 才停手 |
| `mic` | `available`, `on`；灵动岛上切换时也要报告 |
| `permission` | `name`：`screen` / `accessibility` / `microphone`，`granted` |
| `escalated` | `reason` |
| `error` | `message` |
| `ended` | `error`（正常结束时没有） |

网关 → App：`listening`（`addr`）、`session_started` / `session_ended`（`session_id`）、`model_failed`（`message`）、`error`。

确认可以在灵动岛或 App 里回答，以先到的为准，另一边随即消失。

## 口令

App 每次启动会话时生成随机口令，用环境变量 `KOTODAMA_TOKEN` 交给网关和客户端（不放命令行，免得出现在进程列表里）。
两个程序在启动其他线程之前读出它，并从自己的环境里删掉，免得再传给子进程，也不写进日志。

设了口令的网关只接受带 `Authorization: Bearer <口令>` 的 WebSocket 握手，否则回 401，比较时间与内容无关。没设口令时和
以前一样。

## 配置

和命令行共用用户目录里的 `kotodama.toml`。只改动过的项，保留注释、顺序和不认识的内容。先按 `ClientSettings` 和
`GatewaySettings` 校验，再写临时文件并原子替换；文件在读取之后被别人改过就报告冲突，不覆盖。改动在下次会话生效，界面上提示
“重启会话”。

`unsafe_allow_all` 不放进界面；配置里开着时一直显示警告。

## 安全

- 默认演练。切到真实操作要在 App 里确认，并重启会话。
- `--keep-off-pid <PID>`（可以给多次）：模型的点击、拖动、滚动、打字和按键，只要目标是这些进程的窗口就拒绝，动作回
  `failed` 和原因。真实鼠标和虚拟鼠标都适用。判断不了目标时，按拒绝处理。
- App 的窗口在 macOS 和 Windows 上默认不进截图（`capture = false`），所以远程桌面里也看不到它们。需要时在托盘菜单里打开
  “在截图和远程桌面中显示窗口”（`app.toml` 的 `show_in_capture`）。打开后模型也能看到这些窗口，但仍然操作不了。
- 等待确认时，输入的“好”或“y”只是普通消息，同意必须点按钮。终端里的 `y` / `n` 不变。
- 真实操作的开关，要等上面的窗口保护有了测试才出现在界面里。
- 这不是沙箱：真实操作时，模型仍可能通过终端等程序间接改配置或关掉 App。

## 界面

**托盘**：状态、开始 / 结束会话、输入文字…、停手、麦克风、对话记录、设置、在截图和远程桌面中显示窗口、退出。

**输入框**：平时唯一的窗口，灵动岛正下方的一行黑色小框。启动时（可在设置里关掉）、点 App 图标或按全局快捷键（macOS
`Ctrl+Option+K`，其他系统 `Ctrl+Alt+K`，可改）时出现。

- 回车发送后收起，焦点回到原来的窗口；Shift+回车换行，框随内容长高。输入法选词时的回车只上屏，不发送。
- Esc 或点别处收起，保留草稿。急停键也是 Esc，沿用现有规则：刚打过字时第一次留给用户自己的程序，连按两次才停手。
- 没在会话中时回车会开始会话。要录屏、连远程模型或真实操作时，先在框下面请用户确认，不会悄悄开始。
- 工作区工具要批准、灵动岛关着而有操作要确认，或会话出错时，框自己出现，但不抢键盘；处理完自己收起。
- 全局快捷键用不了时（例如 Wayland），从托盘打开。

**对话记录**：只从托盘或输入框里的“查看记录”打开。有对话、动作、日志、待确认的操作和输入框，没有灵动岛时也能完成所有操作。

**设置**：通用、模型、屏幕与声音、控制与安全、权限、高级。模型地址不在本机时，提示画面和声音会发到那里。

**权限（macOS）**：App 主动申请屏幕录制和辅助功能，否则系统设置的列表里找不到它。麦克风需要用途说明，App 和客户端都要有
`com.apple.security.device.audio-input` 签名权限。

## 安装包

macOS `.app`（Developer ID 签名、公证），Windows 安装程序，Linux `.deb` 和 AppImage。客户端和网关随包安装。原来的
命令行压缩包照常发布。
