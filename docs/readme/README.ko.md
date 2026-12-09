# diskseek

디스크 전체의 파일 이름을 색인하고 검색하는 독립 도구입니다.

[![Version](https://img.shields.io/badge/version-0.1.1-blue.svg)](../../VERSION) [![Rust](https://img.shields.io/badge/rust-2024-orange.svg)](../../Cargo.toml) [![License](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-green.svg)]

[English](../../README.md) | [中文](README.zh-CN.md) | [日本語](README.ja.md) | **한국어** | [Español](README.es.md) | [Français](README.fr.md) | [Deutsch](README.de.md) | [Русский](README.ru.md) | [Português (BR)](README.pt-BR.md)

```powershell
diskseek search --text readme
```

## 특징

- **두 번 클릭하면 검색** — Windows 단일 exe가 색인 서비스를 재사용하거나 시작하고, 창은 시스템 밝기/어두움 테마를 따릅니다.
- **입력하면서 결과** — 페이지 단위 결과, 열 정렬, 종류 필터, 오른쪽 클릭으로 열기·경로 복사를 지원합니다.
- **모든 드라이브를 한 목록에** — 설정된 모든 볼륨이 색인 하나를 공유하며, Windows 기본값은 로컬 고정 디스크입니다.
- **CLI와 스크립트도 가능** — 생성·상주·검색·상태·재스캔·종료·측정 7개 동작이 같은 로컬 채널을 씁니다.
- **상태를 그대로 공개** — 소수 둘째 자리 진행률, 실시간 개체 수, 수집 방식·저하 이유·권한 상태를 `status`로 돌려줍니다.
- **오픈 소스이며 직접 빌드 가능** — MIT / Apache-2.0. 앱과 CLI가 같은 코드베이스를 쓰고, CLI와 서비스는 Windows / macOS / Linux, 데스크톱 앱은 현재 Windows입니다.
- **이름만 검색** — 파일 내용은 읽지 않으며 전문 검색이 아닙니다.

## 빠른 시작

Windows에서는 `diskseek-ui.exe`를 더블 클릭하세요. 실행 중인 색인 서비스가 있으면 재사용하고, 없으면 백그라운드로 시작합니다. 첫 색인을 만드는 동안에도 검색어를 입력할 수 있고, 완료되면 결과가 표시됩니다. 창은 Windows 밝기/어두움 테마를 따라가며 재시작이 필요 없습니다. 창을 닫아도 서비스는 계속 실행됩니다.

터미널에서는:

```powershell
diskseek build --root C:/
diskseek serve
diskseek search --text readme
```

`build`가 첫 색인을 쓰고, `serve`가 최신 상태를 유지하며 응답하고, `search`가 실행 중인 서비스에 연결합니다. 서비스가 없으면 `search`는 오래된 결과를 조용히 주지 않고 `SERVICE_NOT_RUNNING`을 반환합니다.

## 일곱 가지 동작

| 동작       | 하는 일                            |
| ---------- | ---------------------------------- |
| `build`    | 루트를 훑어 색인 스냅샷 생성       |
| `serve`    | 상주하며 변경 감시 및 응답         |
| `search`   | 한 번 검색                         |
| `status`   | 상태, 진행률, 개수, 수집 방식 보고 |
| `rescan`   | 재대조 요청                        |
| `shutdown` | 상주 서비스 중지                   |
| `bench`    | 반복 검색 시간 측정                |

Windows 전용 **실험** 명령이 두 개 더 있습니다. `index-lab`은 디스크 기반 SQLite 색인을 만들거나 살펴보고, `serve-disk-preview`는 이를 쓰는 별도 서비스를 시작합니다. 전용 소켓과 데이터 디렉터리를 쓰며 기본 서비스를 대체하지 않습니다.

## 설정

기본 파일은 `~/.diskseek/config.toml`이며 `~`는 현재 사용자의 홈입니다.

```toml
roots = ["C:/", "D:/"]
excludes = ["**/.git/**", "**/node_modules/**"]
low_priority = true
mft_first = true
native_collector = true
reconcile_interval_secs = 300
```

| 항목                      | 기본값                               | 의미                                    |
| ------------------------- | ------------------------------------ | --------------------------------------- |
| `roots`                   | 비어 있음(Windows: 로컬 고정 디스크) | 색인할 디렉터리                         |
| `excludes`                | `**/.git/**`, `**/node_modules/**`   | 건너뛸 패턴                             |
| `snapshot_path`           | `~/.diskseek/index/index.snap`       | A/B 슬롯이 있는 스냅샷                  |
| `socket_path`             | `~/.diskseek/diskseek.sock`          | UI·CLI·서비스 사이 로컬 채널            |
| `service_record_path`     | `~/.diskseek/changes.log`            | 스냅샷 밖 변경 기록                     |
| `state_dir`               | `~/.diskseek/state`                  | 작업 상태                               |
| `reconcile_interval_secs` | `300`                                | 백그라운드 대조 주기                    |
| `poll_interval_secs`      | `2`                                  | 대체 수집기 폴링 주기                   |
| `low_priority`            | `true`                               | 스캔 스레드를 Windows 백그라운드 모드로 |
| `mft_first`               | `true`                               | 첫 스캔에 NTFS 마스터 파일 테이블 우선  |
| `native_collector`        | `true`                               | OS 변경 알림 사용                       |
| `index_extra_fields`      | `false`                              | 크기와 수정 시각도 저장                 |
| `default_limit`           | `100`                                | 페이지당 결과 수                        |

`--config <경로>`로 다른 파일을 지정하고, `--socket <경로>`를 명시하면 서비스를 시작하지 않고 기존 서비스에만 연결합니다.

## 색인을 최신으로 유지하는 방법

첫 스캔은 Windows의 **마스터 파일 테이블**(NTFS 볼륨이 이미 관리하는 이름 목록)을 우선합니다. 속성은 디렉터리별로 묶어 읽고, 디렉터리 읽기는 계층별로 병렬 처리합니다. 이 방식이 안 되는 볼륨만 디렉터리 순회로 넘어갑니다.

이후 NTFS 볼륨마다 **변경 저널**을 가집니다. 저널이 온전하면 변경분만 재생하고, 끊기거나 디스크가 바뀌거나 판단할 수 없는 변경이 있으면 해당 볼륨의 루트만 다시 스캔합니다. 저널 위치는 색인과 같은 스냅샷에 저장됩니다. macOS는 파일 시스템 이벤트, Linux는 마운트 지점 감시를 씁니다. `status`의 `collector_mode`와 `degraded_reason`이 실제 방식과 저하 여부를 알려 줍니다.

Windows에서 `highestAvailable`을 요청합니다. 권한이 충분하면 마스터 파일 테이블을 읽고, 표준 사용자는 디렉터리 순회로 내려갑니다. `status`의 `elevated`는 실제 권한 상태를 보고합니다.

## 상태와 오류

| 항목                  | 의미                                                     |
| --------------------- | -------------------------------------------------------- |
| `state`               | `building`, `catching_up`, `ready`, `degraded`, `failed` |
| `fresh`               | 변경 알림을 따라잡았는지                                 |
| `progress`            | 현재 단계와 소수 둘째 자리 백분율                        |
| `file_count`          | 실제 색인에서 갱신되는 개체 수                           |
| `SERVICE_NOT_RUNNING` | 채널에 상주 서비스가 없음                                |
| `INDEX_BUILDING`      | 첫 색인이 아직 준비되지 않음                             |
| `NEED_FULL_RESCAN`    | 저널로 안전한 따라잡기를 증명할 수 없음                  |

자세한 내용은 [인터페이스 설명](../接口说明.md).

## Windows 데스크톱 앱

검색 상자, 결과 표, 상태 표시줄로 구성됩니다. 결과 표는 페이징, 열 정렬, 종류 필터(전체/파일/폴더), 오른쪽 클릭 메뉴의 열기·경로 복사를 지원합니다. 상태 표시줄의 개체 수는 표를 다시 읽지 않고 갱신되므로 스크롤 위치와 선택 행이 색인 갱신에 흔들리지 않습니다.

소스에서 실행:

```powershell
cargo run --manifest-path .\ui\Cargo.toml --locked
```

UI는 별도 `ui/` crate이며 CLI와 같은 `diskseek` 라이브러리에 연결됩니다. `gpui-kit` 0.12.0에 의존합니다.

## 소스에서 빌드

| 필요한 것 | 버전                    |
| --------- | ----------------------- |
| Rust      | edition 2024 (stable)   |
| Windows   | CLI·UI용 MSVC 빌드 도구 |
| CMake     | UI 번들 의존성만        |

```powershell
cargo build --release --locked
cargo build --release --locked --manifest-path .\ui\Cargo.toml
cargo test --release --locked
```

오프라인 빌드와 의존성 규칙은 [빌드와 기여](../构建与贡献.md).

## 측정 성능

Windows 릴리스 빌드, 같은 컴퓨터, `C:`는 SSD. 기본 모드는 포그라운드 작업을 방해하지 않으며 `low_priority`를 끄면 전속으로 동작합니다.

| 범위       | 개체 수 | 기본   | `low_priority = false` |
| ---------- | ------- | ------ | ---------------------- |
| 홈 `~`     | 171.1만 | 53.0초 | 26.6초                 |
| `C:/` 전체 | 245.0만 | 89.9초 | 33.4초                 |

`low_priority = true`일 때 스캔 중 시스템 디스크 큐 길이 평균은 0.17(보통 우선순위 0.50, 유휴 0.00)입니다. 첫 스캔 수치이며, 저널이 온전하면 재시작 후 따라잡기는 훨씬 짧습니다.

## 프로젝트 구성

```
src/
  core/       JSON, 정규식, 진행률, 오류, 로컬 소켓
  config/     설정과 데이터 디렉터리
  scan/       스캔, 변경 기록, 수집기, 볼륨 그룹
  index/      메모리 색인, 스냅샷, 디스크 색인
  platform/   Windows / macOS / Linux 전용 코드
  serve/      상주 서비스와 디스크 색인 미리보기
  main.rs     CLI
ui/           Windows 데스크톱 앱
docs/         빌드 가이드와 인터페이스 설명
```

## 문서

- [빌드와 기여](../构建与贡献.md) — 환경, 오프라인 빌드, 벤치마크, 검수
- [인터페이스 설명](../接口说明.md) — 설정, 진행률, 일상 명령

## 라이선스

[Apache-2.0](../../LICENSE-APACHE) / [MIT](../../LICENSE-MIT) 이중 라이선스.
