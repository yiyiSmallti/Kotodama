# 开发与发布

## 从源码运行

需要 Rust 1.89 或更新的版本。

```bash
cargo build --workspace
```

终端 1，启动网关，接内置的 mock 模型并开启录制：

```bash
cargo run -p kotodama-gateway -- --record sessions
```

终端 2，启动客户端。默认用合成画面和演练模式，动作只打印：

```bash
cargo run -p kotodama-client --bin kotodama
```

带上真实截屏、麦克风、喇叭和屏幕提示，并真的操作桌面：

```bash
cargo run --release -p kotodama-client --features native,mic,speaker,overlay --bin kotodama -- --screen native --live --mic
```

Linux 编译这些特性需要系统库：
`libwayland-dev libpipewire-0.3-dev libdbus-1-dev libgbm-dev libegl-dev libclang-dev libxcb1-dev libxcb-randr0-dev libasound2-dev libx11-dev`。

`--audio-file x.wav` 可以用一个 16-bit WAV 文件代替麦克风，方便测语音检测和打断。

### 窗口 App

`app/` 是独立的 Cargo 工作区。NSH 0.11.0 需要 Rust 1.97 或更新版本，Linux 还需要 GTK 4 的开发包。
从仓库根目录用临时配置启动，默认使用 mock 模型、合成画面和演练模式：

```bash
cargo build --locked -p kotodama-client -p kotodama-gateway
dir=$(mktemp -d)
printf '[client]\nscreen="synthetic"\nlive=false\nmic=false\nspeaker=false\nkill_switch=false\n[gateway]\nmodel="mock"\n' > "$dir/kotodama.toml"
export KOTODAMA_CLIENT="$PWD/target/debug/kotodama"
export KOTODAMA_GATEWAY="$PWD/target/debug/kotodama-gateway"
cd app
cargo run --locked -- --config "$dir/kotodama.toml"
```

开发时用上面的环境变量指定两个程序。安装后，macOS 在 `Kotodama.app/Contents/Helpers/` 找它们，
Windows 和 Linux 在 App 可执行文件所在目录下的 `nsh/assets/bin/` 找。客户端需要支持 `--keep-off-pid` 才能启动会话。
配置路径也可用 `KOTODAMA_CONFIG` 指定，默认用用户配置目录里的 `kotodama.toml`。
同目录的 `app.toml` 中可设 `hotkey = "Ctrl+Option+K"`（其他系统用 `Ctrl+Alt+K`）。
用远程桌面时看不到 App 的窗口，可设 `show_in_capture = true`，或在托盘菜单里打开。
在 `app/` 下单独运行 `cargo fmt --all --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings`、
`cargo test --locked --workspace` 和 `cargo build --locked --workspace`。

### 由别的程序启动

别的程序（例如窗口 App）启动客户端或网关时，请加上 `--quit-on-eof`，并把子进程的标准输入接成管道，一直握着不关。
那个程序退出或崩溃时，系统会关掉管道，客户端和网关就跟着退出，不会留在后台继续截屏：

- 客户端先松开按键、和网关道别，6 秒内没结束就强制退出。
- 网关不再接受新连接，最多等 5 秒让会话收尾、写完录像。

握管道的那一端不要被其他子进程继承，否则管道关不上。不加这个参数时，行为和以前一样。

## 测试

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

### 会话控制与暂停草稿

App 用 `--json` 驱动客户端时，每行发送一个完整对象。下表以关闭为例，开启时把 `on` 改为 `true`。用回传事件更新界面，保留未获确认的草稿。终端斜杠命令由客户端解析，不能直接当成 App 的 `say` 内容。

| 终端 | App → 客户端 | 核对结果 |
|---|---|---|
| `/mic off`、`/mic on` | `{"type":"listen","on":false}` | `mic` 事件报告 `available` 和实际的 `on`。协商路由后，在没有未完语音时关麦应保留任务和播报 |
| `/speaker off`、`/speaker on` | `{"type":"speaker","on":false}` | `speaker` 事件报告同样两项。关播报清空播放队列，保留收音、动作和待确认项，重新打开不补播 |
| `/stop` | `{"type":"stop"}` | 即使两路声音都关闭，也要取消在途和排队的工作 |

开关只控制本会话已有的输入或播放器。未协商路由时，关麦仍会停手。浮层停手或兼容旧网关而触发的关麦停手会发 `island_stop`，单纯设备变化不发。详见[麦克风与播报](realtime-model-protocol.md#麦克风与播报)。

同版本 App、客户端和网关使用带 `receipt` 的 `submit`，收到匹配的 `text_accepted` 后再确认发送。测试[直连任务控制](realtime-model-protocol.md#直连任务控制)时，分别核对键入查进度不丢回执、临时提问后原任务等待继续、停手后不能恢复。

在正式操作模式检查 [TaskNote](realtime-model-protocol.md#暂停任务摘要-tasknote)。只有收到 `paused_task` 且能核对原话、修正和回执时才可保留进度。缺少摘要、尚有审批或动作未结、已有未发送草稿时不能覆盖输入框。“保留进度并结束”应只生成可编辑草稿并结束旧连接，不自动重连、发送、续额或复用批准。

### 协作功能的隔离测试

从仓库根目录运行以下定向测试。Rust 单元测试覆盖控制口令、动作格式、暂停摘要、临时提问、提前动作、回顾筛选和长任务审查。最后一条使用本机回环、合成音频和演练执行器检查两路开关与停手。

```bash
cargo test --locked -p kotodama-proto --lib
cargo test --locked -p kotodama-app-core --lib handoff::
cargo test --locked -p kotodama-gateway --lib -- cooperation:: aside:: during_speech:: early_nav:: recall:: perception:: continuation:: audio_routes::
cargo test --locked -p kotodama-client --test live_controls
```

以下命令从仓库根目录执行。先在 Python 虚拟环境中安装 `model_server` 的开发依赖。测试只使用回环服务、合成音视频和演练客户端，不截取当前桌面，也不操作实际应用。

```bash
cargo test --locked --manifest-path app/Cargo.toml --workspace
cargo build --locked -p kotodama-client -p kotodama-gateway
python -m pip install -e './model_server[dev]'
python -I -S packaging/test_collaboration.py --check-budget
python packaging/test_live_bridge.py --check-speech-stop
```

第一项脚本以兼容 Chat Completions 的本机测试服务检验直连、纠正、确认与额度。去掉 `--check-budget` 可跳过实际的一分钟计时，Token 限额仍会测试。第二项使用脚本识别器和视觉模型核对语音未结束时的标注、画面变化、修正和停手。用 `--gateway` 和第一项的 `--client` 可直接测试打包后的程序。

macOS 还可以用系统 Vision 识别合成按钮。该测试会在审批前把“保存”换成“删除”，并检查过期的点击是否被拦下。

```bash
python packaging/test_local_ocr.py
KOTODAMA_OVERLAY_PREVIEW=/tmp/kotodama-overlay.jpg cargo test --locked -p kotodama-overlay --lib preview::render_fixture
```

### 测试 Mac 本机听写

Mac 命令行包和 App 均附带 `kotodama-speech`。请使用同一构建的网关和语音助手，放在同一目录。以下两项语音测试需要 macOS 26 及以上、已安装的简体中文听写资源、Tingting 语音和上文的 Python 开发依赖。测试使用合成音视频和回环接口，不截屏、不开麦、不播放声音，也不下载语言包。

```bash
cargo build --locked -p kotodama-gateway
packaging/build-speech.sh target/debug/kotodama-speech
codesign --force --sign - target/debug/kotodama-speech
target/debug/kotodama-speech --check zh-CN
python -B packaging/test_mac_speech.py --gateway target/debug/kotodama-gateway --require-preview
python -B packaging/test_mac_stream.py --gateway target/debug/kotodama-gateway --require-language
python -B packaging/test_mac_navigation.py --gateway target/debug/kotodama-gateway
```

- `test_mac_speech.py` 用 `--require-language` 检查临时字幕、最终转写、非静音的朗读数据和本机停手。换成 `--require-preview` 还会换图并延迟首帧和答复，检查高亮续期、清除和朗读中插话。每个问题只请求一次，停手后不再输出音频或追加请求。
- `test_mac_stream.py` 模拟 GLM-5.3-Flash 的 SSE 回复，先发完整首句，等收到非静音音频后再发后文。检查最终文字、用量、打断后迟到的数据、输出重连后没有旧语音，以及服务明确拒绝流式参数时回退到普通 JSON。
- `test_mac_navigation.py` 需要已安装的简体中文听写和 Tingting 语音。它用合成页面和合成语音验证打开计算器、切换标签、点击详情和滚动在说完前各发出一次。检查后续问题使用新页面、否定句不下发动作、弹窗消失后按顺序发送两帧、测试验证码留在本机。默认只连接模拟服务。加 `--live` 会将检查通过的合成图文交给本机 Magpie 的 GLM-5.3-Flash，可能由上游计费。两种模式都不操作真实桌面。

两项都检查请求不含音频，不执行桌面动作。脚本使用自定义断句设置，未启用说话时预取。测 App 包时，把 `--gateway` 指向 `Kotodama.app/Contents/Helpers/kotodama-gateway`。

联调 [Mac 提前动作](realtime-model-protocol.md#mac-提前动作)时，分别测试 `speech_prefetch`、`early_scroll` 和 `early_navigation`。预取只发模型请求。两个提前动作开关同时打开时，交换最终转写和动作回执的到达顺序，核对首步只发一次。改口、画面过期、需审批或回执不明时，检查没有重复操作。

验证[画面回顾](realtime-model-protocol.md#画面回顾与隐私)时，用合成弹窗和可检查请求体的测试接口。未启用 `visual_recall`、未明确询问过去画面、历史图不可核验或本机 OCR 检出敏感内容时，请求中都不应有历史图。允许回顾时检查图片顺序为历史图、当前图，回复不得触发动作或标注。不要用真实私人画面做测试。

### 通用浏览长任务

在 Mac 上使用安装了 Pillow、websockets 的开发环境。以下示例在模拟文档里逐站浏览并读出最终凭证，检查动作、回执和实际使用的画面，不接管桌面。每次运行会输出独立目录，`--audit` 可离线复核。

```sh
python -B packaging/test_mac_journey.py --gateway target/debug/kotodama-gateway --steps 193 --seed 42
python -B packaging/test_mac_journey.py --audit /path/to/kt-journey-RUN
```

脚本只发一个初始任务，不发送“继续”。`--steps 132` 覆盖第 64、128 步后的续跑。上例要求实际下发第 193 步，覆盖[滚动审查](realtime-model-protocol.md#直连长任务的滚动审查)。`--steps` 指定模拟点击次数，不能用来推断真实任务的完成率或总步数上限。混合输入、画面循环、进展不足和审批中断由 `continuation::` 单元测试另行覆盖。

成功后，`result.json` 的 `task_ms` 从指令发出算到收到结束事件，排除启动和离线复核。`dispatch_ms` 统计每一步有效模型答复交给网关到模拟客户端收到动作的间隔，包含本机回环传输。用 `--live` 时，`upstream_total_ms` 统计等待模型服务的时间，`non_model_ms` 包括回执、生成模拟画面、等待新帧和网关处理。异常提议保留给网关自行判断，测试程序不会代它重试或修改坐标。只有最后一条有效提议和实际单击、页面目标及成功回执全部匹配才计入步数。

带 `--gateway` 默认走回环模拟服务，省略它只测试脚本自身。仅在允许真实模型费用时加 `--live` 和 `--gateway`。这会把合成图文交给 `127.0.0.1:3425` 上的 `glm/glm-5.3-flash`，可能转发至上游。

### 检查 Mac 音频设备

单元测试覆盖设备重连、录音权限丢失、静音边界和播放回声。协商 `audio_routes` 后，断开输入应丢弃未完的语音段。每个输出断开事件应对应一条 `audio_route_ack`，重连后下一轮仍能出声。

`packaging/test_mac_audio_routes.py` 只依赖 Python 标准库。`--self-test` 使用模拟数据，可跨平台运行。以下命令均不开麦。

```bash
python3 -B packaging/test_mac_audio_routes.py --self-test
python3 -B packaging/test_mac_audio_routes.py
python3 -B packaging/test_mac_audio_routes.py --watch
```

无参数时只读 CoreAudio 设备数量和默认采样率。用 `--watch` 时可手动切换蓝牙耳机或插拔 USB 设备，对照 `notified` 和 `changed` 查看系统通知与实际变化。**仅 `--check-input` 会打开真实麦克风**，可能触发权限提示或蓝牙模式切换。它报告帧数、均方根电平和 `null_capture`，不保存录音。系统路由正常仍需在客户端另测重连、外放回声和插话。

## 窗口 App 打包

在目标系统上准备 Bash、jq、[NSH 0.11.0](https://github.com/longbridge/nsh/releases/tag/v0.11.0) 和上面的 Rust 编译环境。
核对对应的 `.sha256` 再解压，保留整个 NSH 目录，把其中的 `bin` 加到 `PATH`。各平台还需要以下工具。

| 平台 | 准备 |
|---|---|
| macOS | Xcode 和 macOS SDK 26 或更新版本，可用 `packaging/build-speech.sh --check-sdk` 检查。运行 `rustup target add aarch64-apple-darwin x86_64-apple-darwin` |
| Windows x86_64 | Git Bash、MSVC、Inno Setup 6，解包测试用的 [innounp 2](https://github.com/jrathlev/InnoUnpacker-Windows-GUI/releases/tag/ui_2_2_14) 放在 `PATH` 上 |
| Ubuntu 24.04 x86_64 | 上面的客户端开发包、`libgtk-4-dev`、`dpkg-deb` 和 [appimagetool](https://github.com/AppImage/appimagetool/releases/tag/1.9.1)（放到 `PATH` 或设 `NSH_APPIMAGETOOL`） |

在仓库根目录执行 `packaging/app.sh`。脚本先用和命令行包相同的 `native,mic,speaker,overlay` 特性编译客户端，
再用 NSH 构建窗口 App。`app/icon.svg` 是图标源文件，打包时自动转换。产物在 `dist/`，以 `kotodama-app-v` 开头。

- macOS 生成通用 ZIP，先签客户端、网关和本机听写助手，再签 App。只有客户端和 App 有麦克风权限。App 的最低系统版本为 macOS 14，本机听写要求 macOS 26 或更高版本。
  不设 `MACOS_SIGN_IDENTITY` 就用 ad hoc 签名。设为 Developer ID 时启用安全时间戳。本地脚本不提交公证。
- Windows 生成当前用户的安装程序。Linux 用同一份 NSH AppDir 生成 AppImage 和 Debian 包，
  Debian 包和启动命令都叫 `kotodama-app`，不占用命令行的 `kotodama`。
- 每个包都解到临时目录，检查布局，给两个子程序传临时配置和 `--version`，不安装或启动窗口。
  macOS 还检查通用架构、`codesign --verify --deep --strict` 和各架构的签名权限。

## 发布新版本

1. 以根目录 `Cargo.toml` 的 `workspace.package.version` 为准，同步 `app/Cargo.toml`、`app/nsh.json` 的版本，
   递增 `nsh.json` 的 `build`。在根目录和 `app/` 分别运行 `cargo check` 更新两份锁文件。打包时会核对三处版本和发布标签。
2. 修改打包文件的 PR 会试打三个平台的包，不发布。检查各平台的 CI 和安装包后，打对应的 `vX.Y.Z` 标签。
   原有命令行包仍用 `packaging/package.sh`，例如 `packaging/package.sh linux-x86_64 x86_64-unknown-linux-gnu`。
3. [发布工作流](../.github/workflows/release.yml) 将 App 安装包、命令行压缩包、Python 包和 `SHA256SUMS`
   一起上传到 GitHub Release，并自动生成发布说明。核对资产和校验值，在发布说明中注明签名和公证情况。

macOS 在 GitHub Secrets 配好 `MACOS_CERTIFICATE_P12`（base64）、`MACOS_CERTIFICATE_PASSWORD`、`MACOS_SIGN_IDENTITY`
后用 Developer ID 签名，否则只做 ad hoc 签名。另有 `APPLE_ID`、`APPLE_TEAM_ID`、`APPLE_APP_PASSWORD` 时，
CI 将两个 ZIP 分别提交公证，给 App 装订并验证公证票据后重新压缩。PR 不使用这些凭据。Windows、Linux 包未签名。
各系统的安装和权限见[安装说明](../packaging/INSTALL.md)。
