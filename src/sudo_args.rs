//! Parse the known portion of sudo's option grammar. The wrapper leaves option
//! forms it cannot interpret to system sudo, and askpass uses the same command
//! boundary when displaying its parent's arguments.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;

const SHORT_TAKES_VALUE: &[u8] = b"aCcDgpRrTtUu";
const SHORT_NO_VALUE: &[u8] = b"ABbEeHiKklNnPSsVv";
const LONG_TAKES_VALUE: &[&[u8]] = &[
    b"auth-type",
    b"close-from",
    b"login-class",
    b"chdir",
    b"group",
    b"host",
    b"other-user",
    b"prompt",
    b"chroot",
    b"role",
    b"command-timeout",
    b"type",
    b"user",
];
const LONG_NO_VALUE: &[&[u8]] = &[
    b"askpass",
    b"background",
    b"bell",
    b"edit",
    b"help",
    b"list",
    b"login",
    b"no-update",
    b"non-interactive",
    b"preserve-groups",
    b"remove-timestamp",
    b"reset-timestamp",
    b"set-home",
    b"shell",
    b"stdin",
    b"validate",
    b"version",
];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SudoArgs {
    pub command_start: Option<usize>,
    pub explicit_password_source: bool,
}

/// Sudo recognizes a leading token containing `=` as an environment
/// assignment unless it begins with `/` or `=`. Option tokens are parsed first.
fn is_assignment(arg: &OsStr) -> bool {
    let bytes = arg.as_bytes();
    !matches!(bytes.first(), Some(b'/' | b'=')) && bytes.contains(&b'=')
}

/// Scan up to the command. Unknown flags, long abbreviations, missing
/// option values and the context-dependent short `-h` are left to sudo.
/// A separate `--` operand is also left to sudo because it can affect how
/// a subsequent environment assignment is interpreted.
pub fn parse(args: &[OsString]) -> Option<SudoArgs> {
    let mut parsed = SudoArgs::default();
    let mut tokens = args.iter().enumerate();
    while let Some((i, token)) = tokens.next() {
        let arg = token.as_bytes();
        if arg == b"--" {
            parsed.command_start = tokens.next().map(|(i, _)| i);
            break;
        }

        if let Some(long) = arg.strip_prefix(b"--") {
            let (name, inline_value) = match long.iter().position(|&c| c == b'=') {
                Some(eq) => (&long[..eq], true),
                None => (long, false),
            };
            if LONG_TAKES_VALUE.contains(&name) {
                if !inline_value {
                    tokens.next().filter(|(_, value)| *value != "--")?;
                }
            } else if name != b"preserve-env" {
                if inline_value || !LONG_NO_VALUE.contains(&name) {
                    return None;
                }
                parsed.explicit_password_source |=
                    matches!(name, b"askpass" | b"non-interactive" | b"stdin");
            }
        } else if arg.len() > 1 && arg[0] == b'-' {
            let mut bundle = arg[1..].iter().copied().peekable();
            while let Some(flag) = bundle.next() {
                if SHORT_TAKES_VALUE.contains(&flag) {
                    if bundle.peek().is_none() {
                        tokens.next().filter(|(_, value)| *value != "--")?;
                    }
                    break;
                }
                if flag == b'h' && bundle.peek().is_some() {
                    break; // Attached hostname consumes the rest of the bundle.
                }
                if !SHORT_NO_VALUE.contains(&flag) {
                    return None;
                }
                parsed.explicit_password_source |= matches!(flag, b'A' | b'n' | b'S');
            }
        } else if !is_assignment(token) {
            parsed.command_start = Some(i);
            break;
        }
    }
    Some(parsed)
}

pub fn command_start(args: &[OsString]) -> Option<usize> {
    parse(args)?.command_start
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn recognizes_explicit_password_sources_among_assignments_and_options() {
        for option in [
            "-A",
            "-n",
            "-S",
            "-kn",
            "-nk",
            "--askpass",
            "--non-interactive",
            "--stdin",
        ] {
            let input = args(&["A=1", "-u", "root", "B-C=2", option, "C=3", "true"]);
            assert_eq!(
                parse(&input),
                Some(SudoArgs {
                    command_start: Some(6),
                    explicit_password_source: true,
                }),
                "{option}",
            );
        }
    }

    #[test]
    fn ignores_flag_spellings_that_are_values_or_command_arguments() {
        for (input, command) in [
            (&["pacman", "-Syu"][..], 0),
            (&["-u", "-n", "true"][..], 2),
            (&["--user", "-S", "true"][..], 2),
            (&["--user=-A", "true"][..], 1),
            (&["-un", "true"][..], 1),
            (&["--role", "-A", "true"][..], 2),
            (&["-t", "-S", "true"][..], 2),
            (&["-hhostS", "true"][..], 1),
            (&["A=1", "--", "B=2", "-n"][..], 2),
            (&["--preserve-env=NAME", "true"][..], 1),
            (&["--preserve-env", "true"][..], 1),
            (&["/tmp/tool=version", "-A"][..], 0),
            (&["=tool", "-A"][..], 0),
        ] {
            assert_eq!(
                parse(&args(input)),
                Some(SudoArgs {
                    command_start: Some(command),
                    explicit_password_source: false,
                }),
                "{input:?}",
            );
            assert_eq!(command_start(&args(input)), Some(command), "{input:?}");
        }
    }

    #[test]
    fn leaves_uncertain_syntax_to_sudo() {
        for input in [
            &["ENV=1", "--non-inter", "true"][..],
            &["--unknown", "true"][..],
            &["--stdin=yes", "true"][..],
            &["-kZ", "true"][..],
            &["-h"][..],
            &["-h", "host", "-S", "true"][..],
            &["-kh", "true"][..],
            &["--user"][..],
            &["--user", "--", "ENV=1", "true"][..],
            &["-u"][..],
        ] {
            assert_eq!(parse(&args(input)), None, "{input:?}");
            assert_eq!(command_start(&args(input)), None, "{input:?}");
        }
    }

    #[test]
    fn recognizes_options_that_do_not_need_a_command() {
        for arg in ["-k", "-v", "-l", "--", "--help"] {
            assert_eq!(parse(&args(&[arg])), Some(SudoArgs::default()));
        }
        assert_eq!(
            parse(&args(&["-e", "/etc/hosts"])),
            Some(SudoArgs {
                command_start: Some(1),
                explicit_password_source: false,
            }),
        );
    }
}
