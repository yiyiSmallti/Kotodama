# Kotodama 安装与运行

压缩包里有：

| 文件 | 作用 |
|---|---|
| `kotodama` | 桌面客户端：推屏幕和麦克风，执行模型的动作 |
| `kotodama-gateway` | 网关：连接客户端和你的实时模型服务 |
| `kotodama-train` | 把录制的会话导出成训练数据 |
| `kotodama.toml` | 配置文件，放在可执行文件旁边就会被读到 |
| `policy.example.toml` | 安全策略的全部字段 |

## 运行

```bash
./kotodama-gateway                 # 读 kotodama.toml 的 [gateway]；默认用内置的 mock 模型
./kotodama                         # 读 [client]；默认 live = false，只打印动作不真操作
```

改 `kotodama.toml` 里的 `model = "ws://你的模型服务:9000"`，然后在确认无误后把 `live = true`。
命令行参数会覆盖配置文件，例如 `./kotodama --live`、`./kotodama-gateway --model ws://gpu:9000`。
`--print-config` 打印实际生效的配置。

## 各平台注意

**macOS**
- 第一次运行如果提示"无法验证开发者"（没有公证的构建会这样），执行
  `xattr -d com.apple.quarantine kotodama kotodama-gateway kotodama-train`，或在"系统设置 → 隐私与安全性"里点"仍要打开"。
- 需要在"系统设置 → 隐私与安全性"里给**启动它的终端**（Terminal / iTerm）授予：屏幕录制、辅助功能（控制鼠标键盘、急停）、麦克风。

**Windows**
- SmartScreen 提示"未知发布者"时点"更多信息 → 仍要运行"。
- 以管理员身份运行的窗口，普通权限的 `kotodama` 控制不了（系统限制）。

**Linux**
- 在 Ubuntu 24.04 上构建，需要 glibc 2.39 以上（Ubuntu 24.04、Debian 13、Fedora 40 及更新的版本）。
- 需要 X11 会话（Wayland 下截屏走 PipeWire 门户，鼠标控制和急停不可用）。
- 运行时依赖：`libxcb1 libxcb-randr0 libx11-6 libasound2 libpipewire-0.3-0 libdbus-1-3 libgbm1 libegl1 libwayland-client0`，
  一般桌面发行版都已自带。
