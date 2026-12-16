# qfind

가볍고 빠른 Windows 파일 이름 검색기입니다. 로컬 NTFS 드라이브와 **클라우드 드라이브**
(Google Drive for desktop, NAVER WORKS 드라이브 등)를 함께 검색합니다.

- 글자를 칠 때마다 결과가 바뀝니다. 200만 개 기준 검색 2~10ms.
- **초성 검색**: `ㄱㅈㅌㅅㅁ` → 가정통신문
- **문서 내용 검색**: `content:체험학습` (hwp, hwpx, pdf, txt)
- 오른쪽 필터로 한글 문서 / 엑셀 / PDF / 이미지 … 만 보기
- 찾은 글자 노란 강조, 끌어다 놓기, 검색 기록, Ctrl+Alt+F로 어디서나 열기
- 클라우드 드라이브가 응답하지 않아도 창이 멈추지 않습니다
  (클라우드 목록 읽기는 따로 떨어진 작업 프로세스가 하고, 멈추면 끝내고 이전 목록을 씁니다).

## 설치

1. [Releases](../../releases)에서 `qfind-setup-x.y.z.exe`를 받아 실행합니다.
2. 코드 서명이 없어 Windows SmartScreen 경고가 뜰 수 있습니다. 다운로드 출처를 확인한 후
   **추가 정보 → 실행**을 누르고 로컬 색인 서비스 설치를 위한 관리자 권한을 허용합니다.
3. **부팅 시 자동 실행** 여부를 선택하고 **설치**를 누릅니다. 설치 후 Ctrl+Alt+F로 검색 창을 엽니다.

제거하려면 **설정 → 앱 → 설치된 앱 → qfind → 제거**를 선택합니다.
자동 실행 항목과 사용자 설정은 현재 데스크톱 사용자 계정에서만 삭제됩니다.
스크립트에서는 `/S`로 자동 설치하거나 `/uninstall /S`로 자동 제거할 수 있습니다.
두 경우 모두 로그인한 사용자의 Windows 탐색기가 필요합니다.

## 검색 문법

| 입력 | 뜻 |
|---|---|
| `가정 통신문` | 두 낱말이 모두 들어간 이름 |
| `ㄱㅈㅌㅅ` | 초성 (설정에서 "단어 첫머리만" 등으로 바꿀 수 있음) |
| `!임시` | 빼기 |
| `"정확히"` | 따옴표 안은 초성으로 풀지 않음 |
| `ext:pdf;hwp`, `!ext:tmp` | 확장자 |
| `folder:`, `file:` | 폴더만 / 파일만 |
| `2학년\평가` | `\`가 들어가면 경로에서 찾기 |
| `content:낱말` | 문서 안에서 찾기 (`내용:낱말`도 됨) |

Enter 열기 · Ctrl+Enter 폴더 열기 · Ctrl+C 경로 복사 · Esc 창 숨기기 · Alt+↓ 검색 기록

## 구조

| 구성 요소 | 하는 일 |
|---|---|
| `qfind-svc` (Windows 서비스) | 로컬 NTFS 드라이브를 MFT/USN 저널로 읽고 변경을 실시간으로 앱에 보냅니다. 색인은 `%ProgramData%\qfind`에 저장합니다. |
| `qfind.exe` (앱) | 검색 창. 색인은 메모리에 한 벌만 둡니다(약 75바이트/항목). |
| `qfind-scan-worker` | 클라우드·USB 드라이브 목록 읽기. 파일을 열지 않아 클라우드 파일이 내려받아지지 않습니다. |
| `qfind-content-worker` | 문서 본문 추출. 내려받지 않은 클라우드 파일은 건너뜁니다. |

참고: 서비스는 이 PC의 모든 로컬 파일 이름을 색인하며, 이 PC에 로그인한 사용자는
누구나 그 이름을 검색할 수 있습니다(파일 내용은 아님). 여러 사람이 쓰는 PC라면 알아 두세요.

## 빌드

Rust (stable, MSVC)와 Windows SDK가 필요합니다.

```
cargo build --release
cargo test --workspace
```

설치 파일은 먼저 빌드한 실행 파일 네 개를 포함합니다.

```
cargo build --release --workspace --exclude qfind-setup
cargo build --release -p qfind-setup
```

실행 파일 위치는 기본적으로 저장소의 `target/release`이며 `QFIND_PAYLOAD_DIR`로 변경할 수 있습니다.
PowerShell에서 `.\scripts\package.ps1`을 실행하면 두 단계를 거쳐 `dist`에 버전별 설치 파일과 기존 방식의 ZIP을 만듭니다.

## 라이선스

MIT. 다른 프로그램의 코드를 가져오지 않았습니다.
