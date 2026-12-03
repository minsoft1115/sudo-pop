# sudo-pop

[English](README.md) · **한국어** · 릴리스 후보 [v0.3.0-rc.1](https://github.com/minsoft1115/sudo-pop/tree/v0.3.0-rc.1)

sudo-pop은 Omarchy에서 평소처럼 `sudo`를 입력하면서 일반 관리자 명령을 기본적으로 `run0`로 실행할 수 있게 해 주는 독립 프로젝트다. 예를 들어 `sudo pacman -Syu`를 입력하면 래퍼가 현재 사용자 권한으로 `run0`를 호출한다. polkit이 요청을 허용하면 systemd가 별도 서비스에서 `pacman`을 시작한다. 이 과정에서 setuid-root 권한이 설정된 시스템 sudo 실행 파일을 거치지 않는다. [run0의 동작 방식](https://www.freedesktop.org/software/systemd/man/262/run0.html)

<p align="center">
  <img src="screenshots/sudo-pop.png" width="440"
       alt="비밀번호 입력칸 위에 pacman -Syu가 보이고, 남은 시간과 잠금까지 남은 시도 횟수가 표시된 sudo-pop 창">
</p>

sudo-pop을 polkit 에이전트로 선택하면 터미널 명령과 디스크 마운트 같은 데스크톱 요청을 같은 창에서 확인할 수 있다. 명령을 클릭해 인자를 살펴보고, 시스템 PAM 설정에 따라 지문이나 비밀번호로 인증한다. 비밀번호를 입력하면 수명이 짧은 인증창 프로세스가 사용 후 입력 버퍼를 덮어쓴다.

## 설치와 인증창 선택

설치하면 셸의 PATH에 `sudo` 래퍼가 추가된다. sudoers 정책이나 sudo 전용 옵션이 필요한 명령은 `/usr/bin/sudo`로 직접 실행할 수 있다.

설치 스크립트는 일반 사용자로 실행하며 소스에서 빌드한다. Omarchy 4.0 이상, Lua 설정을 사용하는 Hyprland 0.56 이상, systemd 256 이상, Rust와 C 링커가 필요하다.

```bash
curl -fsSL https://raw.githubusercontent.com/minsoft1115/sudo-pop/v0.3.0-rc.1/install.sh | bash -s -- --ref v0.3.0-rc.1
```

**설치 후에도 Omarchy 인증창이 뜬다면** 기본 에이전트가 활성 상태다. 이때는 임시 서비스 이름(`run-….service`)이 보일 수 있다. 요청한 명령을 sudo-pop 창에서 보려면 에이전트를 전환하고 사용자 서비스 상태를 확인한다.

```bash
omarchy plugin disable omarchy.polkit
sudo-pop --init
systemctl --user status sudo-pop-agent.service
```

서비스 상태가 `active (running)`이면 실행 중이다. Omarchy 인증창을 계속 쓰려면 전환 단계는 건너뛰면 된다. 셸 래퍼를 적용하려면 새 터미널을 열거나 Bash에서 `source ~/.bashrc`를 실행한다.

## 어떤 명령을 쓰면 되나?

| 하려는 일 | 명령 | 실행 방식 |
|---|---|---|
| 일반 명령을 관리자 권한으로 실행 | `sudo pacman -Syu` | 설치된 래퍼가 시스템 `run0`를 실행하고 polkit이 인증 필요 여부를 판단한다. |
| sudo 전용 옵션을 한 번 사용 | `/usr/bin/sudo -v` | 시스템 sudo가 sudoers 정책과 인증 기록을 적용한다. |
| Bash에서 Omarchy 업데이트 | `omarchy update` 또는 `omarchy up` | 업데이트 동안 시스템 sudo를 사용한다. `-y` 등 기존 옵션도 그대로 쓸 수 있다. |
| 다른 작업 전체에서 시스템 sudo 사용 | `sudo-pop-compat omarchy setup security fingerprint` | 작업은 현재 사용자로 시작하고, 하위 스크립트가 래퍼를 통해 부르는 sudo는 시스템 sudo로 전달된다. |

현재 체크아웃을 설치한 Bash에서는 평소처럼 **`omarchy update`**를 입력하면 된다. 일반 `sudo`와 메뉴에서 시작한 업데이트의 실행 방식은 그대로다. 태그판 `v0.3.0-rc.1`, 다른 셸 또는 기존 `omarchy` 별칭·함수를 쓰는 환경에서는 `sudo-pop-compat omarchy update`로 명시할 수 있다.

그래픽 세션이 없는 터미널에서도 `sudo-pop-compat`을 쓰면 시스템 sudo가 TTY에서 인증을 요청할 수 있다. `-E`, `-n` 같은 sudo 전용 옵션이나 sudo 인증 기록이 필요한 스크립트에는 시스템 sudo를 사용한다. [실행 정책](docs/request-display-and-run0.md)

## 인증창에서 보이는 것

- **지문과 비밀번호.** PAM에 지문 인증이 설정돼 있고 센서를 사용할 수 있으면 지문으로 인증할 수 있다. 비밀번호 입력칸은 PAM이 비밀번호를 요청할 때 열린다. [지문 인증 동작](docs/fingerprint.md)
- **시간과 시도 횟수.** run0 카운트다운은 호출자에게 남은 시간을 보여 주며, 보통 25초에서 시작한다. PAM이 `pam_faillock`을 사용하고 실패 기록을 읽을 수 있으면 계정 잠금까지 남은 시도 횟수도 표시한다.
- **화면 공유.** 설치된 Hyprland의 `no_screen_share` 규칙이 적용되면 화면 공유와 녹화에서 인증창이 제외된다.

## 비밀번호 처리

수명이 짧은 별도 프로세스가 비밀번호를 받고 사용 후 입력 버퍼를 덮어쓴다. sudo-pop은 입력받은 비밀번호를 자체 로그, 명령줄 인자, 환경변수에 기록하지 않는다. 셸 히스토리와 시스템 감사 로그는 기존 정책에 따라 명령과 인증 이벤트를 기록한다. [메모리 보호 범위](issues/01-password-memory-copies.md)

## 제거

```bash
curl -fsSL https://raw.githubusercontent.com/minsoft1115/sudo-pop/v0.3.0-rc.1/install.sh | bash -s -- --uninstall
```

로컬 저장소에서는 `./install.sh --uninstall`을 실행한다. 설치할 때 Omarchy 에이전트를 껐다면 `omarchy plugin enable omarchy.polkit`으로 복구한다. 제거 후에는 새 터미널을 연다.

## 개발과 검증

로컬 저장소에서 `./install.sh`를 실행하면 현재 체크아웃을 빌드한다. 원격 개발판 설치 스크립트는 기본적으로 `main`을 빌드한다. mise를 사용하면 이 저장소는 최신 Rust 툴체인을 선택한다. [개발판 설치 스크립트](https://github.com/minsoft1115/sudo-pop/blob/main/install.sh)

이번 릴리스 후보는 사설 D-Bus, 모의 인증 helper에 연결된 Hyprland 창, 격리된 minsh 세션에서 검증했다. 실제 지문 등록과 OS 업데이트가 끝까지 완료되는지는 별도 실기 검증 대상으로 남아 있다. [테스트 안내](tests/README.md) · [검증 기록](docs/security-remediation-2026-12-02.md)

## 라이선스

[MIT](LICENSE)
