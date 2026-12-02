# sudo-pop

**English** · [한국어](README.ko.md) · Release candidate [v0.3.0-rc.1](https://github.com/minsoft1115/sudo-pop/tree/v0.3.0-rc.1)

sudo-pop is an independent project for Omarchy. Its authentication window shows which terminal command or desktop action is requesting privileges. It supports fingerprints through the system’s PAM configuration and limits how long a password stays in memory.

<p align="center">
  <img src="screenshots/sudo-pop.png" width="440"
       alt="sudo-pop showing pacman -Syu above the password field, the time remaining, and the attempts left before lockout">
</p>

Click the command to see the requesting process’s arguments and polkit’s description of the action.

## Install and choose your authentication window

**Installing changes how your shell runs `sudo`.** The wrapper sends ordinary commands such as `sudo pacman -Syu` through `run0`, so polkit decides whether to authorize them. System sudo remains available at `/usr/bin/sudo`.

The installer builds from source and runs as your regular user. You’ll need Omarchy 4.0+, Hyprland 0.56+ with Lua configuration, systemd 256+, Rust, and a C linker.

```bash
curl -fsSL https://raw.githubusercontent.com/minsoft1115/sudo-pop/v0.3.0-rc.1/install.sh | bash -s -- --ref v0.3.0-rc.1
```

**If Omarchy still shows the prompt after installation**, its built-in agent is active. It may show a temporary `run-….service` name. To see the requesting command in sudo-pop’s window, switch agents and check the user service.

```bash
omarchy plugin disable omarchy.polkit
sudo-pop --init
systemctl --user status sudo-pop-agent.service
```

Look for `active (running)`. You can skip the switch to keep Omarchy’s window. Open a new terminal to load the shell wrapper, or run `source ~/.bashrc` in Bash.

## Which command should I use?

| What you want to do | Command | How it runs |
|---|---|---|
| Run an ordinary privileged command | `sudo pacman -Syu` | The installed wrapper uses system `run0`. Polkit decides whether authentication is required. |
| Use a sudo-specific option once | `/usr/bin/sudo -v` | System sudo applies its sudoers policy and authentication timestamp. |
| Use system sudo for an entire workflow | `sudo-pop-compat omarchy update` or `sudo-pop-compat omarchy setup security fingerprint` | The workflow starts as your user. Its wrapped sudo calls use system sudo, including non-interactive checks. |

In a terminal without a graphical session, `sudo-pop-compat` lets system sudo prompt on the TTY. Use system sudo for options such as `-E` and `-n` or for scripts that rely on sudo’s authentication timestamp. [Execution policy](docs/request-display-and-run0.md)

## What to expect at the prompt

- **Fingerprint or password.** If PAM is configured for fingerprints and the sensor is available, you can authenticate with a touch. The password field opens when PAM asks for it. [Fingerprint behavior](docs/fingerprint.md)
- **Time and attempts.** The run0 countdown shows the caller’s remaining time, typically 25 seconds at the start. When PAM uses `pam_faillock` and its tally is readable, the window also shows the attempts left before lockout.
- **Screen sharing.** With the installed Hyprland `no_screen_share` rule active, Hyprland excludes the prompt from screen sharing and recording.

## Password handling

A short-lived process receives the password and wipes its input buffer after use. Sudo-pop keeps that password out of its logs, command-line arguments, and environment. Shell history and system audit logs follow their usual policies for recording commands and authentication events. [Memory protection and limits](issues/01-password-memory-copies.md)

## Uninstall

```bash
curl -fsSL https://raw.githubusercontent.com/minsoft1115/sudo-pop/v0.3.0-rc.1/install.sh | bash -s -- --uninstall
```

From a checkout, run `./install.sh --uninstall`. If you disabled Omarchy’s agent during setup, restore it with `omarchy plugin enable omarchy.polkit`. Open a new terminal afterward.

## Development and verification

From a local checkout, `./install.sh` builds the checked-out source. The remote development installer builds `main` by default. If you use mise, this repository selects the latest Rust toolchain. [Development installer](https://github.com/minsoft1115/sudo-pop/blob/main/install.sh)

The release candidate was tested with a private D-Bus, a Hyprland window using a fake authentication helper, and an isolated minsh session. End-to-end fingerprint enrollment and a full OS update remain to be verified. [Test guide](tests/README.md) · [Verification record](docs/security-remediation-2026-12-02.md)

## License

[MIT](LICENSE)
