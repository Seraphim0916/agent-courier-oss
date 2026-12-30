<div align="center">

# agent-courier

<img src="docs/hero.ja.png" alt="agent-courier はメールボックスのディレクトリを監視し、ファイルの版を SQLite 台帳に固定して、登録できる 8 種類のアダプター経由でローカルのコーディングエージェントを起こす" width="820"/>

[![license](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![rust](https://img.shields.io/badge/rust-1.89%2B-4c9aff)](Cargo.toml)
[![version](https://img.shields.io/badge/version-0.1.0-4c9aff)](Cargo.toml)

[English](README.md) · [繁體中文](README.zh-TW.md) · [简体中文](README.zh-CN.md) · **日本語** · [한국어](README.ko.md)

</div>

## Agent Courier とは

Agent Courier は、タスクファイルを置くディレクトリを監視し、対応が必要なファイルをローカルのコーディングエージェントに知らせます。ファイルはメールボックスに置かれたままです。配信ごとに選ばれた版を SQLite の台帳に記録するため、再スキャンしても、新しい依頼とすでにディスパッチ済みの依頼を区別できます。

ファイルシステム上の受信箱を扱うクーリエであり、作業を妨げないウェイクデーモンです。ファイルを動かすことはなく、配信の結果が不確かなときに闇雲な再試行もしません。

## メッセージを送らずに試す

Rust 1.89 以降を使います。ロック済みの依存関係がローカルにそろっている状態で、ワークスペースのルートから次を実行します。

```sh
cargo test --workspace --offline
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo run --offline -- --help
```

続いて設定を用意します。

1. [注釈付きのサンプル](contrib/config/config.example.toml)から始めます。
2. 自分用のコピーを `config.toml` という名前で作り、`chmod 600` で所有者だけに制限して、使う予定のターゲットだけを残します。
3. サンプルのパスと合成のセッション識別子を置き換えます。ソース内で予約されているサンプルの UUID も合成のものです。
4. 状態ディレクトリは、監視対象のどのディレクトリとも別の場所に置きます。
5. アダプターを接続する前に、自分の除外設定を見直します。

```sh
cargo run --offline -- --config ./config.toml check-config --json
```

このチェックが検証するのは静的な設定だけで、デーモンは起動しません。設定が有効でも、特定のデスクトップアプリや CLI がメッセージを受け取れるとは限りません。配信を有効にする前に、使い捨てのメールボックスとテスト用のエージェントで試してください。

## 配信モデル

- スキャナーは書き込みをデバウンスし、対象となるファイルの版を 1 つのバッチに凍結します。
- ディスパッチャーは、設定されたアダプターを呼び出す前に予約を記録します。トランスポートが受け付けたことと、配信が確認されたことは別のイベントです。
- 結果が不確かな場合、ターゲットが停止することがあります。再開する前に、ターゲットと台帳を確認してください。闇雲な再試行は作業を重複させるおそれがあります。
- `daemon --once` は実際にスイープを行い、通知を送ることがあります。`fast-forward-seen --dry-run` は、台帳を更新せずに抑止の内容だけを確認します。

## コマンド

すべてのコマンドは、グローバルオプション `--config <PATH>`（または環境変数 `AGENT_COURIER_CONFIG`）を受け付けます。詳しい説明は `agent-courier <command> --help` で確認してください。

| コマンド | 内容 |
| --- | --- |
| `daemon [--once]` | 受信箱の監視と配信を行う、唯一の常駐デーモンを実行します。`--once` はスキャンとディスパッチを 1 回だけ行って終了します。 |
| `check-config [--json]` | デーモンを起動せずに、設定の構文と静的なセキュリティ不変条件を検証します。 |
| `doctor [--json]` | 設定、SQLite WAL 台帳、監視中の受信箱、アダプターの実行ファイルを診断します。 |
| `status [--json]` | ヘルス、サーキットブレーカーの状態、ローリングのレート使用量、セキュリティ上のスキップ件数を確認します。 |
| `register --id <ID> --inbox <DIR> --session <ID> --adapter <KIND>` | 設定ファイルにメールボックスのターゲットを登録または更新します。デーモンが動いていればライブリロードします。 |
| `baseline --target <ID> [--snapshot <FILE> \| --live]` | 通知を送らずに、現在対象となっている受信箱の版を SQLite に固定します。受信箱が空でない場合は `--snapshot` が必要で、ファイル名と SHA-256 の組を並べた検証済みの JSON 配列を渡します。`--live` は、実行中のデーモンに新しい空のメールボックスを引き取らせます。 |
| `fast-forward-seen [--mailbox <ID>] [--dry-run]` | 通知せずに、受信箱にいまあるファイルをすべて既読として記録します。既定ではすべてのターゲットが対象です。 |
| `unhalt <TARGET> [--dry-run] [--json]` | ターゲットの停止したサーキットブレーカーをリセットします。状態のバックアップを自動で作成します。 |
| `prune-retired --target <ID> [--dry-run \| --apply]` | バッチ履歴がまったくない引退済みメールボックスについて、ヘルスとアラートの削除内容をプレビューします。`--apply` は、デーモンが停止している間に SQLite をバックアップして対象の行を削除します。 |
| `bridge [--target <ID>] <claude-socket \| agy-sidecar \| agy-opener>` | セッションごとの常駐ブリッジを実行し、`<state_dir>/bridges/<target>.sock`（モード `0600`）にバインドします。`agy-opener` ではプロジェクトごとの Antigravity ワーカーを監督します。 |
| `shim <claude-socket \| agy-sidecar>` | 外部実行用の、組み込みの単発 NDJSON シムです。`ps` から漏れないよう、トークンを渡すフラグは意図的に用意していません。 |
| `grok-send --thread <UUID> --title <TITLE>` | Beta Agents Window 経由で、Grok Build のシートにメッセージを 1 通送ります。本文は `--text-file` または標準入力から受け取り、argv では渡しません。JSON を 1 行出力します。 |
| `worker <open \| add \| send \| close \| list>` | プロジェクトごとのワーカーを開く、登録する、メッセージを送る、閉じる、一覧表示する。 |

### `register` のオプション

`--adapter` には `codex-ws`、`codex-cli`、`claude-cli`、`agy-cli`、`grok-cli`、`grok-agent-host`、`local-bridge`、`ndjson-exec` のいずれかを指定します。

| オプション | 用途 |
| --- | --- |
| `--ws-url <URL>` | ループバックの WebSocket URL。`codex-ws`、または `agent-serve-ws` モードの `grok-cli` で使います |
| `--program <PROGRAM>` | 実行バイナリ、または外部の NDJSON シムプログラム |
| `--bridge-socket <PATH>` | `local-bridge` 用のカスタムブリッジソケットのパス |
| `--grok-socket <PATH>` | `grok-agent-host` 用の、Grok Build agent-host の Unix ソケットのパス |
| `--writable-root <DIR>` | `codex-ws` 用の追加の書き込み可能ディレクトリ。繰り返し指定できます |
| `--arg <ARG>` | `ndjson-exec` または CLI アダプターに渡す追加の引数。繰り返し指定できます |
| `--workdir <DIR>` | ヘッドレス CLI アダプターの作業ディレクトリ |
| `--state-dir <DIR>` | 設定ファイルを新規に作成するときに使う状態ディレクトリ |
| `--role <ROLE>`、`--controller <ROLE>` | ポインター行に記される受信者のロールとコントローラーのロール。省略すると既存のターゲットの値を引き継ぎます。 |

メールボックス ID は `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$` に一致する必要があり、`--inbox` は絶対パスでなければなりません。

### `grok-send` の終了コード

| コード | 意味 |
| --- | --- |
| 0 | 送信済み、またはドライランが成功 |
| 1 | エラー：入力が不正、テキストファイルを読めない、`HOME` が未設定 |
| 2 | 使い方の誤り |
| 3 | ビジー |
| 4 | コンポーザーに別の下書きがある |
| 5 | チャットが読み込まれていない：ウィンドウがない、アプリが起動していない、見出しが一致しなかった |
| 6 | 送信されていないことが確認できた |
| 7 | 配信の結果が不確か |
| 8 | すでに存在する：トランスクリプトにまったく同じ本文があり、何も送っていません。もう一度送るには `--allow-duplicate` を使います。 |

`--dry-run` を含め、実行のたびにディープリンクを開き、`$HOME/.local/state/agent-courier/locks/grok-agents-window.lock` を作成します。開いているスレッドの間でタイトルは一意でなければなりません。画面上で確認できる手がかりが `Chat: <title>` の見出しだけだからです。

### `worker` のサブコマンド

| サブコマンド | 内容 |
| --- | --- |
| `open --project <P> --vendor <V> --name <N> --job <TEXT> [--model <M>] [--effort <E>] [--fork-from <ID>]` | このプロジェクト用に Codex、Grok Build、または Antigravity の会話を開きます。`--fork-from` は Antigravity 専用です。 |
| `add --project <P> --vendor <claude\|antigravity\|codex\|grok> --name <N> --session <ID>` | ほかの誰かがすでに開いた会話を登録します。 |
| `send --from <A> --to <B> <FILE>` | ファイルをメールボックスにコピーします。プロジェクトをまたぐ場合、これは依頼であって承認ではありません。 |
| `close --project <P> --name <N> [--force]` | ワーカーの会話をアーカイブし、courier のターゲットを外して、行をクローズ済みにします。 |
| `list [--project <P>]` | 1 つのプロジェクト、または有効なすべてのプロジェクトの `WORKERS.tsv` の行を表示します。 |

`worker` は場所の指定をグローバルオプションから読み取ります。どのオプションにも対応する `PROJECT_WORKER_*` 環境変数があります：`--projects`、`--mail-root`、`--ws-url`、`--courier-config`、`--courier`、`--host`、`--home`、`--grok-socket`、`--grok-sidebar`、`--grok-db`、`--agy-requests`。

## 設定

サンプルファイルには、すべての設定の説明があります。最初に触ることになるのは次の項目です。

| 設定 | 例 | 意味 |
| --- | --- | --- |
| `state_dir` | | ローカルの状態：SQLite WAL 台帳、デーモンのロック、ソケット、ブリッジ、アラート。監視対象の `inbox_dir` と重なってはいけません。 |
| `poll_interval_ms` | `60000` | フォールバックとして行うディレクトリ全体スキャンの間隔 |
| `debounce_ms` | `800` | 短時間に続けて置かれた複数のファイルを、1 つの凍結バッチにまとめる時間幅 |
| `revision_hold_secs` | `600` | 改訂されたファイルの版を再通知するまでの最小クールダウン |
| `rate_limit_window_secs`、`rate_limit_max_sends`、`min_send_interval_ms` | `3600`、`20`、`3000` | ターゲットごとのローリングレート制限と、送信間の最小間隔 |
| `confirm_grace_secs` | `600` | 会話が長いターンを処理している間、開始の確認を待つ猶予時間 |
| `circuit_breaker_threshold` | `3` | 配信の結果が不確かな状態が何回連続したら、ターゲットごとのサーキットブレーカーが作動するか |
| `permission_policy` | `require_public_or_group_read` | 安全側の既定値で、所有者だけが読めるファイルとハードリンクをスキップします。`allow_owner_read` は明示的に選ぶ場合だけ使います。 |
| `[[targets]]` | | メールボックス 1 つ分：`id`、`inbox_dir`、`session_id`、省略可能な `role` と `controller`、そして `[targets.adapter]` テーブル |

設定ファイルで使えるアダプターの種類は 9 つです：`codex_ws`、`codex_cli`、`claude_cli`、`agy_cli`、`grok_cli`、`grok_agent_host`、`grok_desktop`、`local_bridge`、`ndjson_exec`。このファイルは、実行権限と同等のものとして扱ってください。`agent-courier` はモード `0600` で書き込みます。

`[alerts] dir` を設定すると、オペレーター向けの通知が Markdown ファイルとしてそこに書き出されるため、courier が監視しているコントローラーの受信箱がその通知で起こされます。設定しない場合、通知は `<state_dir>/alerts/` の下に非公開のまま残ります。

## ワークスペースの構成

| パス | 役割 |
| --- | --- |
| `src/` | `agent-courier` CLI |
| [`crates/courier-core`](crates/courier-core) | 設定、エンジン、配信アダプター |
| [`crates/courier-worker`](crates/courier-worker) | プロジェクトのメールボックス、ワーカーのライフサイクル、`~/.local/state/agent-courier/backups` に置く設定のバックアップ |
| [`crates/courier-testkit`](crates/courier-testkit) | 一時的な状態とローカルのテストダブルを使うテスト用ヘルパー |
| [`tests`](tests) | 結合テスト |

デスクトップ連携は、それぞれのアプリケーションに依存します。

## ライセンス

[MIT](LICENSE)。
