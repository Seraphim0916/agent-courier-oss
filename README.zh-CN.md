<div align="center">

# agent-courier

<img src="docs/hero.zh-CN.png" alt="agent-courier 监视信箱目录，把文件版本记进 SQLite 账本，并通过八种可注册的适配器唤醒本机的 coding agent" width="820"/>

[![license](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![rust](https://img.shields.io/badge/rust-1.89%2B-4c9aff)](Cargo.toml)
[![version](https://img.shields.io/badge/version-0.1.0-4c9aff)](Cargo.toml)

[English](README.md) · [繁體中文](README.zh-TW.md) · **简体中文** · [日本語](README.ja.md) · [한국어](README.ko.md)

</div>

## Agent Courier 是什么？

Agent Courier 会监视放任务文件的目录，并告诉本机的 coding agent 哪些文件需要处理。文件会一直留在自己的信箱里。每次投递选了哪些版本，都会记在 SQLite 账本中，所以重新扫描时分得出哪些是新的请求、哪些早就派送过了。

它是文件系统上的收件箱信使，也是不打扰人的唤醒守护进程：不会移动你的文件，投递结果不明时也不会盲目重试。

## 先试用，不发送任何消息

请使用 Rust 1.89 以上版本。在 workspace 根目录、锁定的依赖已经在本机备好的情况下，运行：

```sh
cargo test --workspace --offline
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo run --offline -- --help
```

接着准备配置文件：

1. 从[带注释的示例](contrib/config/config.example.toml)开始。
2. 复制一份自己用的 `config.toml`，用 `chmod 600` 限制为只有所有者能访问，并只保留你打算使用的 target。
3. 把示例路径与合成的会话标识符换掉。源代码里保留的示例 UUID 同样是合成的。
4. 另外选一个状态目录，而且要放在所有受监视目录之外。
5. 接上适配器之前，先检查你自己的排除规则。

```sh
cargo run --offline -- --config ./config.toml check-config --json
```

这项检查只验证静态配置，不会启动守护进程。配置文件有效，不代表某个桌面应用或 CLI 真的收得到消息。启用投递之前，请先用一次性的信箱与测试用 agent 试过。

## 投递模型

- 扫描器会对写入做去抖动（debounce），再把符合条件的文件版本冻结成一个批次。
- 派送器会先记下保留记录，才调用配置好的适配器。“传输层已接受”与“确认已送达”是两个不同的事件。
- 结果不明时，target 可能会被禁用。恢复之前请先检查该 target 与账本。盲目重试可能造成重复作业。
- `daemon --once` 会真的扫描一轮，而且可能发出通知。`fast-forward-seen --dry-run` 则只预览会略过哪些文件，不会更新账本。

## 命令

每条命令都接受全局选项 `--config <PATH>`（或环境变量 `AGENT_COURIER_CONFIG`）。完整说明请运行 `agent-courier <command> --help`。

| 命令 | 用途 |
| --- | --- |
| `daemon [--once]` | 运行唯一的常驻收件箱监视与投递程序。`--once` 只跑一轮扫描与派送就结束。 |
| `check-config [--json]` | 验证配置文件语法与静态的安全性不变量，不启动守护进程。 |
| `doctor [--json]` | 诊断配置、SQLite WAL 账本、受监视的收件箱，以及适配器的可执行文件。 |
| `status [--json]` | 查看健康状态、熔断器状态、滚动速率用量与安全性略过计数。 |
| `register --id <ID> --inbox <DIR> --session <ID> --adapter <KIND>` | 在配置文件里注册或更新一个信箱 target；守护进程若正在运行，会实时重新加载。 |
| `baseline --target <ID> [--snapshot <FILE> \| --live]` | 把当前符合条件的收件箱版本钉进 SQLite，不发送任何通知。收件箱不是空的时候必须提供 `--snapshot`，内容是经过验证的 JSON 数组，列出文件名与 SHA-256。`--live` 则是请运行中的守护进程接手一个新的空信箱。 |
| `fast-forward-seen [--mailbox <ID>] [--dry-run]` | 把收件箱里现有的文件全部标记为已看过，不发通知。默认应用到所有 target。 |
| `unhalt <TARGET> [--dry-run] [--json]` | 重置某个 target 已禁用的熔断器，并自动备份状态。 |
| `prune-retired --target <ID> [--dry-run \| --apply]` | 预览要移除哪些健康记录与告警，对象是已退役且完全没有批次历史的信箱。`--apply` 会在守护进程离线时备份 SQLite 并移除符合条件的数据行。 |
| `bridge [--target <ID>] <claude-socket \| agy-sidecar \| agy-opener>` | 运行每个会话专属的常驻桥接，绑定 `<state_dir>/bridges/<target>.sock`（权限 `0600`）；或以 `agy-opener` 监管各项目的 Antigravity worker。 |
| `shim <claude-socket \| agy-sidecar>` | 内置的单次 NDJSON shim，供外部运行使用。刻意不提供令牌标志，以免通过 `ps` 外泄。 |
| `grok-send --thread <UUID> --title <TITLE>` | 通过 Beta Agents Window 发一条消息给某个 Grok Build 席位。文本来自 `--text-file` 或标准输入，绝不从 argv 传入。输出一行 JSON。 |
| `worker <open \| add \| send \| close \| list>` | 打开、注册、发消息、关闭与列出各项目的 worker。 |

### `register` 的选项

`--adapter` 可以是 `codex-ws`、`codex-cli`、`claude-cli`、`agy-cli`、`grok-cli`、`grok-agent-host`、`local-bridge` 或 `ndjson-exec`。

| 选项 | 用途 |
| --- | --- |
| `--ws-url <URL>` | 本机回环 WebSocket URL，供 `codex-ws` 使用，或供 `agent-serve-ws` 模式的 `grok-cli` 使用 |
| `--program <PROGRAM>` | 可执行文件，或外部的 NDJSON shim 程序 |
| `--bridge-socket <PATH>` | `local-bridge` 的自定义桥接 socket 路径 |
| `--grok-socket <PATH>` | `grok-agent-host` 使用的 Grok Build agent-host Unix socket 路径 |
| `--writable-root <DIR>` | `codex-ws` 额外的可写入目录根；可重复指定 |
| `--arg <ARG>` | 传给 `ndjson-exec` 或 CLI 适配器的额外参数；可重复指定 |
| `--workdir <DIR>` | 无头 CLI 适配器的工作目录 |
| `--state-dir <DIR>` | 创建全新配置文件时使用的状态目录 |
| `--role <ROLE>`、`--controller <ROLE>` | 盖在指针行上的收件者角色与主控者角色。省略时沿用既有 target 的值。 |

信箱 ID 必须符合 `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`，`--inbox` 必须是绝对路径。

### `grok-send` 的退出码

| 退出码 | 意义 |
| --- | --- |
| 0 | 已发送，或 dry run 通过 |
| 1 | 错误：输入有误、文本文件无法读取，或未设置 `HOME` |
| 2 | 用法错误 |
| 3 | 忙碌中 |
| 4 | 输入框里有别人的草稿 |
| 5 | 对话尚未加载：没有窗口、应用没在运行，或标题始终对不上 |
| 6 | 已证明没有发送 |
| 7 | 投递结果不明 |
| 8 | 内容已存在：对话记录里已经有完全相同的文本，所以没有发送。要再发一次请加上 `--allow-duplicate`。 |

每次运行（包含 `--dry-run`）都会打开 deep link，并创建 `$HOME/.local/state/agent-courier/locks/grok-agents-window.lock`。在已打开的会话线程之间，标题必须是唯一的，因为 `Chat: <title>` 这行标题是屏幕上唯一的确认依据。

### `worker` 的子命令

| 子命令 | 用途 |
| --- | --- |
| `open --project <P> --vendor <V> --name <N> --job <TEXT> [--model <M>] [--effort <E>] [--fork-from <ID>]` | 替这个项目开一个 Codex、Grok Build 或 Antigravity 对话。`--fork-from` 仅适用于 Antigravity。 |
| `add --project <P> --vendor <claude\|antigravity\|codex\|grok> --name <N> --session <ID>` | 注册一个别人已经开好的对话。 |
| `send --from <A> --to <B> <FILE>` | 把文件复制到某个信箱。跨项目时，这是请求而不是批准。 |
| `close --project <P> --name <N> [--force]` | 归档 worker 对话、移除 courier target，并把该行标记为已关闭。 |
| `list [--project <P>]` | 打印某个项目的 `WORKERS.tsv` 数据行；不指定时打印所有启用中的项目。 |

`worker` 的各个位置由全局选项决定，每个选项都有对应的 `PROJECT_WORKER_*` 环境变量：`--projects`、`--mail-root`、`--ws-url`、`--courier-config`、`--courier`、`--host`、`--home`、`--grok-socket`、`--grok-sidebar`、`--grok-db` 与 `--agy-requests`。

## 配置

示例文件对每一项配置都有说明。下面是你最先会动到的几项：

| 配置项 | 示例值 | 意义 |
| --- | --- | --- |
| `state_dir` | | 本机状态：SQLite WAL 账本、守护进程锁、socket、桥接与告警。不得与任何受监视的 `inbox_dir` 重叠。 |
| `poll_interval_ms` | `60000` | 回退用的完整目录扫描间隔 |
| `debounce_ms` | `800` | 把短时间内连续放入的多个文件合并成同一个冻结批次的时间窗 |
| `revision_hold_secs` | `600` | 文件改版后，再次通知前的最短冷却时间 |
| `rate_limit_window_secs`、`rate_limit_max_sends`、`min_send_interval_ms` | `3600`、`20`、`3000` | 每个 target 的滚动速率限制，以及两次发送之间的最短间隔 |
| `confirm_grace_secs` | `600` | 对话正忙着跑完长回合时，等待“已开始”确认的宽限时间 |
| `circuit_breaker_threshold` | `3` | 连续几次投递结果不明后，该 target 的熔断器就会跳闸 |
| `permission_policy` | `require_public_or_group_read` | 默认采用保守做法，会略过仅所有者可读的文件与硬链接。`allow_owner_read` 需要明确选择启用。 |
| `[[targets]]` | | 一个信箱：`id`、`inbox_dir`、`session_id`、可选的 `role` 与 `controller`，以及一个 `[targets.adapter]` 表格 |

配置文件接受九种适配器类型：`codex_ws`、`codex_cli`、`claude_cli`、`agy_cli`、`grok_cli`、`grok_agent_host`、`grok_desktop`、`local_bridge` 与 `ndjson_exec`。请把这个文件视同具有执行权限的东西来保护；`agent-courier` 会以权限 `0600` 写入它。

设置了 `[alerts] dir` 之后，给操作员的通知会以 Markdown 文件写到该目录，因此受 courier 监视的主控收件箱会被这些通知唤醒。没有设置时，通知只会私下保存在 `<state_dir>/alerts/`。

## Workspace 结构

| 路径 | 角色 |
| --- | --- |
| `src/` | `agent-courier` CLI |
| [`crates/courier-core`](crates/courier-core) | 配置、引擎与投递适配器 |
| [`crates/courier-worker`](crates/courier-worker) | 项目信箱、worker 生命周期，以及放在 `~/.local/state/agent-courier/backups` 的配置备份 |
| [`crates/courier-testkit`](crates/courier-testkit) | 使用临时状态与本机测试替身的测试辅助工具 |
| [`tests`](tests) | 集成测试 |

桌面集成功能需要对应的应用才能运作。

## 许可证

[MIT](LICENSE)。
