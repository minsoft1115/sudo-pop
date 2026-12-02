//! Use a fake systemctl so installer tests do not touch the user manager.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn a_daemon_reload_error_fails_init_before_agent_detection() {
    let dir = std::env::temp_dir().join(format!("sudo-pop-cli-init-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let systemctl = dir.join("systemctl");
    let log = dir.join("systemctl.log");
    fs::write(
        &systemctl,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$SUDO_POP_TEST_SYSTEMCTL_LOG\"\necho 'manager unavailable' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o700)).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_sudo-pop"))
        .arg("--init")
        .env("HOME", &dir)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("PATH", &dir)
        .env("SUDO_POP_TEST_SYSTEMCTL_LOG", &log)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("systemctl daemon-reload failed"),
        "{stderr}"
    );
    assert!(stderr.contains("manager unavailable"), "{stderr}");
    assert_eq!(fs::read_to_string(log).unwrap(), "--user daemon-reload\n");
    fs::remove_dir_all(dir).unwrap();
}
