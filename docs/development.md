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

未指定程序时，App 在自身可执行文件旁找客户端和网关。客户端需要支持 `--keep-off-pid` 才能启动会话。
配置路径也可用 `KOTODAMA_CONFIG` 指定，默认用用户配置目录里的 `kotodama.toml`。
同目录的 `app.toml` 中可设 `hotkey = "Ctrl+Option+K"`（其他系统用 `Ctrl+Alt+K`）。
在 `app/` 下单独运行 `cargo test --locked --workspace`。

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

## 发布新版本

打 `vX.Y.Z` 标签就会触发 [`.github/workflows/release.yml`](../.github/workflows/release.yml)：三个平台各自编译
（带 `native,mic,speaker,overlay`）、打包、冒烟测试，再连同 Python wheel 和 `SHA256SUMS` 发到 GitHub Release。
改到打包相关文件的 PR 只构建不发布。本地打包：`packaging/package.sh linux-x86_64 x86_64-unknown-linux-gnu`。

签名不是必须的，但没签名时用户第一次打开会被拦一下：

| 平台 | 不签名会怎样 | 怎么签 |
|---|---|---|
| macOS | 构建时做 ad-hoc 签名，Apple 芯片能跑；但下载后 Gatekeeper 会拦，要 `xattr -d com.apple.quarantine` 或在设置里放行 | 在仓库 Secrets 配 `MACOS_CERTIFICATE_P12`（base64）、`MACOS_CERTIFICATE_PASSWORD`、`MACOS_SIGN_IDENTITY`（Developer ID Application），再加 `APPLE_ID`、`APPLE_TEAM_ID`、`APPLE_APP_PASSWORD` 就会自动公证。需要 Apple 开发者账号（99 美元/年） |
| Windows | SmartScreen 提示"未知发布者"，点"仍要运行"即可 | 需要代码签名证书（如 Azure Trusted Signing），工作流里还没接 |
| Linux | 无影响 | 不需要；`SHA256SUMS` 用来校验下载 |
