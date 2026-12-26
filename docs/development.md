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

### 协作功能的隔离测试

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

Mac 命令行包和 App 均附带 `kotodama-speech`。从源码调试时，先构建网关，再将听写助手放在网关旁。以下测试需要 macOS 26 及以上、已安装的简体中文听写资源、Tingting 语音和 Python 开发依赖。测试只使用合成音频和临时的本机 Chat Completions 测试服务，不开麦、不播放声音、不下载语言包。

```bash
cargo build --locked -p kotodama-gateway
packaging/build-speech.sh target/debug/kotodama-speech
codesign --force --sign - target/debug/kotodama-speech
target/debug/kotodama-speech --check zh-CN
python packaging/test_mac_speech.py --gateway target/debug/kotodama-gateway --require-language
# 同进程换一张合成图，延迟首帧，验证说完前高亮正确按钮且结束后清除
python packaging/test_mac_speech.py --gateway target/debug/kotodama-gateway --require-preview
```

脚本会检查句中临时字幕、完整转写、只请求一次模型、本机识别停手以及没有向模型上传音频。运行正式包验收时，可将 `--gateway` 指向 `Kotodama.app/Contents/Helpers/kotodama-gateway`。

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
