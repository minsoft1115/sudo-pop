//! CLI routing tests. No authentication or privileged command is executed.
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Command;

fn wrapper() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_sudo-pop"));
    cmd.env_remove("SUDO_POP_MODE")
        .env_remove("SUDO_POP_RUN0")
        .env_remove("SUDO_POP_TEST_EXEC")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env("PATH", "/nonexistent/sudo-pop-test");
    cmd
}

#[test]
fn unsupported_requests_fail_without_sudo_or_a_display() {
    for args in [
        vec![],
        vec!["--"],
        vec!["-v"],
        vec!["-k"],
        vec!["-l"],
        vec!["-E", "true"],
        vec!["-u", "root", "true"],
        vec!["-A", "true"],
        vec!["-n", "true"],
        vec!["-S", "true"],
        vec!["VAR=1", "true"],
    ] {
        let out = wrapper().args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("run0-only mode"));
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn invalid_policy_and_legacy_override_are_errors() {
    for (name, value, expected) in [
        ("SUDO_POP_MODE", "typo", "SUDO_POP_MODE must be"),
        ("SUDO_POP_RUN0", "0", "conflicts with run0-only mode"),
    ] {
        let out = wrapper().env(name, value).arg("true").output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains(expected));
    }
}

#[test]
fn help_describes_default_and_explicit_escape_route() {
    let out = wrapper().arg("--help").output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("run0 only"));
    assert!(text.contains("/usr/bin/sudo"));
}

fn compat_launcher() -> Command {
    let mut cmd = wrapper();
    cmd.arg0("sudo-pop-compat")
        .env("SUDO_POP_MODE", "run0")
        .env("SUDO_POP_RUN0", "1");
    cmd
}

#[test]
fn compat_launcher_passes_policy_and_original_arguments_to_descendants() {
    let report = r#"printf '%s\0' "$SUDO_POP_MODE" "$SUDO_POP_RUN0" "$@"; exit 37"#;
    let output = compat_launcher()
        .env("PATH", "/bin")
        .args([
            "sh",
            "-c",
            r#"exec sh -c "$@""#,
            "workflow",
            report,
            "child",
        ])
        .args(["a b", "", "-n", "*"])
        .arg(OsStr::from_bytes(b"x\xff"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(37));
    assert_eq!(
        output.stdout,
        b"compat\x000\x00a b\x00\x00-n\x00*\x00x\xff\x00"
    );
}

#[test]
fn compat_launcher_reports_startup_errors_and_preserves_signals() {
    for (args, expected) in [
        (&[][..], 2),
        (&[""][..], 2),
        (&["--help"][..], 0),
        (&["missing"][..], 127),
        (&["/"][..], 126),
    ] {
        let status = compat_launcher().args(args).output().unwrap().status;
        assert_eq!(status.code(), Some(expected), "{args:?}");
    }
    let status = compat_launcher()
        .args(["/bin/sh", "-c", "kill -TERM $$"])
        .status()
        .unwrap();
    assert_eq!(status.signal(), Some(libc::SIGTERM));
}
