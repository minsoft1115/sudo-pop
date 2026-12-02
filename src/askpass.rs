//! Askpass mode — the process sudo forks to collect a password.
//!
//! Reached through the symlink whose basename is `askpass`; sudo hands us the
//! prompt as argv[1] and reads the first line of our stdout. It knows nothing
//! about the terminal the command will run in, and neither do we; that
//! separation is the whole point.
//!
//! The invoking program is trusted to supply the response pipe. The basename
//! selects a protocol, and sudo does not give the helper proof of who reads
//! that pipe. In the normal setuid flow sudo drops the child's privileges before
//! exec, so Linux ptrace access checks can deny access to the parent's
//! executable and open descriptors.
//!
//! This is one turn of the same conversation the agent has many of, so it uses
//! the same window. Only the destination differs: here the answer goes to the
//! descriptor sudo is reading rather than to the polkit helper.

use std::ffi::OsString;
use std::sync::mpsc::channel;

use crate::gui::{self, FromUi, Subject, ToUi};
use crate::secret::PasswordChannel;
use crate::{attempts, harden, invocation};

/// Shown when sudo gives us no prompt of its own.
const DEFAULT_PROMPT: &str = "Password:";

/// Entry point for askpass mode. Never returns.
///
/// Exit 0 means a password was written. Every other outcome exits non-zero
/// having written nothing at all -- an empty line reads as a wrong password and
/// costs an attempt out of the shared faillock budget.
pub fn run(prompt: Option<OsString>) -> ! {
    harden::apply();
    if std::env::var_os("SUDO_POP_DEBUG").is_some_and(|v| !v.is_empty()) {
        harden::report();
    }

    let channel_out = match PasswordChannel::take() {
        Ok(channel) => channel,
        Err(e) => {
            eprintln!("sudo-pop: cannot isolate stdout: {e}");
            std::process::exit(1);
        }
    };

    // Refuse before drawing anything when the per-command allowance is spent:
    // prompting there can only waste an attempt.
    if attempts::used() >= attempts::MAX_ATTEMPTS {
        eprintln!("sudo-pop: too many attempts for one command");
        std::process::exit(1);
    }

    let prompt = prompt
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_PROMPT.to_owned());

    // sudo's PAM already had its fingerprint opportunity before invoking
    // askpass. We only gate password entry here, and show why it is blocked.
    let budget = attempts::budget(attempts::SUDO_SERVICE);
    let locked = budget.as_ref().and_then(attempts::Budget::refusal);
    let attempts = budget.and_then(|budget| budget.status());

    let (to_ui_tx, to_ui_rx) = channel::<ToUi>();
    let (from_ui_tx, from_ui_rx) = channel::<FromUi>();

    let worker = std::thread::spawn(move || {
        if let Some(reason) = locked {
            let _ = to_ui_tx.send(ToUi::Locked(reason));
            let _ = to_ui_tx.send(ToUi::Done);
            return false;
        }
        const PROMPT_ID: u64 = 1;
        let _ = to_ui_tx.send(ToUi::Prompt {
            id: PROMPT_ID,
            text: prompt,
            echo: false,
        });
        let written = match gui::receive_answer(&from_ui_rx, PROMPT_ID) {
            Some(mut secret) => {
                if let Some(reason) = attempts::budget(attempts::SUDO_SERVICE)
                    .as_ref()
                    .and_then(attempts::Budget::refusal)
                {
                    secret.wipe();
                    let _ = to_ui_tx.send(ToUi::Locked(reason));
                    let _ = to_ui_tx.send(ToUi::Done);
                    return false;
                }
                attempts::record();
                let sent = channel_out.send(&secret).is_ok();
                secret.wipe();
                sent
            }
            None => false,
        };
        let _ = to_ui_tx.send(ToUi::Done);
        written
    });

    // sudo authenticates the invoking user; name them for the window.
    // SAFETY: getuid cannot fail.
    let user = crate::username(unsafe { libc::getuid() });
    let subject = Subject {
        command: invocation::command_from_sudo(),
        action: None,
        // sudo's own path has no polkit action and no sentence to show; the
        // command line is the whole of what there is to say.
        purpose: None,
        message: "sudo".to_owned(),
        user,
        attempts,
        // sudo waits for us as long as we take; there is no deadline to show.
        deadline: None,
        fingerprint_wait: false,
    };

    if let Err(e) = gui::run(subject, to_ui_rx, from_ui_tx) {
        eprintln!("sudo-pop: {e}");
        std::process::exit(1);
    }

    match worker.join() {
        Ok(true) => std::process::exit(0),
        _ => std::process::exit(1),
    }
}
