# Lorekeeper

[![Rust](https://img.shields.io/badge/rust-1.101.0%2B-orange?style=flat-square&logo=rust)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](LICENSE)
[![DeepWiki](https://img.shields.io/badge/DeepWiki-junyeong--ai%2Florekeeper-blue?style=flat-square)](https://deepwiki.com/junyeong-ai/lorekeeper)

> **한국어** | **[English](README.en.md)**

**흩어진 업무 기록을, 출처를 확인하며 다시 쓸 수 있는 지식으로.**

메일·채팅·문서·메모를 모아 서로 연결된 Markdown 위키로 만드는 Rust CLI입니다.
요약과 개념 정리는 Claude Code나 Codex가 하고, Lore는 근거를 검증한 뒤 게시합니다.

[빠른 시작](#빠른-시작) · [활용](#지식-활용) · [소스](#소스) · [실행 설정](#실행-설정) · [운영](#운영) · [문제 해결](#문제가-생겼을-때)

```mermaid
flowchart LR
    S["<b>소스</b><br/>메일 · 채팅<br/>문서 · 피드"] -->|수집| Q["<b>작업 큐</b><br/>기록 페이지와<br/>남은 작업"]
    Q --> A["<b>에이전트</b><br/>요약 · 개념<br/>종합"]
    A --> V["<b>Lore 검증</b><br/>입력과 근거가<br/>그대로인가?"]
    V -->|예| W[("<b>위키</b><br/>검색 · 질문<br/>Obsidian")]
    V -.->|바뀌었으면 다시| Q
    A -.->|답할 수 없으면<br/>보류 후 재시도| A
```

- **근거를 따라갈 수 있습니다.** 개념마다 어떤 페이지를 인용했는지 조회할 수 있습니다.
- **끝난 일은 반복하지 않습니다.** 에이전트가 낸 결과를 바로 저장하므로 중단된 실행도 이어서 진행합니다.
- **파일이 기준입니다.** 지식은 일반 Markdown이고, SQLite는 다시 만들 수 있는 검색 인덱스입니다.

> 검사를 통과했다는 것은 구조와 근거 연결이 맞다는 뜻입니다. 내용이 모두 사실이라는 보장은 아닙니다.

## 빠른 시작

메모 한 개로 시작합니다. 외부 서비스 인증은 필요 없습니다.

| 준비물 | 조건 |
|---|---|
| 운영체제 | macOS(Apple Silicon) 또는 Linux(x86_64, ARM64) |
| 에이전트 CLI(로그인 상태) | Claude Code `>=2.1.303,<3` 또는 Codex `>=0.163.0,<1` |
| Obsidian | 선택 사항 |

Windows에도 설치할 수 있지만 `lore run`, `lore workflow`, `lore self snapshot`은 쓸 수 없고, 업데이트는 설치 스크립트를 다시 실행해야 합니다.

### 1. 설치

```bash
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/lorekeeper/main/scripts/install.sh | bash
```

이미 설치했다면 `lore self update`를 사용하세요. Windows와 설치 경로 변경은 [설치 안내](skills/lore-ingest/references/installation.md)에 있습니다.

### 2. 설정

```bash
LORE_CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/lorekeeper"
cp -n "$LORE_CONFIG_DIR/config.starter.yaml" "$LORE_CONFIG_DIR/config.yaml"
${EDITOR:-vi} "$LORE_CONFIG_DIR/config.yaml"
```

| 고칠 값 | 내용 |
|---|---|
| `vault.root` | 위키를 만들 폴더 |
| `vault.timezone`, `vault.locale` | 예: `Asia/Seoul`, `ko` 또는 `en` |
| `identity` | 내 이름과 이메일 |
| `execution.profiles.primary.engine` | `claude-code` 또는 `codex` |

```bash
lore validate                                # 설정 확인
lore schema                                  # 볼트와 페이지 작성 규칙(wiki/AGENTS.md) 생성
mkdir -p "$(lore config vault-root)/inbox"
```

현재 폴더에 `config.yaml`이 있으면 그 파일을 먼저 읽습니다. 다른 파일은 `--config`나 `LORE_CONFIG`로 지정하세요.

### 3. 실행

`inbox/`에 Markdown 메모를 하나 넣고 실행합니다.

```bash
lore ingest --dry-run   # 무엇을 읽을지 확인
lore run daily          # 수집 → 요약·개념 정리 → 게시 → 검사
```

### 4. 확인

```bash
lore status                        # 전체 상태와 다음에 할 명령
lore wiki search "메모의 주제"     # 만들어진 지식 찾기
```

```text
<vault>/
├── inbox/               처리할 파일. 게시가 끝나면 inbox/archived/로 이동
├── daily/               소스별 하루 기록
└── wiki/
    ├── documents/       문서별 페이지
    ├── concepts/        개념 페이지
    └── explorations/    질문에 대한 답과 검토 기록
```

Obsidian으로 읽는다면 Settings → Files and links에서 **Use [[Wikilinks]]** 를 끄고 **New link format**을 **Relative path to file**로 바꾸세요.

## 지식 활용

스킬은 Claude Code에서 `/lore-wiki`처럼, Codex에서 `$lore-wiki`처럼 부릅니다.

| 하고 싶은 일 | 스킬 |
|---|---|
| 근거를 찾아 질문에 답하기 | `lore-wiki query 재시도 정책을 정한 근거는?` |
| 파일이나 URL 추가 | `lore-wiki add <파일 또는 URL>` |
| 지금 작업에서 배운 것 저장 | `lore-wiki capture` |
| 빠진 연결과 모순 점검 | `lore-wiki audit` |
| 저장소의 문서와 코드에서 지식 추출 | `lore-extract scan`, 이어서 `run` |
| 오늘 할 일과 지식 브리핑 | `lore-day` |
| 소스 설정 · 수집과 예약 · 남은 작업 처리 | `lore-setup` · `lore-ingest` · `lore-process` |

따로 부르지 않아도, 설계처럼 과거 결정이 도움이 될 작업이면 에이전트가 먼저 위키를 찾아봅니다.

**볼트에 쓰는 작업은 `lore workflow -- claude`(또는 `codex`)로 연 세션에서 하세요.** 예약 작업이 같은 페이지를 동시에 고치지 못하게 막습니다.

터미널에서 바로 찾을 수도 있습니다.

```bash
lore wiki search "재시도"                          # 페이지 찾기
lore wiki search "호출은 몇 번 재시도하나?"        # 질문에 가까운 페이지 찾기
lore wiki search "max_retries" --body              # 본문에서 정확한 문자열 찾기
lore wiki read wiki/concepts/retry-policy.md       # 페이지 읽기
```

## 소스

| 타입 | 모으는 기록 | 인증·준비 |
|---|---|---|
| `gmail` | 선택한 메일 | Google OAuth(데스크톱 앱 클라이언트) |
| `google-calendar` | 일정과 연결된 회의록 | 위와 같음 |
| `google-drive` | 선택한 폴더의 문서 | 위와 같음 |
| `slack-channel` | 채널 메시지와 스레드 | Slack 토큰 |
| `slack-search` | 검색에 맞는 메시지 | Slack 사용자 토큰 |
| `jira` | JQL로 고른 이슈 | Atlassian OAuth 또는 토큰 |
| `confluence` | CQL로 고른 페이지 | Atlassian OAuth 또는 토큰 |
| `rss` | 피드와 기사 본문 | 없음 |
| `nodex` | 저장소의 결정과 학습 기록 | `nodex.toml`, nodex `>=0.69` |
| `manual` | `inbox/`에 넣은 파일 | 없음 |
| `tasks` | 완료한 할 일 | 없음 |

소스를 추가하는 순서입니다.

1. 설치된 `config.example.yaml`([저장소 사본](config.example.yaml))에서 필요한 블록을 복사하고 `enabled: true`로 바꿉니다.
2. `lore init credentials`로 인증합니다.
3. `lore ingest --dry-run SOURCE_ID`로 접근을 확인합니다.

| `concept_policy` | 개념 추출 |
|---|---|
| `disabled`(기본값) | 하지 않음 |
| `existing-only` | 이미 있는 개념에만 연결 |
| `supported-new` | 근거가 있으면 새 개념도 생성 |

- **자격증명**은 기본적으로 `<vault>/.lorekeeper/credentials.json`에 저장됩니다. `.lorekeeper/`를 Git과 공유 폴더에 올리지 마세요.
- **DOCX·XLSX·PDF**를 읽으려면 `lore input install DIRECTORY`로 디코더를 설치하고, 출력된 설정을 합치세요. Python 3.11 이상이 필요하고, macOS는 15 이상이어야 합니다. 이미지와 스캔한 PDF는 [예제 설정](config.example.yaml)의 `ocr`이나 `lore input install-vision`(Apple Silicon)이 더 필요합니다.

## 실행 설정

| 방식 | 실행 주체 | 쓰임 |
|---|---|---|
| 스킬 | 내가 연 Claude Code·Codex 세션 | 질문, 기록, 추출 |
| `lore run`, 예약 작업 | Lore가 실행하는 `claude`·`codex` CLI | 수집, 처리, 감사 |

두 방식 모두 로그인한 CLI 계정의 사용량을 씁니다. **아래 한도는 호출 횟수를 제한할 뿐, 토큰이나 요금을 제한하지 않습니다.**

| 설정 | 기본값 | 의미 |
|---|---|---|
| `execution.profiles` | — | 사용할 CLI, 모델, effort |
| `execution.operations`, `execution.stages` | 기본 프로필 | 작업별, 단계별로 다른 프로필 지정 |
| `execution.work.max_calls` | 64 | 한 배치의 호출 수. 예약 실행은 모든 배치가 이 수를 함께 씀 |
| `execution.work.max_parallel` | 1 | 동시 호출 수 |
| `execution.automation` | 꺼짐 | 예약 작업의 하루 호출 한도와 실행 시간, 지식 감사를 시작할 시간대 |
| `graph.audit` | 개념만 | 자동 감사의 대상과 범위 |

- 프로필은 `--profile`, `execution.operations`, `execution.default_profile` 순으로 고릅니다. 실패해도 다른 CLI로 자동 전환하지 않습니다.
- 입력이 크면 나누어 읽고 합칩니다. 자세한 과정은 [대용량 작업](skills/lore-process/references/bounded-work.md)에 있습니다.
- 처리 중인 작업이 남아 있을 때 설정을 바꾸면 그 작업을 처음부터 다시 호출할 수 있습니다. 바꿔도 되는 값은 [예제 설정](config.example.yaml) 맨 위에 있습니다.

## 운영

| 목적 | 명령 |
|---|---|
| 전체 상태와 다음에 할 명령 | `lore status` |
| 수집부터 게시까지 | `lore run daily` |
| 수집만 | `lore ingest` |
| 남은 작업 처리 | `lore run process` |
| 지식 감사 | `lore run knowledge` |
| 큐와 게시 확인 | `lore queue check` |
| 링크 구조, 다시 볼 검토 확인 | `lore graph lint`, `lore wiki reviews --check` |
| 소스별 마지막 수집 확인 | `lore health` |

### 예약 실행

1. `lore schedule`로 launchd나 cron 작업 정의를 출력합니다.
2. launchd를 쓴다면 `~/Library/Logs/lorekeeper` 폴더를 먼저 만듭니다.
3. [예약 절차](skills/lore-ingest/references/scheduling.md)에 따라 등록합니다.

`execution.automation`을 설정하면 모든 예약 작업이 하루 호출 한도 하나를 함께 쓰고(하루는 UTC 기준), 사람이 고쳐야 할 문제를 만난 작업은 멈춰서 기다립니다.

### 문제가 생겼을 때

```mermaid
flowchart TD
    F["실행 중 문제 발생"] --> K{"어떤 문제인가?"}
    K -->|"호출이 답 없이 끝났거나<br/>에이전트가 판단을 보류함"| H["그 요청만 보류<br/>나머지는 계속 진행"]
    H --> R["자동으로 다시 시도"]
    K -->|"실행 중에 페이지가 바뀜"| D["바뀐 내용으로 다시 계획"]
    D -->|"세 번 연속 진전 없음"| P
    K -->|"기록 손상 · 읽을 수 없는 페이지<br/>잘못된 설정"| P["그 예약 작업을 일시 중지"]
    P --> X["원인을 고친 뒤 직접 재개"]
```

| 보이는 것 | 할 일 |
|---|---|
| 보류된 요청 | 기다리면 됩니다. CLI가 다시 응답할 때, 또는 1·2·4·7일 간격으로 다시 시도합니다. 바로 시도하려면 [보류와 재시도](skills/lore-process/references/bounded-work.md#native-holds-and-retries)를 보세요 |
| `paused` | `lore status --json`에서 원인을 찾아 고친 뒤 `lore run OPERATION --scheduled --resume` |
| 남은 작업이 줄지 않음 | `execution.work.max_parallel`을 늘려 한 번에 여러 건을 처리합니다. 그래도 그대로면 [실행 보고서](skills/lore-process/references/run-report.md#a-backlog-that-does-not-shrink)에서 어느 한도에 걸렸는지 확인합니다 |
| `repeated input drift` | 볼트를 계속 고치는 프로그램을 찾아 멈춘 뒤 재개 |
| `lore graph lint` 위반, 재검토가 필요한 검토 | 표시된 페이지를 수정. 다른 작업은 계속 진행됩니다 |

원인을 모르겠다면 `lore-process` 스킬에 진단을 맡기세요. 업데이트해도 일시 중지는 풀리지 않습니다.

### 업데이트와 백업

| 작업 | 명령 | 주의 |
|---|---|---|
| 업데이트 | `lore self update` | 큐에 작업이 남아 있으면 거부합니다. macOS에서는 끝난 뒤 [예약 작업을 다시 등록](skills/lore-ingest/references/scheduling.md#schedules)합니다 |
| 설치 확인 | `lore self status` | 배포된 스킬과 템플릿이 실행 파일과 같은지 확인합니다 |
| 디코더 확인 | `lore input check` | 버전이 다르면 새 폴더에 다시 설치합니다 |
| 백업 | `lore self snapshot -- 백업명령` | 편집기를 닫고, 숨김 폴더를 포함한 볼트 전체와 `config.yaml`을 함께 보관합니다 |

백업에는 자격증명이 들어 있으니 안전한 곳에 두세요. `.lorekeeper/`는 캐시가 아니므로 지우면 안 됩니다.

## 더 알아보기

| 찾는 것 | 위치 |
|---|---|
| 명령과 옵션 | `lore --help`, `lore COMMAND --help` |
| 모든 설정 | [config.example.yaml](config.example.yaml) |
| 설치 · 백업 · 복구 | [설치 안내](skills/lore-ingest/references/installation.md) |
| 검색과 근거 확인 | [검색 안내](skills/lore-wiki/references/query.md) |
| 큐 복구, 잘못된 인용 철회 | [큐 복구](skills/lore-process/references/recovery.md) |
| 지식 감사와 유지관리 | [유지관리](skills/lore-wiki/references/maintenance.md) |
| 코드 구조와 기여 규칙 | [AGENTS.md](AGENTS.md) |

소스에서 빌드하려면 Rust **1.101.0** 이상이 필요합니다.

```bash
cargo build --release --locked
./scripts/check.sh      # 이 컴퓨터에서 돌릴 수 있는 CI 검사
```

[LLM Wiki 구상](https://gist.github.com/karpathy/442a6bf555914893e9891c11519de94f)에서 영감을 받았습니다. 라이선스: [MIT](LICENSE)
