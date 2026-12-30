<div align="center">

# agent-courier

<img src="docs/hero.ko.png" alt="agent-courier는 메일박스 디렉터리를 감시하고 파일 버전을 SQLite 원장에 고정한 뒤, 등록할 수 있는 여덟 가지 어댑터로 로컬 코딩 에이전트를 깨웁니다" width="820"/>

[![license](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
[![rust](https://img.shields.io/badge/rust-1.89%2B-4c9aff)](Cargo.toml)
[![version](https://img.shields.io/badge/version-0.1.0-4c9aff)](Cargo.toml)

[English](README.md) · [繁體中文](README.zh-TW.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) · **한국어**

</div>

## Agent Courier란?

Agent Courier는 작업 파일이 놓이는 디렉터리를 감시하다가, 처리가 필요한 파일을 로컬 코딩 에이전트에게 알려 줍니다. 파일은 메일박스에 그대로 남습니다. 전달할 때마다 선택된 버전을 SQLite 원장에 기록하므로, 다시 스캔해도 새 요청과 이미 디스패치한 요청을 구분할 수 있습니다.

파일 시스템 수신함을 다루는 쿠리어이자, 작업을 방해하지 않는 웨이크 데몬입니다. 파일을 옮기지 않으며, 전달 결과가 불확실할 때 무작정 재시도하지도 않습니다.

## 메시지를 보내지 않고 사용해 보기

Rust 1.89 이상을 사용하세요. 잠긴 의존성이 로컬에 이미 준비된 상태에서, 워크스페이스 루트에서 다음을 실행합니다.

```sh
cargo test --workspace --offline
cargo clippy --workspace --all-targets --offline -- -D warnings
cargo run --offline -- --help
```

그다음 설정을 준비합니다.

1. [주석이 달린 예제](contrib/config/config.example.toml)에서 시작합니다.
2. 개인용 사본을 `config.toml`이라는 이름으로 만들고, `chmod 600`으로 소유자만 접근하게 제한한 뒤, 사용할 타깃만 남깁니다.
3. 예제 경로와 합성된 세션 식별자를 바꿉니다. 소스에 예약된 예제 UUID 역시 합성된 값입니다.
4. 상태 디렉터리는 감시 대상 디렉터리 어느 것과도 겹치지 않는 별도의 위치로 정합니다.
5. 어댑터를 연결하기 전에 자신의 제외 규칙을 검토합니다.

```sh
cargo run --offline -- --config ./config.toml check-config --json
```

이 검사는 정적 설정만 검증하며 데몬을 시작하지 않습니다. 설정이 유효하다고 해서 특정 데스크톱 앱이나 CLI가 메시지를 받을 수 있다는 뜻은 아닙니다. 전달을 켜기 전에 버려도 되는 메일박스와 테스트용 에이전트로 먼저 확인하세요.

## 전달 모델

- 스캐너는 쓰기를 디바운스한 뒤, 대상이 되는 파일 버전을 하나의 배치로 동결합니다.
- 디스패처는 설정된 어댑터를 호출하기 전에 예약을 기록합니다. 전송 계층이 받아들인 것과 전달이 확인된 것은 별개의 이벤트입니다.
- 결과가 불확실하면 타깃이 정지될 수 있습니다. 재개하기 전에 타깃과 원장을 확인하세요. 무작정 재시도하면 작업이 중복될 수 있습니다.
- `daemon --once`는 실제로 한 번 훑으며 알림을 보낼 수 있습니다. `fast-forward-seen --dry-run`은 원장을 갱신하지 않고 억제될 내용만 미리 보여 줍니다.

## 명령

모든 명령은 전역 옵션 `--config <PATH>`(또는 환경 변수 `AGENT_COURIER_CONFIG`)를 받습니다. 전체 설명은 `agent-courier <command> --help`로 확인하세요.

| 명령 | 하는 일 |
| --- | --- |
| `daemon [--once]` | 수신함 감시와 전달을 맡는 단일 상주 데몬을 실행합니다. `--once`는 스캔과 디스패치를 한 번만 수행하고 종료합니다. |
| `check-config [--json]` | 데몬을 시작하지 않고 설정 문법과 정적 보안 불변식을 검증합니다. |
| `doctor [--json]` | 설정, SQLite WAL 원장, 감시 중인 수신함, 어댑터 실행 파일을 진단합니다. |
| `status [--json]` | 상태, 서킷 브레이커 상태, 롤링 속도 사용량, 보안상 건너뛴 횟수를 확인합니다. |
| `register --id <ID> --inbox <DIR> --session <ID> --adapter <KIND>` | 설정 파일에 메일박스 타깃을 등록하거나 갱신합니다. 데몬이 실행 중이면 즉시 다시 불러옵니다. |
| `baseline --target <ID> [--snapshot <FILE> \| --live]` | 알림을 보내지 않고, 현재 대상인 수신함 버전을 SQLite에 고정합니다. 수신함이 비어 있지 않으면 `--snapshot`이 필요하며, 파일 이름과 SHA-256 쌍을 담은 검증된 JSON 배열을 넘깁니다. `--live`는 실행 중인 데몬이 새 빈 메일박스를 넘겨받게 합니다. |
| `fast-forward-seen [--mailbox <ID>] [--dry-run]` | 알림 없이, 수신함에 지금 있는 파일을 모두 확인한 것으로 표시합니다. 기본값은 모든 타깃입니다. |
| `unhalt <TARGET> [--dry-run] [--json]` | 타깃의 정지된 서킷 브레이커를 초기화합니다. 상태 백업을 자동으로 만듭니다. |
| `prune-retired --target <ID> [--dry-run \| --apply]` | 배치 이력이 전혀 없는 퇴역 메일박스의 상태 기록과 알림을 제거할 내용을 미리 보여 줍니다. `--apply`는 데몬이 꺼져 있는 동안 SQLite를 백업하고 해당 행을 제거합니다. |
| `bridge [--target <ID>] <claude-socket \| agy-sidecar \| agy-opener>` | 세션별 상주 브리지를 실행해 `<state_dir>/bridges/<target>.sock`(모드 `0600`)에 바인딩합니다. `agy-opener`는 프로젝트별 Antigravity 워커를 감독합니다. |
| `shim <claude-socket \| agy-sidecar>` | 외부 실행을 위한 내장 단발성 NDJSON 심입니다. `ps`로 새어 나가지 않도록 토큰 플래그는 일부러 두지 않았습니다. |
| `grok-send --thread <UUID> --title <TITLE>` | Beta Agents Window를 통해 Grok Build 자리 하나에 메시지 한 건을 보냅니다. 본문은 `--text-file`이나 표준 입력으로 받으며 argv로는 받지 않습니다. JSON 한 줄을 출력합니다. |
| `worker <open \| add \| send \| close \| list>` | 프로젝트별 워커를 열고, 등록하고, 메시지를 보내고, 닫고, 나열합니다. |

### `register` 옵션

`--adapter`에는 `codex-ws`, `codex-cli`, `claude-cli`, `agy-cli`, `grok-cli`, `grok-agent-host`, `local-bridge`, `ndjson-exec` 중 하나를 지정합니다.

| 옵션 | 용도 |
| --- | --- |
| `--ws-url <URL>` | 루프백 WebSocket URL. `codex-ws` 또는 `agent-serve-ws` 모드의 `grok-cli`에서 사용 |
| `--program <PROGRAM>` | 실행 바이너리 또는 외부 NDJSON 심 프로그램 |
| `--bridge-socket <PATH>` | `local-bridge`용 사용자 지정 브리지 소켓 경로 |
| `--grok-socket <PATH>` | `grok-agent-host`용 Grok Build agent-host Unix 소켓 경로 |
| `--writable-root <DIR>` | `codex-ws`용 추가 쓰기 가능 디렉터리. 여러 번 지정 가능 |
| `--arg <ARG>` | `ndjson-exec` 또는 CLI 어댑터에 넘길 추가 인자. 여러 번 지정 가능 |
| `--workdir <DIR>` | 헤드리스 CLI 어댑터의 작업 디렉터리 |
| `--state-dir <DIR>` | 설정 파일을 새로 만들 때 사용할 상태 디렉터리 |
| `--role <ROLE>`, `--controller <ROLE>` | 포인터 줄에 찍히는 수신자 역할과 컨트롤러 역할. 생략하면 기존 타깃의 값을 유지합니다. |

메일박스 ID는 `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`와 일치해야 하고, `--inbox`는 절대 경로여야 합니다.

### `grok-send` 종료 코드

| 코드 | 의미 |
| --- | --- |
| 0 | 전송됨, 또는 드라이 런 통과 |
| 1 | 오류: 잘못된 입력, 읽을 수 없는 텍스트 파일, `HOME` 미설정 |
| 2 | 사용법 오류 |
| 3 | 사용 중 |
| 4 | 입력창에 다른 초안이 있음 |
| 5 | 채팅이 로드되지 않음: 창이 없거나, 앱이 실행 중이 아니거나, 제목이 끝내 일치하지 않음 |
| 6 | 전송되지 않았음이 확인됨 |
| 7 | 전달 결과가 불확실함 |
| 8 | 이미 있음: 대화 기록에 똑같은 본문이 이미 있어 아무것도 보내지 않았습니다. 다시 보내려면 `--allow-duplicate`를 사용하세요. |

`--dry-run`을 포함해 실행할 때마다 딥 링크를 열고 `$HOME/.local/state/agent-courier/locks/grok-agents-window.lock`을 만듭니다. 열려 있는 스레드끼리는 제목이 겹치면 안 됩니다. 화면에서 확인할 수 있는 단서가 `Chat: <title>` 제목뿐이기 때문입니다.

### `worker` 하위 명령

| 하위 명령 | 하는 일 |
| --- | --- |
| `open --project <P> --vendor <V> --name <N> --job <TEXT> [--model <M>] [--effort <E>] [--fork-from <ID>]` | 이 프로젝트용 Codex, Grok Build 또는 Antigravity 대화를 엽니다. `--fork-from`은 Antigravity 전용입니다. |
| `add --project <P> --vendor <claude\|antigravity\|codex\|grok> --name <N> --session <ID>` | 다른 사람이 이미 열어 둔 대화를 등록합니다. |
| `send --from <A> --to <B> <FILE>` | 파일을 메일박스로 복사합니다. 프로젝트 사이에서는 승인이 아니라 요청입니다. |
| `close --project <P> --name <N> [--force]` | 워커 대화를 보관하고, courier 타깃을 제거하고, 해당 행을 닫힘으로 표시합니다. |
| `list [--project <P>]` | 프로젝트 하나, 또는 켜져 있는 모든 프로젝트의 `WORKERS.tsv` 행을 출력합니다. |

`worker`는 위치 정보를 전역 옵션에서 읽습니다. 옵션마다 대응하는 `PROJECT_WORKER_*` 환경 변수가 있습니다: `--projects`, `--mail-root`, `--ws-url`, `--courier-config`, `--courier`, `--host`, `--home`, `--grok-socket`, `--grok-sidebar`, `--grok-db`, `--agy-requests`.

## 설정

예제 파일에 모든 설정이 설명되어 있습니다. 가장 먼저 손대게 될 항목은 다음과 같습니다.

| 설정 | 예시 | 의미 |
| --- | --- | --- |
| `state_dir` | | 로컬 상태: SQLite WAL 원장, 데몬 잠금, 소켓, 브리지, 알림. 감시 대상 `inbox_dir`와 겹치면 안 됩니다. |
| `poll_interval_ms` | `60000` | 폴백으로 수행하는 전체 디렉터리 스캔 간격 |
| `debounce_ms` | `800` | 짧은 시간에 연달아 들어온 여러 파일을 하나의 동결 배치로 묶는 시간 창 |
| `revision_hold_secs` | `600` | 수정된 파일 버전을 다시 알리기 전의 최소 대기 시간 |
| `rate_limit_window_secs`, `rate_limit_max_sends`, `min_send_interval_ms` | `3600`, `20`, `3000` | 타깃별 롤링 속도 제한과 전송 사이의 최소 간격 |
| `confirm_grace_secs` | `600` | 대화가 긴 턴을 처리하는 동안 시작 확인을 기다려 주는 유예 시간 |
| `circuit_breaker_threshold` | `3` | 전달 결과가 불확실한 상태가 몇 번 연속되면 타깃별 서킷 브레이커가 작동하는지 |
| `permission_policy` | `require_public_or_group_read` | 안전한 기본값으로, 소유자만 읽을 수 있는 파일과 하드링크를 건너뜁니다. `allow_owner_read`는 명시적으로 선택해야 합니다. |
| `[[targets]]` | | 메일박스 하나: `id`, `inbox_dir`, `session_id`, 선택 사항인 `role`과 `controller`, 그리고 `[targets.adapter]` 테이블 |

설정 파일은 아홉 가지 어댑터 유형을 받습니다: `codex_ws`, `codex_cli`, `claude_cli`, `agy_cli`, `grok_cli`, `grok_agent_host`, `grok_desktop`, `local_bridge`, `ndjson_exec`. 이 파일은 실행 권한과 같은 수준으로 다루세요. `agent-courier`는 모드 `0600`으로 파일을 씁니다.

`[alerts] dir`을 설정하면 운영자 알림이 그 디렉터리에 Markdown 파일로 기록되므로, courier가 감시하는 컨트롤러 수신함이 그 알림으로 깨어납니다. 설정하지 않으면 알림은 `<state_dir>/alerts/` 아래에 비공개로 남습니다.

## 워크스페이스 구성

| 경로 | 역할 |
| --- | --- |
| `src/` | `agent-courier` CLI |
| [`crates/courier-core`](crates/courier-core) | 설정, 엔진, 전달 어댑터 |
| [`crates/courier-worker`](crates/courier-worker) | 프로젝트 메일박스, 워커 수명 주기, `~/.local/state/agent-courier/backups`에 두는 설정 백업 |
| [`crates/courier-testkit`](crates/courier-testkit) | 임시 상태와 로컬 테스트 더블을 사용하는 테스트 도우미 |
| [`tests`](tests) | 통합 테스트 |

데스크톱 연동은 각각의 애플리케이션에 의존합니다.

## 라이선스

[MIT](LICENSE).
