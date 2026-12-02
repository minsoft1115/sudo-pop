//! The D-Bus side: register, answer polkit, and nothing else.
//!
//! Two things have to happen at once here. A request blocks until the user
//! answers -- up to the caller's 25 seconds -- and `CancelAuthentication` for
//! that same request can arrive in the middle of it. So the methods are async
//! and the work between them is shared through locks rather than a call stack.
//!
//! The password is not in this file, and not in this process. Every request is
//! handed to a child (`--agent-prompt`) and the only thing that comes back is
//! an exit code plus ownership of helper sockets for background cleanup.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_process::{Command, Stdio};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use zbus::interface;
use zbus::wire::OwnedVariant;

use crate::prompt;

/// An identity polkit will accept, as it comes off the wire.
pub type Identity = (String, HashMap<String, OwnedVariant>);

pub struct Agent {
    state: Mutex<AgentState>,
    /// Quit after one handled request (spike runs).
    pub once: bool,
    /// One request at a time. A second one waits here rather than putting a
    /// second window on screen.
    turn: async_lock::Mutex<()>,
    cleanup: crate::cleanup::Gate,
}

type RequestKey = (String, String);

struct AgentState {
    polkitd: Option<String>,
    // Key by sender as well as cookie so a new polkitd can reuse a cookie.
    requests: HashMap<RequestKey, RequestState>,
}

enum RequestState {
    EarlyCancel(Instant),
    Queued,
    Cancelled,
    Running {
        pidfd: Arc<OwnedFd>,
        cancelling: bool,
    },
}

impl RequestState {
    fn cancel(&mut self) {
        match self {
            Self::Queued => *self = Self::Cancelled,
            Self::Running { pidfd, cancelling } if !*cancelling => {
                pidfd_signal(pidfd, libc::SIGTERM);
                // A delayed kill only applies while this request owns its
                // pidfd, even if another request reuses the cookie.
                let target = Arc::downgrade(pidfd);
                *cancelling = true;
                std::thread::spawn(move || {
                    std::thread::sleep(CANCEL_GRACE);
                    if let Some(pidfd) = target.upgrade() {
                        pidfd_signal(&pidfd, libc::SIGKILL);
                    }
                });
            }
            Self::EarlyCancel(_) | Self::Cancelled | Self::Running { .. } => {}
        }
    }
}

struct Request<'a> {
    agent: &'a Agent,
    key: RequestKey,
}

impl Request<'_> {
    fn queued(&self) -> bool {
        self.agent
            .state
            .lock()
            .is_ok_and(|state| matches!(state.requests.get(&self.key), Some(RequestState::Queued)))
    }

    fn register(&self, pidfd: OwnedFd) -> bool {
        let Ok(mut state) = self.agent.state.lock() else {
            return false;
        };
        if let Some(entry @ RequestState::Queued) = state.requests.get_mut(&self.key) {
            *entry = RequestState::Running {
                pidfd: Arc::new(pidfd),
                cancelling: false,
            };
            true
        } else {
            false
        }
    }
}

impl Drop for Request<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.agent.state.lock() {
            state.requests.remove(&self.key);
        }
    }
}

impl AgentState {
    fn authenticate<'a>(&self, sender: Option<&'a str>) -> zbus::fdo::Result<&'a str> {
        if let Some(sender) = sender
            && Some(sender) == self.polkitd.as_deref()
        {
            Ok(sender)
        } else {
            Err(zbus::fdo::Error::AccessDenied("not polkit".into()))
        }
    }
}

impl Agent {
    pub fn new(polkitd: String, once: bool) -> Self {
        Self {
            state: Mutex::new(AgentState {
                polkitd: Some(polkitd),
                requests: HashMap::new(),
            }),
            once,
            turn: async_lock::Mutex::new(()),
            cleanup: Arc::new(Mutex::new(false)),
        }
    }

    /// Retire old requests when polkitd disconnects or changes its owner.
    pub fn update_polkitd(&self, previous: Option<&str>, owner: Option<&str>) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        // Signals queued before the initial owner lookup can describe an
        // earlier registration. Only apply a transition from the known owner.
        if state.polkitd.as_deref() != previous || previous == owner {
            return false;
        }
        state.requests.retain(|_, request| {
            if matches!(request, RequestState::EarlyCancel(_)) {
                return false;
            }
            request.cancel();
            true
        });
        state.polkitd = owner.map(str::to_owned);
        true
    }

    fn track_request(&self, sender: Option<&str>, cookie: &str) -> zbus::fdo::Result<Request<'_>> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| zbus::fdo::Error::Failed("agent state unavailable".into()))?;
        let sender = state.authenticate(sender)?;
        let key = (sender.to_owned(), cookie.to_owned());
        use std::collections::hash_map::Entry;
        match state.requests.entry(key.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(RequestState::Queued);
            }
            Entry::Occupied(mut entry) if matches!(entry.get(), RequestState::EarlyCancel(_)) => {
                entry.insert(RequestState::Cancelled);
            }
            Entry::Occupied(_) => {
                return Err(zbus::fdo::Error::Failed("duplicate cookie".into()));
            }
        }
        Ok(Request { agent: self, key })
    }

    fn cancel_request(&self, sender: Option<&str>, cookie: String) -> zbus::fdo::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| zbus::fdo::Error::Failed("agent state unavailable".into()))?;
        let sender = state.authenticate(sender)?;
        let key = (sender.to_owned(), cookie);
        if let Some(request) = state.requests.get_mut(&key) {
            request.cancel();
        } else {
            // Dispatch can run a cancel before its begin is polled. Bound
            // these unmatched cancels without evicting active requests.
            let unmatched = state.requests.iter().filter_map(|(key, request)| {
                if let RequestState::EarlyCancel(recorded) = request {
                    Some((key, recorded))
                } else {
                    None
                }
            });
            if unmatched.clone().count() >= 256
                && let Some((oldest, _)) = unmatched.min_by_key(|(_, recorded)| *recorded)
            {
                let oldest = oldest.clone();
                state.requests.remove(&oldest);
            }
            state
                .requests
                .insert(key, RequestState::EarlyCancel(Instant::now()));
        }
        Ok(())
    }
}

/// How long the caller waits for the whole authentication before giving up.
///
/// **Not ours.** It is the default method-call timeout of the bus library the
/// caller uses -- 25 seconds for sd-bus (`run0`, `systemctl`) and for GDBus
/// (udisks, NetworkManager), measured at 25.03 s end to end. A caller that
/// passes its own timeout is not covered, so what the window draws from this is
/// a countdown, not a promise: our own backstop stays a little longer and the
/// request really ends when polkitd cancels it. Where the caller's own clock
/// can be read it shortens this (`caller_timeout`); nothing lengthens it.
const CALLER_TIMEOUT: Duration = Duration::from_secs(25);

/// The caller's clock as far as we can know it.
///
/// An sd-bus client takes its method-call timeout from `SYSTEMD_BUS_TIMEOUT`
/// in its own environment, and polkitd names that client as the subject, so
/// its `/proc/<pid>/environ` says how long it will wait. The kernel lets only
/// the same uid read that file, and not for a setuid process, so a subject we
/// cannot read (gone, `pkexec`, somebody else's) keeps the default.
///
/// The request also passes through PID 1, whose own 25 s clock we cannot read,
/// and the deadline is the shorter of the two. So this only ever shortens the
/// countdown: a caller with `=5` is shown 5, one with `=120` or `infinity` is
/// still shown 25 (rationale §23).
fn caller_timeout(subject_pid: u32) -> Duration {
    if subject_pid == 0 {
        return CALLER_TIMEOUT;
    }
    std::fs::read(format!("/proc/{subject_pid}/environ"))
        .ok()
        .and_then(|environ| bus_timeout_in(&environ))
        .map_or(CALLER_TIMEOUT, |theirs| theirs.min(CALLER_TIMEOUT))
}

/// `SYSTEMD_BUS_TIMEOUT` out of a NUL-separated environment block, as sd-bus
/// would read it: the first entry wins, and a value it would reject (empty,
/// zero, unparsable) means the default, which is `None` here.
fn bus_timeout_in(environ: &[u8]) -> Option<Duration> {
    let value = environ
        .split(|b| *b == 0)
        .find_map(|entry| entry.strip_prefix(b"SYSTEMD_BUS_TIMEOUT="))?;
    parse_sec(std::str::from_utf8(value).ok()?)
}

/// systemd's time syntax, the part of it a timeout can be written in: a bare
/// number is seconds, else each part is a number (with an optional fraction)
/// and a unit, with whitespace allowed between and around them, and the parts
/// add up. `0` is `None` because sd-bus falls back to its default for it;
/// `infinity` is `None` because a caller with no clock cannot shorten ours.
/// Anything systemd would reject is `None` too, so a caller we cannot follow
/// is shown the default rather than a guess.
fn parse_sec(text: &str) -> Option<Duration> {
    let text = text.trim();
    if text.is_empty() || text == "infinity" {
        return None;
    }
    let mut total = Duration::ZERO;
    let mut rest = text;
    let mut first = true;
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        let (number, after) = rest.split_at(digits);
        let number: f64 = number.parse().ok()?;
        let after = after.trim_start();
        let unit_len = after
            .find(|c: char| !c.is_ascii_alphabetic() && c != 'µ')
            .unwrap_or(after.len());
        let (unit, after) = after.split_at(unit_len);
        // A bare number is seconds only when it is the whole value, as in
        // systemd: after a unit has been given, every part needs one.
        if unit.is_empty() && !first {
            return None;
        }
        first = false;
        let usec_per_unit: f64 = match unit {
            "" | "s" | "sec" | "second" | "seconds" => 1_000_000.0,
            "ms" | "msec" => 1_000.0,
            "us" | "usec" | "µs" => 1.0,
            "ns" | "nsec" => 0.001,
            "m" | "min" | "minute" | "minutes" => 60_000_000.0,
            "h" | "hr" | "hour" | "hours" => 3_600_000_000.0,
            "d" | "day" | "days" => 86_400_000_000.0,
            _ => return None,
        };
        total += Duration::from_micros((number * usec_per_unit) as u64);
        rest = after.trim_start();
    }
    (total > Duration::ZERO).then_some(total)
}

/// How long a cancelled child gets to leave on its own before SIGKILL.
///
/// SIGTERM is a request: the child turns it into a cancel so the helper
/// channel is dropped cleanly (`prompt::TERMINATED`). A child whose window
/// loop is stuck would ignore that, so the cancel is made certain by a second,
/// unconditional signal a little later. The child normally exits within one
/// frame, well inside this.
const CANCEL_GRACE: Duration = Duration::from_secs(2);

/// Per-request tracing goes to the journal, so it is off unless asked for.
/// Only the security-relevant lines (a refused sender, an error) log always.
fn tracing() -> bool {
    std::env::var_os("SUDO_POP_DEBUG").is_some_and(|v| !v.is_empty())
}

/// A child exit code that ends the request without a D-Bus error. Success and
/// cancellation (and a refusal before any prompt, which the child also reports
/// as cancelled) return normally; anything else becomes an error, and an error
/// makes polkitd re-issue the request -- the reopen-forever trap of §3-3.
fn is_ok_exit(code: i32) -> bool {
    matches!(code, prompt::EXIT_SUCCESS | prompt::EXIT_CANCELLED)
}

/// Send a signal through a pidfd. Immune to pid reuse: after the child exits
/// this fails with ESRCH rather than reaching a recycled pid.
fn pidfd_signal(pidfd: &OwnedFd, sig: i32) {
    // SAFETY: a plain syscall with integer arguments; a null siginfo and no
    // flags. The borrowed pidfd remains open for the syscall.
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd() as libc::c_long,
            sig as libc::c_long,
            0 as libc::c_long,
            0 as libc::c_long,
        );
    }
}

#[interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl Agent {
    #[allow(clippy::too_many_arguments)]
    async fn begin_authentication(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        action_id: String,
        message: String,
        icon_name: String,
        details: HashMap<String, String>,
        cookie: String,
        identities: Vec<Identity>,
    ) -> zbus::fdo::Result<()> {
        let started = Instant::now();
        if tracing() {
            println!("\n== BeginAuthentication ==  {}", crate::stamp());
            println!("  action_id  : {action_id}");
            println!("  message    : {message}");
            println!("  icon_name  : {icon_name}");
            println!("  details    : {details:?}");
        }

        let sender = header.sender().map(|s| s.as_str());
        let request = self.track_request(sender, &cookie).inspect_err(|error| {
            eprintln!("sudo-pop: rejected begin from {sender:?}: {error}");
        })?;

        let Some((uid, name)) = crate::choose_identity(&identities) else {
            return Err(zbus::fdo::Error::Failed("no usable identity".into()));
        };
        let subject_pid: u32 = details
            .get("polkit.subject-pid")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if tracing() {
            println!("  chosen     : {name} (uid {uid}), subject pid {subject_pid}");
        }

        // Queue: one window at a time. Held for the whole request.
        let _turn = self.turn.lock().await;

        // A cancel may have arrived while this waited its turn. If so, end it
        // now rather than opening a window for a request polkitd has dropped.
        if !request.queued() {
            if tracing() {
                println!("  cancelled before it started");
            }
            return Ok(());
        }

        // Measured from the top of this method, not from the child's start:
        // a request that waited its turn in the queue has already spent some
        // of the caller's patience, and the window must not offer it again.
        let timeout = caller_timeout(subject_pid);
        let left = timeout.saturating_sub(started.elapsed());
        if tracing() {
            println!(
                "  left       : {} ms (caller waits {} ms)",
                left.as_millis(),
                timeout.as_millis()
            );
        }
        if left.is_zero() {
            return Ok(());
        }
        let code = self
            .ask(&request, &name, subject_pid, &message, &action_id, left)
            .await;

        if tracing() {
            println!(
                "  exit {code}  ({} 초 경과, {})",
                started.elapsed().as_secs_f32().round(),
                crate::stamp()
            );
        }
        if self.once {
            crate::HANDLED.store(true, std::sync::atomic::Ordering::SeqCst);
        }

        if is_ok_exit(code) {
            // Success, cancel, or a refusal before any prompt all end the
            // request normally. An error would have polkitd hand it straight
            // back and the window would reopen forever.
            Ok(())
        } else {
            Err(zbus::fdo::Error::Failed("authentication failed".into()))
        }
    }

    /// polkit gives up on a request -- the caller stopped waiting, or the
    /// action was withdrawn. Close the window that belongs to that cookie.
    async fn cancel_authentication(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        cookie: String,
    ) -> zbus::fdo::Result<()> {
        let sender = header.sender().map(|s| s.as_str());
        self.cancel_request(sender, cookie).inspect_err(|error| {
            eprintln!("sudo-pop: rejected cancel from {sender:?}: {error}");
        })
    }
}

impl Agent {
    /// Run one request in a child and wait for its exit code.
    #[allow(clippy::too_many_arguments)]
    async fn ask(
        &self,
        request: &Request<'_>,
        username: &str,
        subject_pid: u32,
        message: &str,
        action_id: &str,
        left: std::time::Duration,
    ) -> i32 {
        let Ok(exe) = std::env::current_exe() else {
            return prompt::EXIT_FAILED;
        };

        let Ok((mut control, prompt_control)) = UnixStream::pair() else {
            return prompt::EXIT_FAILED;
        };
        let child = Command::new(exe)
            .arg("--agent-prompt")
            .kill_on_drop(true)
            .env("SUDO_POP_USER", username)
            .env("SUDO_POP_SUBJECT_PID", subject_pid.to_string())
            .env("SUDO_POP_MESSAGE", message)
            .env("SUDO_POP_ACTION", action_id)
            .env("SUDO_POP_LEFT_MS", left.as_millis().to_string())
            .stdin(Stdio::from(OwnedFd::from(prompt_control)))
            .spawn();

        let mut child = match child {
            Ok(c) => c,
            Err(e) => {
                eprintln!("sudo-pop: cannot start the prompt: {e}");
                return prompt::EXIT_FAILED;
            }
        };

        // The prompt waits on its private socket until the agent has a
        // cancellation handle and can pass it the cookie.
        let pid = child.id();
        // SAFETY: the unreaped child reserves this PID until we wait for it.
        let pidfd =
            unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::c_long, 0 as libc::c_long) }
                as i32;
        if pidfd < 0 {
            eprintln!(
                "sudo-pop: cannot open pidfd for the prompt child: {}",
                std::io::Error::last_os_error()
            );
            return prompt::EXIT_FAILED;
        }
        // SAFETY: pidfd_open returned an owned file descriptor.
        if !request.register(unsafe { OwnedFd::from_raw_fd(pidfd) }) {
            return prompt::EXIT_CANCELLED;
        }

        // This private socket carries the cookie and helper fd transfers,
        // never passwords. Start tracking before the prompt can send PAM data.
        let cookie = &request.key.1;
        if writeln!(control, "{cookie}").is_err() {
            return prompt::EXIT_FAILED;
        }
        let cleanup = Arc::clone(&self.cleanup);
        std::thread::spawn(move || crate::cleanup::serve(control, cleanup));

        match child.status().await {
            Ok(status) => status.code().unwrap_or(prompt::EXIT_CANCELLED),
            Err(e) => {
                eprintln!("sudo-pop: prompt did not finish: {e}");
                prompt::EXIT_FAILED
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_polkitd_owner_can_begin_or_cancel() {
        let agent = Agent::new(":1.12".to_owned(), false);
        let request = agent.track_request(Some(":1.12"), "active").unwrap();
        for sender in [Some(":1.99"), None] {
            assert!(matches!(
                agent.track_request(sender, "other"),
                Err(zbus::fdo::Error::AccessDenied(_))
            ));
            assert!(matches!(
                agent.cancel_request(sender, "active".to_owned()),
                Err(zbus::fdo::Error::AccessDenied(_))
            ));
        }
        assert!(request.queued());
        assert_eq!(agent.state.lock().unwrap().requests.len(), 1);
    }

    #[test]
    fn the_dbus_cancel_method_checks_the_header_sender() {
        let agent = Agent::new(":1.12".to_owned(), false);
        let request = agent.track_request(Some(":1.12"), "cookie").unwrap();

        for sender in [":1.99", ":1.12"] {
            let message = zbus::Message::method_call("/test", "CancelAuthentication")
                .sender(sender)
                .build(&"cookie")
                .unwrap();
            let result = futures_lite::future::block_on(
                agent.cancel_authentication(message.header(), "cookie".to_owned()),
            );
            if sender == ":1.12" {
                assert!(result.is_ok());
                assert!(!request.queued());
            } else {
                assert!(matches!(result, Err(zbus::fdo::Error::AccessDenied(_))));
                assert!(request.queued());
            }
        }
    }

    #[test]
    fn success_and_cancel_end_without_an_error() {
        assert!(is_ok_exit(prompt::EXIT_SUCCESS));
        assert!(is_ok_exit(prompt::EXIT_CANCELLED));
        assert!(
            !is_ok_exit(prompt::EXIT_FAILED),
            "a real failure is a D-Bus error"
        );
        assert!(!is_ok_exit(42), "an unexpected code is a D-Bus error");
    }

    #[test]
    fn a_cancel_before_begin_is_consumed_by_one_request() {
        let agent = Agent::new(":1.12".to_owned(), false);
        let sender = Some(":1.12");
        agent.cancel_request(sender, "cookie".to_owned()).unwrap();

        let request = agent.track_request(sender, "cookie").unwrap();
        assert!(!request.queued());
        drop(request);

        assert!(agent.track_request(sender, "cookie").unwrap().queued());
    }

    #[test]
    fn a_cancel_after_queue_check_prevents_child_registration() {
        let agent = Agent::new(":1.12".to_owned(), false);
        let sender = Some(":1.12");
        let request = agent.track_request(sender, "cookie").unwrap();
        assert!(request.queued());
        agent.cancel_request(sender, "cookie".to_owned()).unwrap();
        let (placeholder, _peer) = UnixStream::pair().unwrap();
        assert!(!request.register(placeholder.into()));
        drop(request);
        assert!(agent.state.lock().unwrap().requests.is_empty());
    }

    #[test]
    fn a_cancel_after_registration_signals_the_child() {
        use std::os::unix::process::ExitStatusExt;

        let agent = Agent::new(":1.12".to_owned(), false);
        let sender = Some(":1.12");
        let request = agent.track_request(sender, "cookie").unwrap();
        let mut sleeper = Sleeper::with(None);
        // SAFETY: the test owns and has not reaped the child.
        let raw = unsafe {
            libc::syscall(
                libc::SYS_pidfd_open,
                sleeper.pid() as libc::c_long,
                0 as libc::c_long,
            )
        } as i32;
        assert!(
            raw >= 0,
            "pidfd_open failed: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: pidfd_open returned an owned file descriptor.
        assert!(request.register(unsafe { OwnedFd::from_raw_fd(raw) }));
        agent.cancel_request(sender, "cookie".to_owned()).unwrap();

        let deadline = Instant::now() + CANCEL_GRACE;
        let status = loop {
            if let Some(status) = sleeper.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "child did not receive SIGTERM");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        drop(request);
        assert!(agent.state.lock().unwrap().requests.is_empty());
    }

    #[test]
    fn unmatched_cancels_are_bounded_without_evicting_active_cancels() {
        let agent = Agent::new(":1.12".to_owned(), false);
        let sender = Some(":1.12");
        let request = agent.track_request(sender, "active").unwrap();
        agent.cancel_request(sender, "active".to_owned()).unwrap();

        for i in 0..300 {
            agent.cancel_request(sender, format!("cookie{i}")).unwrap();
        }

        assert!(!request.queued());
        assert_eq!(agent.state.lock().unwrap().requests.len(), 257);
        assert!(!agent.track_request(sender, "cookie299").unwrap().queued());
    }

    #[test]
    fn replacing_polkitd_retires_old_requests_and_their_cancel_markers() {
        let agent = Agent::new(":1.12".to_owned(), false);
        let old_sender = Some(":1.12");
        let old = agent.track_request(old_sender, "cookie").unwrap();
        agent
            .cancel_request(old_sender, "early".to_owned())
            .unwrap();
        assert!(!agent.update_polkitd(Some(":1.11"), None));
        assert!(old.queued());
        assert!(agent.update_polkitd(old_sender, None));
        assert!(!old.queued());
        assert!(
            agent
                .cancel_request(old_sender, "cookie".to_owned())
                .is_err()
        );

        let new_sender = Some(":1.13");
        assert!(agent.update_polkitd(None, new_sender));
        let new = agent.track_request(new_sender, "cookie").unwrap();
        assert!(agent.track_request(new_sender, "early").unwrap().queued());
        drop(old);
        assert!(new.queued());
    }

    #[test]
    fn systemd_time_syntax_is_read_the_way_sd_bus_reads_it() {
        assert_eq!(
            parse_sec("5"),
            Some(Duration::from_secs(5)),
            "bare = seconds"
        );
        assert_eq!(parse_sec("5s"), Some(Duration::from_secs(5)));
        assert_eq!(parse_sec("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(parse_sec("1.5s"), Some(Duration::from_millis(1500)));
        assert_eq!(parse_sec("1min"), Some(Duration::from_secs(60)));
        assert_eq!(parse_sec("2h"), Some(Duration::from_secs(7200)));
        assert_eq!(parse_sec(" 1min 30s "), Some(Duration::from_secs(90)));
        assert_eq!(
            parse_sec("5 s"),
            Some(Duration::from_secs(5)),
            "systemd allows a space before the unit"
        );
        assert_eq!(parse_sec("1 min 30 s"), Some(Duration::from_secs(90)));
        assert_eq!(parse_sec("5000000000ns"), Some(Duration::from_secs(5)));
        assert_eq!(parse_sec("0"), None, "sd-bus treats 0 as unset");
        assert_eq!(parse_sec("0.0004ms"), None, "rounds to nothing, so unset");
        assert_eq!(parse_sec("infinity"), None, "no clock cannot shorten ours");
        assert_eq!(parse_sec(""), None);
        assert_eq!(parse_sec("abc"), None);
        assert_eq!(parse_sec("-5"), None, "systemd rejects a sign");
        assert_eq!(parse_sec("5S"), None, "units are case-sensitive");
        assert_eq!(
            parse_sec("5 apples"),
            None,
            "an unknown unit is not a guess"
        );
        assert_eq!(parse_sec("5s5"), None, "a number needs a unit after it");
    }

    #[test]
    fn the_first_entry_in_the_block_wins_and_others_are_ignored() {
        let block = b"HOME=/home/x\0SYSTEMD_BUS_TIMEOUT=7\0SYSTEMD_BUS_TIMEOUT=9\0";
        assert_eq!(bus_timeout_in(block), Some(Duration::from_secs(7)));
        assert_eq!(bus_timeout_in(b"HOME=/home/x\0PATH=/bin\0"), None);
        assert_eq!(
            bus_timeout_in(b"SYSTEMD_BUS_TIMEOUT_X=3\0"),
            None,
            "a longer name is a different variable"
        );
        assert_eq!(bus_timeout_in(b""), None);
    }

    /// A child of ours with the variable set, read the way a real subject is.
    /// Killed on drop, so a failed assertion does not leave it around.
    struct Sleeper(std::process::Child);

    impl Sleeper {
        fn with(timeout: Option<&str>) -> Self {
            let mut cmd = std::process::Command::new("sleep");
            cmd.arg("30").env_remove("SYSTEMD_BUS_TIMEOUT");
            if let Some(t) = timeout {
                cmd.env("SYSTEMD_BUS_TIMEOUT", t);
            }
            Sleeper(cmd.spawn().expect("sleep is available"))
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }
    }

    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_callers_own_clock_shortens_the_countdown_but_never_lengthens_it() {
        let short = Sleeper::with(Some("5"));
        let long = Sleeper::with(Some("120"));
        let none = Sleeper::with(None);

        assert_eq!(caller_timeout(short.pid()), Duration::from_secs(5));
        assert_eq!(
            caller_timeout(long.pid()),
            CALLER_TIMEOUT,
            "PID 1's clock is still 25 s, so more is not on offer"
        );
        assert_eq!(caller_timeout(none.pid()), CALLER_TIMEOUT);
        assert_eq!(caller_timeout(0), CALLER_TIMEOUT, "no subject, no reading");
    }
}
