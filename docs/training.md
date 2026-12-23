# 录制与训练数据

网关加上 `--record DIR` 后，会按会话录下所有数据，`kotodama-train` 再把它们变成训练样本。

> [!WARNING]
> 录制内容包括屏幕画面、麦克风原始音频和你输入的文字，可能含有密码等隐私。共享或拿去训练之前，请先检查一遍。

每个会话一个目录：

```
sessions/<session_id>/
  meta.json          流配置、模型、时长、延迟汇总
  events.jsonl       帧、音频偏移、VAD、用户输入、模型动作、安全判定、确认、执行结果、打断 …（统一网关时间轴）
  frames/00000042.jpg
  crops/00000003.jpg 模型要过的 1:1 高清裁剪
  audio_in.pcm       16 kHz s16le 原始麦克风音频
```

下面的命令用的是下载包里的程序；从源码运行时，把 `./kotodama-train` 换成 `cargo run -p kotodama-train --`。

```bash
./kotodama-train stats sessions
```

```bash
./kotodama-train export sessions --out dataset
```

```bash
./kotodama-train wav sessions/<id> --out mic.wav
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
