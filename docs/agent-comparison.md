# polkit 인증창의 보안 비교

sudo-pop은 **비밀번호를 받는 프로세스의 수명을 요청 하나로 제한하고, 자신이 관리하는 버퍼를 명시적으로 덮어쓴다.** Omarchy 인증창에서는 제출 후 입력칸을 비우는 동작을 확인했다. 두 구현에서 인증 후 평문이 얼마나 오래 남는지 같은 조건으로 측정한 자료는 없다.

## 1. 비교 대상과 근거

| 대상 | 확인한 범위 |
|---|---|
| Omarchy 4.5.0 | 이 머신에 설치된 패키지 `4.5.0-3`의 Quickshell 플러그인과 정식 태그의 인증창 소스를 읽었다. [4.5.0 인증창](https://github.com/omacom/omarchy/blob/v4.5.0/shell/plugins/polkit/PolkitAgent.qml) |
| Omarchy 4.6.0-rc2 | 공개 태그의 인증창과 요청자 표시 코드를 읽었다. RC2에 대한 설명은 소스 확인 기준이다. [RC2 인증창](https://github.com/omacom/omarchy/blob/v4.6.0-rc2/shell/plugins/polkit/PolkitAgent.qml) · [요청자 식별](https://github.com/omacom/omarchy/blob/v4.6.0-rc2/shell/plugins/polkit/requester.py) |
| hyprpolkitagent | 기존 비교 시점인 2026-08-20의 커밋 `7d8031c`에서 리스너와 입력창을 확인했다. 이 머신에서 실행한 결과는 없다. [리스너](https://github.com/hyprwm/hyprpolkitagent/blob/7d8031ce80627d979ad7058252a601b3f57569e9/src/core/PolkitListener.cpp) · [입력창](https://github.com/hyprwm/hyprpolkitagent/blob/7d8031ce80627d979ad7058252a601b3f57569e9/src/ui/Dialog.cpp) |
| sudo-pop 0.3.0-rc.1 | 릴리스 후보의 코드, 버퍼 삭제·페이지 잠금 회귀 시험, 사설 D-Bus 시험, 모의 helper를 사용한 실제 Hyprland 창 시험을 근거로 삼았다. [릴리스 소스](https://github.com/minsoft1115/sudo-pop/tree/v0.3.0-rc.1) · [검증 기록](security-remediation-2026-12-02.md) |

## 2. 비밀번호와 요청이 지나가는 경로

### 2-1. 메모리, 스왑, 코어덤프

Omarchy 4.5와 4.6 RC2는 셸 프로세스 안의 QML 입력칸에서 polkit 대화로 응답을 제출하고 입력칸에 빈 문자열을 대입한다. 확인한 UI 코드에는 이전 문자열의 메모리를 명시적으로 덮어쓰는 처리가 보이지 않는다. 셸 프로세스가 계속 실행된다는 사실만으로 비밀번호가 세션 내내 남는다거나 덤프에서 복구된다고 단정할 수는 없다. [4.5 제출 처리](https://github.com/omacom/omarchy/blob/v4.5.0/shell/plugins/polkit/PolkitAgent.qml) · [RC2 제출 처리](https://github.com/omacom/omarchy/blob/v4.6.0-rc2/shell/plugins/polkit/PolkitAgent.qml#L272-L276)

hyprpolkitagent는 전용 에이전트 프로세스에서 입력을 받는다. 확인한 커밋의 헬퍼 전송 함수는 응답과 줄바꿈을 담은 `std::string`을 만든다. 이 경로에서는 전송용 문자열을 명시적으로 덮어쓰는 처리를 확인하지 못했다. [응답 전송 소스](https://github.com/hyprwm/hyprpolkitagent/blob/7d8031ce80627d979ad7058252a601b3f57569e9/src/core/PolkitListener.cpp#L547-L553)

sudo-pop의 상주 에이전트는 요청을 관리하고, 자식 프롬프트가 비밀번호를 받아 헬퍼로 보낸다. 자식은 보호 버퍼에서 삭제된 바이트와 사용이 끝난 비밀번호를 덮어쓴다. `mlock`이 성공하면 잠긴 버퍼 페이지가 스왑으로 나가는 것을 막는다. 최대절전 이미지와 앱 입력 훅 앞에서 OS·입력기·클립보드가 만든 사본은 이 보호 범위 밖이다. [버퍼 구현과 커널 잠금 시험](../src/secret.rs) · [입력 보호 범위](../issues/01-password-memory-copies.md)

sudo-pop은 비밀번호 입력 전에 `PR_SET_DUMPABLE=0`과 `RLIMIT_CORE=0`을 설정한다. 각 호출이 성공하면 프롬프트의 일반적인 동일 사용자 디버거 접근과 코어덤프 노출을 줄인다. 보호 호출이 실패하면 경고 후 계속 진행한다. Omarchy와 hyprpolkitagent에서 실제로 덤프에 무엇이 저장되는지는 이 비교에서 측정하지 않았다. [프로세스 보호 구현](../src/harden.rs)

### 2-2. 로그와 명령 기록

확인한 인증창 코드에서 입력한 비밀번호를 평문 로그에 쓰는 경로는 세 구현 모두에서 찾지 못했다. sudo-pop의 `SUDO_POP_DEBUG`를 켜면 요청 설명과 상세 필드, 사용자, PID 등이 출력될 수 있다. 셸 명령 기록 및 인증 성공·실패에 대한 감사 기록은 sudo, polkit, PAM, systemd와 셸의 설정을 따른다. 이 비교로 sudo-pop의 시스템 로그가 더 적다고 판단할 근거는 없다. [요청 디버그 출력](../src/agent.rs) · [sudo 호환 경로의 시도 횟수 기록](../src/attempts.rs)

### 2-3. 누가 창을 열거나 취소할 수 있는가

sudo-pop은 `BeginAuthentication`과 `CancelAuthentication` 각각에서 **메시지 발신자의 D-Bus 고유 이름이 현재 polkitd의 고유 이름과 일치하는지** 검사한다. polkitd가 교체되면 이전 소유자의 요청을 취소하고 새 소유자에게 다시 등록한다. 이 검사는 polkit 경로에 적용된다. sudo 호환 모드의 askpass는 호출자가 제공하는 응답 파이프를 신뢰한다. [발신자 검사](../src/agent.rs) · [소유자 교체 회귀 시험](../tests/agent_private_bus_smoke.rs) · [askpass](../src/askpass.rs)

Omarchy의 QML은 인증을 Quickshell의 polkit 서비스에 위임한다. hyprpolkitagent에서는 확인한 리스너 콜백에 polkitd 고유 이름과의 대조가 보이지 않는다. 실제 호출 가능 여부에는 시스템 D-Bus의 전송 정책과 하위 서비스의 처리도 관여한다. 이 소스 관찰만으로 임의 프로세스가 인증창을 띄우거나 다른 사용자의 인증 결과를 얻을 수 있다는 결론은 내릴 수 없다. [Omarchy 인증창](https://github.com/omacom/omarchy/blob/v4.6.0-rc2/shell/plugins/polkit/PolkitAgent.qml) · [hyprpolkitagent 메서드 등록](https://github.com/hyprwm/hyprpolkitagent/blob/7d8031ce80627d979ad7058252a601b3f57569e9/src/core/PolkitListener.cpp#L105-L125)

sudo-pop의 기본 설치 위치는 사용자 홈이다. 같은 사용자 권한으로 실행되는 프로그램이 설치 파일을 변경하거나 별도 인증창을 흉내 내는 상황은 정상 에이전트의 발신자 검사나 버퍼 삭제만으로 막을 수 없다. [사용자 소유 설치의 신뢰 범위](../issues/04-user-owned-agent-tampering.md)

### 2-4. 지문, 남은 시간, 잠금 횟수

Omarchy 4.5와 4.6 RC2에는 지문 대기 화면이 있다. sudo-pop도 PAM 구성과 덮개 상태에 따라 지문을 기다리며, PAM이 질문을 보내면 입력칸을 연다. 제출한 답은 해당 질문에만 전달한다. hyprpolkitagent의 확인 버전은 PAM 안내를 보여 주고 입력 요청이 오면 입력칸을 표시한다. [Omarchy 지문 처리](https://github.com/omacom/omarchy/blob/v4.5.0/shell/plugins/polkit/PolkitAgent.qml) · [sudo-pop 지문 처리](fingerprint.md)

sudo-pop의 run0 카운트다운은 호출자에게 남은 시간의 추정치이며 보통 25초에서 시작한다. 해당 PAM 스택이 `pam_faillock`을 사용하고 계정의 실패 기록을 읽을 수 있을 때만 남은 횟수를 표시한다. 잠긴 비밀번호에 대해 PAM이 등록 지문을 먼저 시도할 수 있다. [시간 계산](../src/agent.rs) · [잠금 횟수 계산](../src/attempts.rs)

### 2-5. 승인 대상 표시와 화면 공유

Omarchy 4.5는 polkit 메시지를 표시한다. 4.6 RC2는 `pkexec` 요청에서 명령을 별도 줄에 표시하고, 특정할 수 있을 때는 요청한 코딩 에이전트의 이름도 보여 준다. hyprpolkitagent는 요청 상세 필드나 메시지에 있는 명령 정보를 사용한다. sudo-pop은 `run0` 메시지에 임시 유닛 이름만 있어도 요청 PID와 UID를 확인한 뒤 읽을 수 있는 명령행과 인자를 제시한다. 프로세스는 자신의 명령행을 바꿀 수 있으므로 이 표시는 실행 내용을 증명하지 않는다. [Omarchy RC2 표시 코드](https://github.com/omacom/omarchy/blob/v4.6.0-rc2/shell/plugins/polkit/PolkitModel.js) · [sudo-pop 표시 정책](request-display-and-run0.md)

Omarchy는 레이어셸 오버레이에서 배타적 키보드 포커스를 요청한다. sudo-pop은 일반 창에 Hyprland의 포커스 규칙과 `no_screen_share` 규칙을 적용한다. 프로젝트의 기존 `grim` 시험에서는 규칙 적용 후 인증창 영역이 캡처에서 가려졌다. 이는 해당 캡처 경로의 결과다. [창 규칙](../assets/sudo-pop.lua) · [기존 캡처 시험 §6-2](rationale.md)

## 3. 정리 표

| 항목 | Omarchy 4.5 / 4.6 RC2 | hyprpolkitagent (확인 커밋) | sudo-pop 0.3.0-rc.1 |
|---|---|---|---|
| 비밀번호 입력과 제출 | 셸의 QML 입력칸을 제출 후 비움 | 전용 에이전트가 문자열을 헬퍼로 전송 | 요청별 자식이 입력을 받고 보호 버퍼를 사용 후 덮어씀 |
| 스왑과 코어덤프 | 실제 잔류·덤프 내용 미측정 | 실제 잔류·덤프 내용 미측정 | 성공 시 버퍼 페이지 스왑 방지 및 프롬프트 덤프 제한. 최대절전 이미지·외부 입력 사본은 범위 밖 |
| 비밀번호 평문 로깅 | 확인한 UI 경로에서 미발견 | 확인한 입력·제출 경로에서 미발견 | 확인한 입력·제출 경로에서 미발견. 디버그 모드는 요청 정보를 기록할 수 있음 |
| polkit 시작·취소 요청 | Quickshell에 위임. QML만으로 호출 가능 범위 판정 불가 | 콜백 내 고유 이름 대조 미확인. 버스 정책에 따른 실제 접근 범위 미검증 | 두 메서드 모두 현재 polkitd의 D-Bus 고유 이름과 일치해야 수락 |
| 사용자에게 보이는 승인 정보 | 4.5는 polkit 메시지, RC2는 pkexec 명령·요청자 표시 보강 | 요청에 포함된 명령 정보와 설명 | 읽을 수 있는 run0 요청 프로세스의 명령·인자, 작업 설명 및 조건부 시간·잠금 정보 |
| 지문 인증 | PAM 설정에 따른 센서 대기 화면 | PAM 안내와 입력 요청 전달 | PAM 설정에 따른 센서 대기 화면과 질문별 응답 처리 |

**판단.** 앱 내부의 비밀번호 잔류 가능성을 줄이는 데에는 sudo-pop의 요청별 프로세스, 버퍼 삭제, 조건부 메모리 잠금이 구체적인 이점이다. 전체 시스템에 남는 기록량이나 세 제품의 취약점 수를 순위화할 근거는 이번 비교에서 확보하지 않았다.
