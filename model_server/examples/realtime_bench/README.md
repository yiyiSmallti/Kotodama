# 用 Kotodama 网关跑 Realtime-Bench

[Realtime-Bench](https://github.com/RealtimeAgents/Realtime-Bench) 有 15 个按真实时间计时的电脑操作任务。
这里把网关接成它的代理：

```text
tide（基准） ←HTTP→ play.py（桌面端） ←客户端协议→ kotodama-gateway ←模型协议→ player.py（Claude）
```

`tide run` 每局启动一次 `play.py`，由它再启动网关和 `player.py`。模型准备好之后才看第一眼，所以启动不占任务时间。

## 准备

1. 按基准自己的 `env/README.md` 装好环境。以 root 运行、Apptainer 报 `Requesting capability set` 时，先 `export APPTAINER_USERNS=1`。
2. 编译网关：`cargo build --release -p kotodama-gateway`。
3. 装 Python 依赖：在 `model_server` 里 `pip install -e ".[realtime-bench]"`。
4. 准备 Claude API 密钥：`export ANTHROPIC_API_KEY=...`，费用记在你的账户上。

Claude Code 的云端会话里不能给 `api.anthropic.com` 保存网络密钥，请在自己的 Linux 机器上跑，或改用下面的 `--base-url`。

## 运行

在基准的 `env` 目录里，把 `KOTODAMA` 换成本仓库的绝对路径：

```bash
KOTODAMA=/path/to/Kotodama
BENCH=$KOTODAMA/model_server/examples/realtime_bench
uv run tide run -n 1 --job-name kotodama -i nibbles_level1_eat3 \
  --agent-card $BENCH/kotodama.yaml \
  --agent-command "$(which python) $BENCH/play.py --env {address} --token {token} --logs {agent_dir} --gateway $KOTODAMA/target/release/kotodama-gateway" \
  --ak interaction_mode=streaming
```

- 去掉 `-i` 就跑全部 15 个任务。
- `--agent-command` 里可以加 `--llm 型号` 和 `--effort 档位`，默认是 `claude-haiku-5-5` 和 `low`。改了要同步改 `kotodama.yaml`。
- 用别家的 Anthropic 格式接口，例如 OpenCode：`export LLM_API_KEY=...`，再加
  `--base-url https://opencode.ai/inference/go/anthropic`（Go 订阅）或 `--base-url https://opencode.ai/inference/anthropic`（按量付费）。
  Go 的文档要求发送“典型的编程代理流量”，跑分是否算在内请自己确认。
- 加 `--record` 会录下会话，可以用 `kotodama-train` 导出。
- 用你自己的模型服务：加 `--model ws://HOST:PORT`，这时不启动 `player.py`，也不等模型说话，第一眼立刻开始计时。
- 每局的 `agent/` 目录里有 `player.log`（每次请求的耗时、token 和回复）和 `gateway.log`。

## 和真的客户端不同的地方

- 画面是基准给的截图，默认每秒 1 帧。
- 没有人可以问，所以需要确认的操作由 `play.py` 自动同意，并写进日志。桌面是一次性的沙盒。策略直接拦下的操作仍然拦下。
- 没有声音。基准里用户中途说的话会作为文字转给模型。
- 等待和按住按键最长 10 秒，更长的会返回 `failed`。
