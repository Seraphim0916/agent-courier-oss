<div align="center">

# agent-courier

<img src="docs/hero.zh-TW.png" alt="agent-courier 監看信箱目錄，把檔案版本記進 SQLite 帳本，並透過八種可註冊的轉接器叫醒本機的 coding agent" width="820"/>

[![license](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![rust](https://img.shields.io/badge/rust-1.89%2B-4c9aff)](Cargo.toml)
[![version](https://img.shields.io/badge/version-0.1.0-4c9aff)](Cargo.toml)

[English](README.md) · **繁體中文** · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) · [한국어](README.ko.md)

</div>

## Agent Courier 是什麼？

Agent Courier 會監看放任務檔的目錄，並告訴本機的 coding agent 哪些檔案需要處理。檔案會一直留在自己的信箱裡。每次投遞選了哪些版本，都會記在 SQLite 帳本中，所以重新掃描時分得出哪些是新的請求、哪些早就派送過了。

它是檔案系統上的收件匣信差，也是不打擾人的喚醒常駐程式：不會搬動你的檔案，投遞結果不明時也不會盲目重試。

## 先試用，不送出任何訊息

請使用 Rust 1.89 以上版本。在 workspace 根目錄、鎖定的相依套件已經在本機備妥的情況下，執行：

```sh
cargo test --workspace --offline
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo run --offline -- --help
```

接著準備設定檔：

1. 從[附註解的範例](contrib/config/config.example.toml)開始。
2. 複製一份自己用的 `config.toml`，用 `chmod 600` 限制為只有擁有者能存取，並只保留你打算使用的 target。
3. 把範例路徑與合成的工作階段識別碼換掉。原始碼裡保留的範例 UUID 同樣是合成的。
4. 另外選一個狀態目錄，而且要放在所有受監看目錄之外。
5. 接上轉接器之前，先檢查你自己的排除規則。

```sh
cargo run --offline -- --config ./config.toml check-config --json
```

這項檢查只驗證靜態設定，不會啟動常駐程式。設定檔有效，不代表某個桌面應用程式或 CLI 真的收得到訊息。啟用投遞之前，請先用可拋棄的信箱與測試用 agent 試過。

## 投遞模型

- 掃描器會對寫入做去抖動（debounce），再把符合條件的檔案版本凍結成一個批次。
- 派送器會先記下保留紀錄，才呼叫設定好的轉接器。「傳輸層已接受」與「確認已送達」是兩個不同的事件。
- 結果不明時，target 可能會被停用。恢復之前請先檢查該 target 與帳本。盲目重試可能造成重複作業。
- `daemon --once` 會真的掃描一輪，而且可能送出通知。`fast-forward-seen --dry-run` 則只預覽會略過哪些檔案，不會更新帳本。

## 指令

每道指令都接受全域選項 `--config <PATH>`（或環境變數 `AGENT_COURIER_CONFIG`）。完整說明請執行 `agent-courier <command> --help`。

| 指令 | 用途 |
| --- | --- |
| `daemon [--once]` | 執行唯一的常駐收件匣監看與投遞程式。`--once` 只跑一輪掃描與派送就結束。 |
| `check-config [--json]` | 驗證設定檔語法與靜態的安全性不變量，不啟動常駐程式。 |
| `doctor [--json]` | 診斷設定、SQLite WAL 帳本、受監看的收件匣，以及轉接器的執行檔。 |
| `status [--json]` | 檢視健康狀態、斷路器狀態、滾動速率用量與安全性略過計數。 |
| `register --id <ID> --inbox <DIR> --session <ID> --adapter <KIND>` | 在設定檔裡註冊或更新一個信箱 target；常駐程式若正在執行，會即時重新載入。 |
| `baseline --target <ID> [--snapshot <FILE> \| --live]` | 把目前符合條件的收件匣版本釘進 SQLite，不送出任何通知。收件匣不是空的時候必須提供 `--snapshot`，內容是經過驗證的 JSON 陣列，列出檔名與 SHA-256。`--live` 則是請執行中的常駐程式接手一個新的空信箱。 |
| `fast-forward-seen [--mailbox <ID>] [--dry-run]` | 把收件匣裡現有的檔案全部標記為已看過，不發通知。預設套用到所有 target。 |
| `unhalt <TARGET> [--dry-run] [--json]` | 重設某個 target 已停用的斷路器，並自動備份狀態。 |
| `prune-retired --target <ID> [--dry-run \| --apply]` | 預覽要移除哪些健康紀錄與警示，對象是已退役且完全沒有批次歷史的信箱。`--apply` 會在常駐程式離線時備份 SQLite 並移除符合條件的資料列。 |
| `bridge [--target <ID>] <claude-socket \| agy-sidecar \| agy-opener>` | 執行每個工作階段專屬的常駐橋接，綁定 `<state_dir>/bridges/<target>.sock`（權限 `0600`）；或以 `agy-opener` 監管各專案的 Antigravity worker。 |
| `shim <claude-socket \| agy-sidecar>` | 內建的單次 NDJSON shim，供外部執行使用。刻意不提供權杖旗標，以免透過 `ps` 外洩。 |
| `grok-send --thread <UUID> --title <TITLE>` | 透過 Beta Agents Window 傳一則訊息給某個 Grok Build 席位。文字來自 `--text-file` 或標準輸入，絕不從 argv 傳入。輸出一行 JSON。 |
| `worker <open \| add \| send \| close \| list>` | 開啟、註冊、傳訊、關閉與列出各專案的 worker。 |

### `register` 的選項

`--adapter` 可以是 `codex-ws`、`codex-cli`、`claude-cli`、`agy-cli`、`grok-cli`、`grok-agent-host`、`local-bridge` 或 `ndjson-exec`。

| 選項 | 用途 |
| --- | --- |
| `--ws-url <URL>` | 本機迴路 WebSocket URL，供 `codex-ws` 使用，或供 `agent-serve-ws` 模式的 `grok-cli` 使用 |
| `--program <PROGRAM>` | 執行檔，或外部的 NDJSON shim 程式 |
| `--bridge-socket <PATH>` | `local-bridge` 的自訂橋接 socket 路徑 |
| `--grok-socket <PATH>` | `grok-agent-host` 使用的 Grok Build agent-host Unix socket 路徑 |
| `--writable-root <DIR>` | `codex-ws` 額外的可寫入目錄根；可重複指定 |
| `--arg <ARG>` | 傳給 `ndjson-exec` 或 CLI 轉接器的額外引數；可重複指定 |
| `--workdir <DIR>` | 無頭 CLI 轉接器的工作目錄 |
| `--state-dir <DIR>` | 建立全新設定檔時使用的狀態目錄 |
| `--role <ROLE>`、`--controller <ROLE>` | 蓋在指標行上的收件者角色與主控者角色。省略時沿用既有 target 的值。 |

信箱 ID 必須符合 `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`，`--inbox` 必須是絕對路徑。

### `grok-send` 的結束碼

| 結束碼 | 意義 |
| --- | --- |
| 0 | 已送出，或 dry run 通過 |
| 1 | 錯誤：輸入有誤、文字檔無法讀取，或沒有設定 `HOME` |
| 2 | 用法錯誤 |
| 3 | 忙碌中 |
| 4 | 輸入框裡有別人的草稿 |
| 5 | 對話尚未載入：沒有視窗、應用程式沒在執行，或標題始終對不上 |
| 6 | 已證明沒有送出 |
| 7 | 投遞結果不明 |
| 8 | 內容已存在：對話紀錄裡已經有完全相同的文字，所以沒有送出。要再送一次請加上 `--allow-duplicate`。 |

每次執行（包含 `--dry-run`）都會開啟 deep link，並建立 `$HOME/.local/state/agent-courier/locks/grok-agents-window.lock`。在已開啟的對話串之間，標題必須是唯一的，因為 `Chat: <title>` 這行標題是畫面上唯一的確認依據。

### `worker` 的子指令

| 子指令 | 用途 |
| --- | --- |
| `open --project <P> --vendor <V> --name <N> --job <TEXT> [--model <M>] [--effort <E>] [--fork-from <ID>]` | 替這個專案開一個 Codex、Grok Build 或 Antigravity 對話。`--fork-from` 僅適用於 Antigravity。 |
| `add --project <P> --vendor <claude\|antigravity\|codex\|grok> --name <N> --session <ID>` | 註冊一個別人已經開好的對話。 |
| `send --from <A> --to <B> <FILE>` | 把檔案複製到某個信箱。跨專案時，這是請求而不是核准。 |
| `close --project <P> --name <N> [--force]` | 封存 worker 對話、移除 courier target，並把該列標記為已關閉。 |
| `list [--project <P>]` | 印出某個專案的 `WORKERS.tsv` 資料列；不指定時印出所有啟用中的專案。 |

`worker` 的各個位置由全域選項決定，每個選項都有對應的 `PROJECT_WORKER_*` 環境變數：`--projects`、`--mail-root`、`--ws-url`、`--courier-config`、`--courier`、`--host`、`--home`、`--grok-socket`、`--grok-sidebar`、`--grok-db` 與 `--agy-requests`。

## 設定

範例檔對每一項設定都有說明。下面是你最先會動到的幾項：

| 設定 | 範例值 | 意義 |
| --- | --- | --- |
| `state_dir` | | 本機狀態：SQLite WAL 帳本、常駐程式鎖、socket、橋接與警示。不得與任何受監看的 `inbox_dir` 重疊。 |
| `poll_interval_ms` | `60000` | 備援用的完整目錄掃描間隔 |
| `debounce_ms` | `800` | 把短時間內連續放入的多個檔案合併成同一個凍結批次的時間窗 |
| `revision_hold_secs` | `600` | 檔案改版後，再次通知前的最短冷卻時間 |
| `rate_limit_window_secs`、`rate_limit_max_sends`、`min_send_interval_ms` | `3600`、`20`、`3000` | 每個 target 的滾動速率限制，以及兩次送出之間的最短間隔 |
| `confirm_grace_secs` | `600` | 對話正忙著跑完長回合時，等待「已開始」確認的寬限時間 |
| `circuit_breaker_threshold` | `3` | 連續幾次投遞結果不明後，該 target 的斷路器就會跳開 |
| `permission_policy` | `require_public_or_group_read` | 預設採保守做法，會略過僅擁有者可讀的檔案與硬連結。`allow_owner_read` 需要明確選用。 |
| `[[targets]]` | | 一個信箱：`id`、`inbox_dir`、`session_id`、選用的 `role` 與 `controller`，以及一個 `[targets.adapter]` 表格 |

設定檔接受九種轉接器類型：`codex_ws`、`codex_cli`、`claude_cli`、`agy_cli`、`grok_cli`、`grok_agent_host`、`grok_desktop`、`local_bridge` 與 `ndjson_exec`。請把這個檔案視同具有執行權限的東西來保護；`agent-courier` 會以權限 `0600` 寫入它。

設定了 `[alerts] dir` 之後，給操作者的通知會以 Markdown 檔寫到該目錄，因此受 courier 監看的主控收件匣會被這些通知叫醒。沒有設定時，通知只會私下保存在 `<state_dir>/alerts/`。

## Workspace 結構

| 路徑 | 角色 |
| --- | --- |
| `src/` | `agent-courier` CLI |
| [`crates/courier-core`](crates/courier-core) | 設定、引擎與投遞轉接器 |
| [`crates/courier-worker`](crates/courier-worker) | 專案信箱、worker 生命週期，以及放在 `~/.local/state/agent-courier/backups` 的設定備份 |
| [`crates/courier-testkit`](crates/courier-testkit) | 使用暫存狀態與本機測試替身的測試輔助工具 |
| [`tests`](tests) | 整合測試 |

桌面整合功能需要對應的應用程式才能運作。

## 授權

[MIT](LICENSE)。
