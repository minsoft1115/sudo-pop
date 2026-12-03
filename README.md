# sudo-pop

**English** · [한국어](README.ko.md) · Release candidate [v0.3.0-rc.1](https://github.com/minsoft1115/sudo-pop/tree/v0.3.0-rc.1)

sudo-pop is an independent project for Omarchy that makes `run0` the default for everyday `sudo` commands. When you type `sudo pacman -Syu`, the wrapper calls `run0` as your user. Once polkit authorizes the request, systemd starts `pacman` in a separate service. This keeps the setuid-root sudo executable out of that command’s privilege elevation path. [How run0 works](https://www.freedesktop.org/software/systemd/man/262/run0.html)

<p align="center">
  <img src="screenshots/sudo-pop.png" width="440"
       alt="sudo-pop showing pacman -Syu above the password field, the time remaining, and the attempts left before lockout">
</p>

With sudo-pop as your active polkit agent, the same window handles terminal commands and desktop requests such as mounting a disk. Click the command to inspect its arguments before authenticating with a fingerprint or password, depending on your PAM setup. If you enter a password, a short-lived prompt process wipes its input buffer after use.

## Install and choose your authentication window

The installer adds a `sudo` wrapper to your shell’s PATH. System sudo remains available at `/usr/bin/sudo` for commands that need sudoers policy or sudo-specific options.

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
| Update Omarchy from Bash | `omarchy update` or `omarchy up` | The update uses system sudo. Options such as `-y` work as usual. |
| Use system sudo for another workflow | `sudo-pop-compat omarchy setup security fingerprint` | The workflow starts as your user. Its wrapped sudo calls use system sudo. |

With the current checkout installed, type **`omarchy update`** as usual in Bash. Ordinary `sudo` commands and updates launched from the menu follow their usual paths. With `v0.3.0-rc.1`, another shell, or an existing `omarchy` alias or function, use `sudo-pop-compat omarchy update` to select the same policy explicitly.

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
