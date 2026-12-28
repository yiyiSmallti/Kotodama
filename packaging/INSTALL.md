# Kotodama 安装与运行

## 窗口 App

下载文件名以 `kotodama-app-v` 开头的包和同一版的 `SHA256SUMS`。用 `shasum -a 256 文件名`（macOS）、
`Get-FileHash 文件名`（PowerShell）或 `sha256sum 文件名`（Linux）核对。只运行来源可信、校验值相符的文件。

- **macOS 14 及以上**。Apple 芯片和 Intel 共用一个 ZIP。解压后把整个 `Kotodama.app` 拖到“应用程序”，打开后看菜单栏。
  在“系统设置 → 隐私与安全性”中，给 **Kotodama** 开屏幕录制（共享屏幕）和辅助功能（控制和急停），
  需要语音输入时再允许麦克风。改完权限退出并重开 App。缺少发布证书时仅有 ad hoc 签名，缺少公证凭据时未公证；
  被系统拦截时可在同一设置页选择“仍要打开”。
- **Windows x86_64**。运行 `…-setup.exe`，安装到当前用户，从开始菜单打开 Kotodama。安装程序未签名，
  SmartScreen 可能提示未知发布者。语音输入需要在“隐私和安全性 → 麦克风”中允许桌面应用访问。
- **Linux x86_64**。两种包都未签名，需要 glibc 2.39、GTK 4.14 或更新版本和下文列出的客户端运行库。
  在 Ubuntu 24.04 等系统上用 `sudo apt install ./kotodama-app-v…-linux-amd64.deb`（换成实际文件名），
  从应用菜单或用 `kotodama-app` 启动。也可用 `chmod +x 文件名.AppImage` 后运行 `./文件名.AppImage`。
  Wayland 截屏需要在系统弹窗中选择要共享的画面，控制桌面请用 X11。

客户端和网关都在 App 里，开始会话时自动启动。先用 mock 模型和演练模式试用。App 读写的 `kotodama.toml` 在
macOS 的 `~/Library/Application Support/kotodama/`、Windows 的 `%APPDATA%\kotodama\` 或 Linux 的
`$XDG_CONFIG_HOME/kotodama/`（默认 `~/.config/kotodama/`）。要使用命令行或导出训练数据，另下命令行压缩包。

## 命令行压缩包

压缩包里有：

| 文件 | 作用 |
|---|---|
| `kotodama` | 桌面客户端：推屏幕和麦克风，执行模型的动作 |
| `kotodama-gateway` | 网关：连接客户端和你的实时模型服务 |
| `kotodama-train` | 把录制的会话导出成训练数据 |
| `kotodama-speech` | 仅 macOS 包附带。直连本机听写助手，请保留在网关旁 |
| `kotodama.toml` | 配置文件，放在可执行文件旁边就会被读到 |
| `policy.example.toml` | 安全策略的全部字段 |
| `virtual-mouse.md` | 虚拟鼠标：你和模型怎么同时用一台电脑，各系统有哪些限制 |

## 运行

```bash
./kotodama-gateway                 # 读 kotodama.toml 的 [gateway]；默认用内置的 mock 模型
./kotodama                         # 读 [client]；默认 live = false，只打印动作不真操作
```

命令行包的示例配置启用真实屏幕和麦克风。想用键盘试用时，先把 `[client]` 下的 `mic` 改为 `false`。只想看测试画面时，再将 `screen` 改为 `"synthetic"`。

把 `[gateway]` 下的 `model` 改为 `"local"`，保留真实屏幕和演练模式，就可以试“圈出保存按钮”。macOS 和 Windows 使用系统识字，Linux 需要 Tesseract 和相应语言包。使用实时模型时，可设为 `"ws://127.0.0.1:9000"`。也可以用 `"direct"` 并配置 `api_base` 和 `api_model`。演练时仍会向所选服务发送画面。核对服务和操作权限后再决定是否把 `live` 改为 `true`。
命令行参数会覆盖配置文件。真实操作必须使用真实屏幕，测试画面只允许演练。例如 `./kotodama --screen native --live`、`./kotodama-gateway --model ws://gpu:9000`。
`--print-config` 打印实际生效的配置。

模型有自己的指针，不动你的光标，你可以同时在别的窗口里干活。想让它停手，按 Esc；你自己正在打字、点鼠标时按两次。
屏幕顶部中间的小岛显示它在听、在想还是在做，要你同意的动作在那里点；收起时点一下它可以切换麦克风，展开时请点麦克风按钮。

## Mac 本机听写

macOS 26 及以上且已安装对应的系统语音资源时，直连网关可在本机转写。可用 `./kotodama-speech --check zh-CN` 检查。指定 `speech_language = "zh-CN"`、`"zh-TW"` 或 `"en-US"` 时不向模型 API 传音频，识别后的文字和截图仍会发给模型。默认 `"auto"` 优先使用已设置的 `KOTODAMA_TRANSCRIPTION_MODEL`，此时音频交给同一 API。未设置时，Mac 在本机使用系统首选语言。无需转写可选 `"off"`。

Mac App 中选择“模型 → 直连 API”即可设置。若已运行本机 Magpie，可点“Magpie · GLM-5.3-Flash”填入连接信息。模型推理是否在本机取决于所选服务。使用语音需单独开启麦克风。开启“说话打断模型”时可以中途直接改口。在浮层或输入框点“停手”将保留会话。

## 加密连接（wss）

屏幕画面和麦克风声音会经过两段连接：客户端 → 网关（`gateway`）、网关 → 模型服务（`model`）。
`ws://` 不加密，只适合本机或可信的网络；两段都可以写成 `wss://`，用 TLS 加密。

- 网关自己只监听 `ws://`。客户端要用 `wss://` 连它，得在网关前面放一个终结 TLS 的反向代理（Caddy、nginx 等）。
- 信任的是**操作系统里的根证书**，证书里的名字（域名或 IP）要和 URL 对得上。没有跳过校验的选项。
- 自己的 CA：把 CA 证书装进系统的信任库就行（macOS 钥匙串里要设为"始终信任"）。
- 也可以用环境变量 `SSL_CERT_FILE` 指定一个 PEM 文件。它会**代替**系统的根证书，不是追加。
- 自签名证书也要这样先被信任，而且必须是 `CA:FALSE`（`openssl req -x509` 默认生成 `CA:TRUE`，会被拒绝），
  并在 `subjectAltName` 里写上域名或 IP。

## 各平台注意

**macOS**
- 第一次运行如果提示"无法验证开发者"（没有公证的构建会这样），执行
  `xattr -d com.apple.quarantine kotodama kotodama-gateway kotodama-train`，或在"系统设置 → 隐私与安全性"里点"仍要打开"。
- 需要在"系统设置 → 隐私与安全性"里给**启动它的终端**（Terminal / iTerm）授予：屏幕录制、辅助功能（控制鼠标键盘、急停）、麦克风。
  改完权限要重开终端。

**Windows**
- SmartScreen 提示"未知发布者"时点"更多信息 → 仍要运行"。
- 以管理员身份运行的窗口，普通权限的 `kotodama` 控制不了（系统限制）。
- 模型干活时 `kotodama` 会挂一个键盘钩子，用来分清哪个键是你按的，好让两边互不打扰。少数杀毒或反作弊软件可能因此提示。

**Linux**
- 在 Ubuntu 24.04 上构建，需要 glibc 2.39 以上（Ubuntu 24.04、Debian 13、Fedora 40 及更新的版本）。
- 需要 X11 会话（Wayland 下截屏走 PipeWire 门户，鼠标控制、急停和屏幕上的提示不可用）。
- 屏幕上的提示需要窗口管理器开着合成（Xfce、MATE 默认开着；没有的话可以装 `picom`）和一套中文字体（例如 `fonts-noto-cjk`）。
  GNOME、KDE、Cinnamon 自己画桌面，提示会被截进模型看到的画面，所以默认不显示；要显示就写 `overlay = "on"`。
- 运行时依赖：`libxcb1 libxcb-randr0 libx11-6 libasound2 libpipewire-0.3-0 libdbus-1-3 libgbm1 libegl1 libwayland-client0`，
  一般桌面发行版都已自带。
