//! The authentication window.
//!
//! One window per authentication request, not per attempt. PAM asks through
//! the helper as many times as it likes -- a wrong password, an extra prompt,
//! a message to show -- and the window stays put while the text on it changes.
//!
//! Fingerprint and password are separate *phases* of that one window:
//! different clocks, different layout, and nothing counted in one is shown in
//! the other. winit allows exactly one event loop per process
//! (`EventLoopError::RecreationAttempt`), so they cannot be two OS windows.
//! The first Prompt ends the fingerprint phase for good; PAM may try the
//! sensor again on a wrong-password retry, but this process never goes back.
//!
//! Our own labels stay ASCII on purpose. The text we did not write -- the
//! command line, polkit's message, PAM's prompts -- can be in any script, so
//! the font chain grows to meet it; see `font`.

use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::font;
use crate::secret::Secret;
use crate::theme;

/// Wayland app-id. The Hyprland rule installed by `--init` matches on exactly
/// this string, so the two must stay in step.
pub const APP_ID: &str = "sudo-askpass";

const WINDOW_HEIGHT: f32 = 200.0;
// The fixed 18pt command row is 4pt taller than the previous text-only label.
const HEADLINE_EXTRA_HEIGHT: f32 = 4.0;
const PROMPT_EXTRA_HEIGHT: f32 = 28.0;
const DETAILS_EXTRA_HEIGHT: f32 = 200.0; // Scroll area, separator and authentication spacing.

/// Fingerprint wait has no field. Shorter than the password layout, but tall
/// enough for the glyph and the sensor hint.
const FINGERPRINT_HEIGHT: f32 = 168.0;

/// The window is as wide as the lines it has to show, between these.
///
/// The command line is why. `run0 pacman -Syu` fits in 400 with room to spare,
/// but a systemd unit path, a desktop app's argv, or `sudo` on a long
/// invocation does not. Long summaries have a separate full-details view.
/// 800 rather than "as wide as it takes": past that the eye stops reading a
/// line and starts scanning it, and a password box has no business filling a
/// screen.
const MIN_WIDTH: f32 = 400.0;
const MAX_WIDTH: f32 = 800.0;

/// The panel's inner margin, on every side.
const PANEL_MARGIN: f32 = 24.0;

/// What the window costs around its widest line: the panel's inner margin on
/// both sides, and a little slack so a line that just fits is not truncated by
/// a rounding difference between measuring and drawing.
const CHROME_WIDTH: f32 = PANEL_MARGIN * 2.0 + 8.0;

/// The lock glyph and the gap between it and the field.
const LOCK_WIDTH: f32 = 24.0;
const LOCK_GAP: f32 = 6.0;

/// The password row keeps the width it has in the narrowest window and is
/// centred in anything wider.
///
/// It could stretch with the window, and that is what a text field normally
/// does -- but the window only widens to fit a long *command*, and a password
/// box that grows with the command reads as though the command belongs in it.
/// The thing being typed is the same length whatever is being authorised.
const FIELD_ROW_WIDTH: f32 = MIN_WIDTH - PANEL_MARGIN * 2.0;

/// Text sizes, shared between measuring the window and drawing it. Measuring
/// with one size and drawing with another is a bug that only shows up on the
/// long lines nobody tests with.
const HEADLINE_SIZE: f32 = 11.5;
const DETAIL_SIZE: f32 = 11.0;

/// Below this many seconds the countdown turns to the error colour, the same
/// way the attempts line does when its budget runs low.
const HURRY_AT_OR_BELOW: u64 = 5;

/// Seconds remaining, rounded up.
///
/// Up rather than down so the final second reads `1s` for its whole length
/// instead of sitting on `0s`; the number reaches zero only once there really
/// is nothing left. It is already a shade optimistic -- the caller started its
/// clock before polkitd reached us, measured at about a quarter second -- and
/// rounding down would hide a second that is still there.
fn ceil_secs(left: Duration) -> u64 {
    left.as_millis().div_ceil(1000) as u64
}

/// The number to draw, or `None` for "do not draw one".
///
/// Zero is where the estimate stops being one. The 25 seconds belongs to the
/// caller's bus library, not to us, and a caller that sets no timeout of its
/// own -- `pkcheck` waits indefinitely, measured -- is still very much waiting
/// when the count runs out. A red `0s` on a live request is a lie, and the
/// only requests that ever reach zero on screen are the ones it lies about:
/// a caller that really did time out has polkitd cancel it, which closes the
/// window in the same moment.
fn countdown(left: Duration) -> Option<u64> {
    let secs = ceil_secs(left);
    (secs > 0).then_some(secs)
}

/// Nerd Font padlock (nf-fa-lock) -- the same glyph the system polkit dialog
/// uses. The Omarchy monospace font carries it; without a Nerd Font egui draws
/// a box, so this assumes the target platform (Omarchy) it is built for.
const LOCK_GLYPH: &str = "\u{f023}";

/// Nerd Font `nf-md-fingerprint` (`U+F0237`). omarchy.polkit writes this as
/// the JS surrogate pair `\udb80\ude37`. `U+F0597` is `weather-rainy`.
const FINGERPRINT_GLYPH: &str = "\u{f0237}";

/// Short ASCII hint. pam_fprintd's own sentence is a paragraph; this is the
/// same kind of label as `for {user}` / `Wrong`.
const FINGERPRINT_HINT: &str = "Touch the sensor";

fn window_height(fingerprint: bool) -> f32 {
    if fingerprint {
        FINGERPRINT_HEIGHT
    } else {
        WINDOW_HEIGHT
    }
}

/// Fingerprint and password do not share counters, clocks, or messages.
enum Phase {
    Locked {
        reason: String,
        close_at: Instant,
    },
    Fingerprint {
        /// The last displayed sensor error, as before the animation change.
        /// Informational PAM messages never replace it or restart its pulse.
        notice: Option<String>,
        feedback_at: Option<Instant>,
    },
    Password {
        /// Our own 30s backstop, fresh with every prompt. `None` only while
        /// nothing has been asked yet, which is the fingerprint case.
        backstop: Option<Instant>,
        /// The field accepts input only while PAM is waiting for this answer.
        prompt_id: Option<u64>,
        focus_set: bool,
        notice: Option<(String, bool)>,
        prompt: String,
        echo: bool,
        /// After a wrong password the retry starts a fresh helper, and on a
        /// fingerprint stack that helper is back at the sensor first. Its
        /// `Failed to match` / `swipe too short` would overwrite `Wrong
        /// password` under a field that is waiting for a password. So PAM's
        /// words are muted from the `Wrong` until the next prompt; our own
        /// errors (helper gone, locked) are never muted.
        pam_muted: bool,
    },
}

fn show_prompt_text(text: &str, echo: bool) -> bool {
    !text.is_empty() && (echo || text != "Password:")
}

/// Give up a little after the caller does.
///
/// polkit callers stop waiting at 25 seconds (sd-bus method timeout) and
/// polkitd then cancels the request, which closes this window on its own. This
/// is only a backstop for a cancel that never arrives.
const TIMEOUT: Duration = Duration::from_secs(30);

/// A single neutral pulse per received response, never a sensor-progress loop.
const FINGERPRINT_FEEDBACK_DURATION: Duration = Duration::from_millis(400);

fn fingerprint_feedback_strength(started: Option<Instant>, now: Instant) -> f32 {
    let Some(started) = started else {
        return 0.0;
    };
    let progress = now.saturating_duration_since(started).as_secs_f32()
        / FINGERPRINT_FEEDBACK_DURATION.as_secs_f32();
    (1.0 - progress).clamp(0.0, 1.0).powi(2)
}

/// What the helper thread tells the window.
pub enum ToUi {
    /// Wait for the previous helper without offering fingerprint/password input.
    CleanupWait(bool),
    Prompt {
        id: u64,
        text: String,
        echo: bool,
    },
    Info(String),
    /// One of ours: the helper is unreachable, the answer was wrong, the
    /// account is locked. Always shown.
    Error(String),
    /// A `PAM_ERROR_MSG`: a module's own words. Shown in the fingerprint
    /// phase in the hint's place; in the password phase unless muted.
    PamError(String),
    Attempts(Option<(String, bool)>),
    /// Authentication has stopped. Show a notice without any input for five
    /// seconds (or until Esc / caller cancellation), even after Done arrives.
    Locked(String),
    /// The conversation is over; close.
    Done,
}

/// What the window tells the helper thread.
pub enum FromUi {
    Answer { prompt_id: u64, secret: Secret },
    Cancel,
}

pub(crate) fn receive_answer(from_ui: &Receiver<FromUi>, id: u64) -> Option<Secret> {
    loop {
        match from_ui.recv().ok()? {
            FromUi::Answer { prompt_id, secret } if prompt_id == id => return Some(secret),
            FromUi::Answer { mut secret, .. } => secret.wipe(),
            FromUi::Cancel => return None,
        }
    }
}

/// What the request is about, shown above the field.
pub struct Subject {
    /// Collected process command line; reference information, not verified execution.
    pub command: Option<crate::invocation::CommandInfo>,
    /// Full action identifier, available only for polkit requests.
    pub action: Option<String>,
    /// polkit's own wording, the last thing tried when nothing better exists.
    pub message: String,
    /// What the request will do, from `invocation::purpose`: the second line
    /// under the command, and the headline when there is no command.
    pub purpose: Option<String>,
    /// Whose password is being asked. The helper's prompt never says.
    pub user: Option<String>,
    /// The standing budget line and whether it is low enough to alarm, from
    /// `attempts::Budget::status`. Read once for the window and re-read after
    /// every wrong answer (`ToUi::Attempts`), since the shared faillock tally
    /// is what moved.
    pub attempts: Option<(String, bool)>,
    /// When the caller stops waiting, on the paths where one does.
    ///
    /// `None` on the sudo path: sudo waits for askpass however long it takes,
    /// so a countdown there would be inventing a deadline. On the polkit path
    /// the caller really does leave, and the window is the only place that can
    /// say so before it happens.
    pub deadline: Option<Instant>,
    /// The polkit PAM stack will try a fingerprint before asking for a
    /// password, and the lid is open. The field stays hidden until `Prompt`.
    pub fingerprint_wait: bool,
}

impl Subject {
    /// The first line: the command if we have one, else what polkit says the
    /// request will do, else its raw wording.
    fn headline(&self) -> String {
        self.command
            .as_ref()
            .map(|c| c.summary())
            .or_else(|| self.purpose.clone())
            .unwrap_or_else(|| crate::invocation::metadata(&self.message))
    }

    /// The second line, which exists only when the first one is a command and
    /// polkit's sentence adds something to it.
    fn detail(&self) -> Option<&str> {
        self.command.is_some().then(|| self.purpose.as_deref())?
    }
}

/// Wide enough for the lines it must show, within bounds.
fn fitted_width(chain: &font::Chain, subject: &Subject) -> f32 {
    let headline = subject.headline();
    let mut lines = vec![(headline.as_str(), egui::FontId::monospace(HEADLINE_SIZE))];
    if let Some(detail) = subject.detail() {
        lines.push((detail, egui::FontId::proportional(DETAIL_SIZE)));
    }
    let text = chain.measure(&lines);
    let width = clamp_width(text);
    if std::env::var_os("SUDO_POP_DEBUG").is_some_and(|v| !v.is_empty()) {
        eprintln!("sudo-pop: text {text:.0}pt -> window {width:.0}pt");
    }
    width
}

/// Text width to window width.
fn clamp_width(text: f32) -> f32 {
    (text + CHROME_WIDTH).clamp(MIN_WIDTH, MAX_WIDTH)
}

/// Show the window and pump it until the conversation ends.
pub fn run(subject: Subject, to_ui: Receiver<ToUi>, from_ui: Sender<FromUi>) -> Result<(), String> {
    // Built before the window rather than inside it: the size depends on how
    // wide these lines come out, and that cannot be measured without the fonts.
    let mut chain = font::Chain::new();
    // The command line and polkit's wording are the only text here we did not
    // write; either can be in any script.
    if let Some(command) = &subject.command {
        chain.cover(&command.full());
    }
    chain.cover(subject.action.as_deref().unwrap_or_default());
    chain.cover(subject.purpose.as_deref().unwrap_or_default());
    chain.cover(&subject.message);
    let width = fitted_width(&chain, &subject);
    let height = window_height(subject.fingerprint_wait) + HEADLINE_EXTRA_HEIGHT;

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id(APP_ID)
            .with_title(APP_ID)
            .with_inner_size([width, height])
            .with_min_inner_size([width, height])
            .with_max_inner_size([width, height])
            .with_decorations(false)
            .with_resizable(false),
        ..Default::default()
    };

    eframe::run_native(
        APP_ID,
        options,
        Box::new(move |cc| {
            chain.install(&cc.egui_ctx);
            if let Some(theme) = theme::load() {
                cc.egui_ctx.set_theme(if theme.dark {
                    egui::Theme::Dark
                } else {
                    egui::Theme::Light
                });
                cc.egui_ctx.set_visuals(theme.visuals());
            }
            Ok(Box::new(Window::new(subject, chain, to_ui, from_ui, width)))
        }),
    )
    .map_err(|e| format!("cannot open the password window: {e}"))
}

struct Window {
    subject: Subject,
    chain: font::Chain,
    to_ui: Receiver<ToUi>,
    from_ui: Sender<FromUi>,
    password: Secret,
    secure_input: crate::secure_input::SecureInput,
    width: f32,
    phase: Phase,
    came_from_fingerprint: bool,
    cleanup_wait: bool,
    details_open: bool,
    requested_height: f32,
}

impl Window {
    fn new(
        subject: Subject,
        chain: font::Chain,
        to_ui: Receiver<ToUi>,
        from_ui: Sender<FromUi>,
        width: f32,
    ) -> Self {
        let came_from_fingerprint = subject.fingerprint_wait;
        let phase = if subject.fingerprint_wait {
            Phase::Fingerprint {
                notice: None,
                feedback_at: None,
            }
        } else {
            // Start the timeout immediately. The field stays disabled until
            // the helper asks a question.
            Phase::Password {
                backstop: Some(Instant::now() + TIMEOUT),
                prompt_id: None,
                focus_set: false,
                notice: None,
                prompt: "Password:".into(),
                echo: false,
                pam_muted: false,
            }
        };
        Self {
            subject,
            chain,
            to_ui,
            from_ui,
            password: Secret::new(),
            secure_input: Default::default(),
            width,
            phase,
            came_from_fingerprint,
            cleanup_wait: false,
            details_open: false,
            requested_height: window_height(came_from_fingerprint) + HEADLINE_EXTRA_HEIGHT,
        }
    }

    fn enter_password(&mut self, ctx: &egui::Context, id: u64, text: String, echo: bool) {
        self.phase = Phase::Password {
            backstop: Some(Instant::now() + TIMEOUT),
            prompt_id: Some(id),
            focus_set: false,
            notice: None,
            prompt: text,
            echo,
            pam_muted: false,
        };
        if self.came_from_fingerprint {
            self.resize(ctx, self.desired_height());
        }
    }

    /// Take everything the helper thread has queued. Returns false when the
    /// conversation is over and the window should close.
    fn drain(&mut self, ctx: &egui::Context) -> bool {
        loop {
            match self.to_ui.try_recv() {
                Ok(ToUi::CleanupWait(waiting)) => {
                    self.cleanup_wait = waiting;
                    if waiting {
                        if let Phase::Password { prompt_id, .. } = &mut self.phase {
                            *prompt_id = None;
                        }
                        self.password.wipe();
                        self.secure_input.clear();
                    }
                }
                Ok(ToUi::Prompt { id, text, echo }) => {
                    self.password.wipe();
                    self.secure_input.clear();
                    let text = crate::invocation::metadata(text.trim());
                    self.cover(ctx, &text);
                    match &mut self.phase {
                        Phase::Fingerprint { .. } => self.enter_password(ctx, id, text, echo),
                        Phase::Locked { .. } => {}
                        // The notice stays: a re-prompt follows `Wrong
                        // password` within milliseconds, and clearing it here
                        // would wipe the line before a frame draws it. It
                        // goes when the next answer is submitted.
                        Phase::Password {
                            prompt_id,
                            focus_set,
                            prompt,
                            echo: echo_slot,
                            backstop,
                            pam_muted,
                            ..
                        } => {
                            *prompt = text;
                            *echo_slot = echo;
                            *prompt_id = Some(id);
                            *focus_set = false;
                            // A new question deserves a fresh deadline, and
                            // PAM is past the sensor: its words count again.
                            *backstop = Some(Instant::now() + TIMEOUT);
                            *pam_muted = false;
                        }
                    }
                }
                Ok(ToUi::Info(text)) => {
                    self.cover(ctx, &text);
                    if !self.came_from_fingerprint
                        && let Phase::Password { notice, .. } = &mut self.phase
                    {
                        *notice = Some((text, false));
                    }
                }
                Ok(ToUi::PamError(text)) => {
                    match &mut self.phase {
                        Phase::Fingerprint {
                            notice,
                            feedback_at,
                        } => {
                            Self::cover_with(&mut self.chain, ctx, &text);
                            *notice = Some(text);
                            *feedback_at = Some(Instant::now());
                        }
                        Phase::Password {
                            notice, pam_muted, ..
                        } => {
                            // A module's complaint never frees the field: it
                            // can arrive while an answer is still on its way
                            // to a helper that is busy at the sensor.
                            if !*pam_muted {
                                Self::cover_with(&mut self.chain, ctx, &text);
                                *notice = Some((text, true));
                            }
                        }
                        Phase::Locked { .. } => {}
                    }
                }
                Ok(ToUi::Error(text)) => {
                    self.cover(ctx, &text);
                    let wrong = text == crate::attempts::WRONG_PASSWORD;
                    let from_fingerprint = self.came_from_fingerprint;
                    match &mut self.phase {
                        Phase::Fingerprint {
                            notice,
                            feedback_at,
                        } => {
                            *notice = Some(text);
                            *feedback_at = Some(Instant::now());
                        }
                        Phase::Locked { .. } => {}
                        Phase::Password {
                            notice, pam_muted, ..
                        } => {
                            // Every error of ours is shown: a helper that went
                            // away, a locked account, a rejected password.
                            // Mute fingerprint retry messages until PAM asks
                            // its next question.
                            *notice = Some((text, true));
                            if wrong {
                                *pam_muted = from_fingerprint;
                            }
                        }
                    }
                    if wrong {
                        self.password.wipe();
                        self.secure_input.clear();
                    }
                }
                Ok(ToUi::Attempts(attempts)) => {
                    self.subject.attempts = attempts;
                }
                Ok(ToUi::Locked(reason)) => {
                    self.cover(ctx, &reason);
                    self.password.wipe();
                    self.subject.attempts = None;
                    self.cleanup_wait = false;
                    self.phase = Phase::Locked {
                        reason,
                        close_at: Instant::now() + Duration::from_secs(5),
                    };
                }
                Ok(ToUi::Done) | Err(TryRecvError::Disconnected) => {
                    return matches!(self.phase, Phase::Locked { .. }) && !self.backstop_hit();
                }
                Err(TryRecvError::Empty) => return true,
            }
        }
    }

    /// PAM speaks after the window is up, so text can arrive in a script the
    /// chain has no face for. A new chain takes effect on the next frame.
    fn cover(&mut self, ctx: &egui::Context, text: &str) {
        Self::cover_with(&mut self.chain, ctx, text);
    }

    fn cover_with(chain: &mut font::Chain, ctx: &egui::Context, text: &str) {
        if chain.cover(text) {
            chain.install(ctx);
            ctx.request_repaint();
        }
    }

    /// Whole seconds until the caller gives up, or `None` where nothing is
    /// counting. Rounded up so the last second reads `1s` rather than `0s`
    /// for its whole length.
    ///
    /// This is the caller's clock, not ours, so it runs through both phases:
    /// the seconds a fingerprint wait uses up are seconds the password no
    /// longer has, and the window is the only place that can say so.
    fn seconds_left(&self) -> Option<u64> {
        let deadline = self.subject.deadline?;
        countdown(deadline.saturating_duration_since(Instant::now()))
    }

    fn submit(&mut self) {
        if !self.cleanup_wait
            && let Phase::Password {
                prompt_id, notice, ..
            } = &mut self.phase
            && let Some(id) = prompt_id.take()
        {
            let secret = std::mem::take(&mut self.password);
            let _ = self.from_ui.send(FromUi::Answer {
                prompt_id: id,
                secret,
            });
            *notice = None;
        }
    }

    fn cancel(&mut self, ctx: &egui::Context) {
        self.secure_input.clear();
        self.password.wipe();
        let _ = self.from_ui.send(FromUi::Cancel);
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn backstop_hit(&self) -> bool {
        if self.cleanup_wait && self.subject.deadline.is_some_and(|t| Instant::now() >= t) {
            return true;
        }
        match self.phase {
            Phase::Locked { close_at, .. } => Instant::now() >= close_at,
            Phase::Password {
                backstop: Some(t), ..
            } => Instant::now() >= t,
            _ => false,
        }
    }

    /// Supporting descriptions sit between active guidance and muted labels.
    /// Share the same tone in the collapsed and expanded request views.
    fn description_color(visuals: &egui::Visuals) -> egui::Color32 {
        visuals.text_color().gamma_multiply(0.8)
    }

    /// The sensor wait: a glyph and a short hint, or PAM's last complaint in
    /// the hint's place. No field, no count -- pam_fprintd keeps its own tally
    /// and does not publish it, and the faillock line does not apply here.
    fn draw_fingerprint_phase(&self, ui: &mut egui::Ui) {
        let Phase::Fingerprint {
            notice,
            feedback_at,
        } = &self.phase
        else {
            return;
        };
        let strength = fingerprint_feedback_strength(*feedback_at, Instant::now());
        let color = if notice.is_some() {
            ui.visuals().error_fg_color
        } else {
            ui.visuals().hyperlink_color
        };
        let icon = ui.add(egui::Label::new(
            egui::RichText::new(FINGERPRINT_GLYPH)
                .size(28.0)
                .family(egui::FontFamily::Monospace)
                .color(color.gamma_multiply(1.0 + 0.35 * strength)),
        ));
        if strength > 0.0 {
            // Painting outside the glyph's rectangle never changes layout.
            let radius = icon.rect.height() * 0.5 + 2.0 + 4.0 * (1.0 - strength);
            ui.painter().circle_stroke(
                icon.rect.center(),
                radius,
                egui::Stroke::new(1.25, color.gamma_multiply(0.65 * strength)),
            );
            ui.ctx().request_repaint_after(Duration::from_millis(16));
        }
        ui.add_space(6.0);
        match notice {
            Some(text) => {
                ui.label(
                    egui::RichText::new(text)
                        .size(11.0)
                        .color(color.gamma_multiply(1.0 + 0.12 * strength)),
                );
            }
            None => {
                ui.label(egui::RichText::new(FINGERPRINT_HINT).size(11.0));
            }
        }
    }

    /// Returns true when the user submitted a non-empty password.
    fn draw_password_phase(&mut self, ui: &mut egui::Ui) -> bool {
        let (waiting, echo, prompt, notice) = match &self.phase {
            Phase::Password {
                prompt_id,
                echo,
                prompt,
                notice,
                ..
            } => (prompt_id.is_none(), *echo, prompt.clone(), notice.clone()),
            Phase::Fingerprint { .. } | Phase::Locked { .. } => return false,
        };

        if show_prompt_text(&prompt, echo) {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(&prompt)
                        .size(11.5)
                        .color(ui.visuals().text_color()),
                )
                .truncate(),
            )
            .on_hover_text(&prompt);
            ui.add_space(8.0);
        }

        let entered = ui
            .horizontal(|ui| {
                let slack = ui.available_width() - FIELD_ROW_WIDTH;
                ui.add_space((slack / 2.0).max(0.0));
                let field_h = ui.text_style_height(&egui::TextStyle::Monospace) + 16.0;
                ui.add_sized(
                    [LOCK_WIDTH, field_h],
                    egui::Label::new(
                        egui::RichText::new(LOCK_GLYPH)
                            .size(18.0)
                            .family(egui::FontFamily::Monospace)
                            .color(ui.visuals().hyperlink_color),
                    ),
                );
                ui.add_space(LOCK_GAP);
                let mut buffer = self.secure_input.buffer(&mut self.password, echo);
                let field = ui.add_enabled(
                    !waiting,
                    egui::TextEdit::singleline(&mut buffer)
                        .id(egui::Id::new(crate::secure_input::FIELD_ID))
                        .password(!echo)
                        .char_limit(crate::secret::MAX_CHARS)
                        .font(egui::TextStyle::Monospace)
                        .margin(egui::Margin::symmetric(10, 8))
                        .desired_width(FIELD_ROW_WIDTH - LOCK_WIDTH - LOCK_GAP),
                );
                drop(buffer);
                if let Phase::Password { focus_set, .. } = &mut self.phase
                    && !waiting
                    && !*focus_set
                {
                    field.request_focus();
                    *focus_set = true;
                }
                let entered = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if entered && !waiting && self.password.is_empty() {
                    field.request_focus();
                }
                entered
            })
            .inner;

        ui.add_space(14.0);
        let transient = match (&notice, waiting) {
            (Some((text, error)), _) => Some((text.as_str(), *error)),
            (None, true) => Some(("Checking...", false)),
            (None, false) => None,
        };
        match transient {
            Some((text, true)) => {
                ui.label(
                    egui::RichText::new(text)
                        .size(11.0)
                        .color(ui.visuals().error_fg_color),
                );
            }
            Some((text, false)) => {
                ui.label(egui::RichText::new(text).size(11.0));
            }
            None => {
                ui.label(egui::RichText::new(" ").size(11.0));
            }
        }

        // The standing line: how much of the shared faillock budget is left,
        // true for as long as the window is open and re-read after every
        // wrong answer. It is never taken away to make room for a notice.
        if let Some((text, low)) = &self.subject.attempts {
            ui.add_space(2.0);
            let text = egui::RichText::new(text).size(11.0);
            ui.label(if *low {
                text.color(ui.visuals().error_fg_color)
            } else {
                text.weak()
            });
        }

        entered && !waiting && !self.password.is_empty()
    }

    fn draw_body(&mut self, ui: &mut egui::Ui) -> egui::Rect {
        egui::Frame::central_panel(ui.style())
            .inner_margin(PANEL_MARGIN as i8)
            .show(ui, |ui| {
                ui.vertical_centered_justified(|ui| {
                    self.draw_headline(ui);

                    if self.details_open {
                        self.draw_request_details(ui);
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(6.0);
                    } else if let Some(detail) = self.subject.detail() {
                        ui.add_space(3.0);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(detail)
                                    .size(DETAIL_SIZE)
                                    .color(Self::description_color(ui.visuals())),
                            )
                            .truncate(),
                        );
                    }

                    // Whose password this is. The helper's prompt is a bare
                    // "Password:" and never says, so the window does.
                    if let Some(user) = &self.subject.user {
                        ui.add_space(3.0);
                        ui.label(
                            egui::RichText::new(format!("for {user}"))
                                .size(11.0)
                                .color(ui.visuals().text_color()),
                        );
                    }
                    let fingerprint = matches!(self.phase, Phase::Fingerprint { .. });
                    ui.add_space(if fingerprint { 10.0 } else { 18.0 });
                    if self.cleanup_wait {
                        ui.spinner();
                        ui.label(
                            egui::RichText::new("Finishing previous authentication…").size(11.0),
                        );
                        ui.label(egui::RichText::new("Press Esc to cancel").size(11.0).weak());
                    } else if fingerprint {
                        self.draw_fingerprint_phase(ui);
                    } else if let Phase::Locked { reason, .. } = &self.phase {
                        ui.label(
                            egui::RichText::new(reason)
                                .size(11.0)
                                .color(ui.visuals().error_fg_color),
                        );
                        ui.add_space(8.0);
                        ui.label(egui::RichText::new("Press Esc to close").size(11.0).weak());
                    } else if self.draw_password_phase(ui) {
                        self.submit();
                    }
                });
            })
            .response
            .rect
    }

    fn desired_height(&self) -> f32 {
        let prompt_height = match &self.phase {
            Phase::Password { prompt, echo, .. } if show_prompt_text(prompt, *echo) => {
                PROMPT_EXTRA_HEIGHT
            }
            _ => 0.0,
        };
        window_height(matches!(self.phase, Phase::Fingerprint { .. }))
            + HEADLINE_EXTRA_HEIGHT
            + prompt_height
            + if self.details_open {
                DETAILS_EXTRA_HEIGHT
            } else {
                0.0
            }
    }

    fn sync_size(&mut self, ctx: &egui::Context) {
        // Request only logical state changes. Compositor rounding/animations must
        // not cause a stream of slightly different configure requests on hover.
        self.resize(ctx, self.desired_height());
    }

    fn draw_headline(&mut self, ui: &mut egui::Ui) -> egui::Response {
        const ICON_SPACE: f32 = 20.0;
        let headline = if self.details_open {
            "Request command".to_owned()
        } else {
            self.subject.headline()
        };
        let font = if self.details_open {
            egui::FontId::proportional(10.0)
        } else {
            egui::FontId::monospace(HEADLINE_SIZE)
        };
        let base_color = if self.details_open {
            ui.visuals().weak_text_color()
        } else {
            ui.visuals().strong_text_color()
        };
        let natural = ui
            .painter()
            .layout_no_wrap(headline.clone(), font.clone(), base_color);
        let width = ui.available_width();
        let shortened = self
            .subject
            .command
            .as_ref()
            .is_some_and(|command| command.truncated || command.full() != headline);
        let show_icon = self.details_open || shortened || natural.size().x > width;
        // A single fixed row, with no button padding, hover expansion or tooltip.
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(width, 18.0), egui::Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Request details")
        });
        let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
        let color = base_color;
        let icon_color = if response.hovered() || response.has_focus() {
            ui.visuals().strong_text_color()
        } else {
            ui.visuals().hyperlink_color
        };
        let text_width = (rect.width() - if show_icon { ICON_SPACE } else { 0.0 }).max(0.0);
        let mut job = egui::text::LayoutJob::simple(headline, font, color, text_width);
        job.wrap.max_rows = 1;
        job.wrap.break_anywhere = true;
        let galley = ui.painter().layout_job(job);
        let position = egui::pos2(
            rect.left()
                + if self.details_open {
                    0.0
                } else {
                    (text_width - galley.size().x).max(0.0) * 0.5
                },
            rect.center().y - galley.size().y * 0.5,
        );
        let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
        painter.galley(position, galley, color);
        if show_icon {
            // Vector magnifier: no font-dependent glyph metrics or hover geometry.
            let center = egui::pos2(rect.right() - 11.0, rect.center().y - 1.0);
            let stroke = egui::Stroke::new(1.2, icon_color);
            if self.details_open {
                // A fixed-position collapse chevron, outside the scroll area.
                painter.line_segment(
                    [
                        center + egui::vec2(-3.5, 2.0),
                        center + egui::vec2(0.0, -1.5),
                    ],
                    stroke,
                );
                painter.line_segment(
                    [
                        center + egui::vec2(0.0, -1.5),
                        center + egui::vec2(3.5, 2.0),
                    ],
                    stroke,
                );
            } else {
                painter.circle_stroke(center, 3.5, stroke);
                painter.line_segment(
                    [center + egui::vec2(2.5, 2.5), center + egui::vec2(6.0, 6.0)],
                    stroke,
                );
            }
        }
        if response.clicked() {
            self.details_open = !self.details_open;
            self.resize(ui.ctx(), self.desired_height());
        }
        response
    }

    fn draw_request_details(&self, ui: &mut egui::Ui) {
        if !self.details_open {
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt("request-details")
            .max_height(180.0)
            .min_scrolled_height(180.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                    let strong = ui.visuals().strong_text_color();
                    let description = Self::description_color(ui.visuals());
                    let muted = ui.visuals().weak_text_color();
                    if let Some(command) = &self.subject.command {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(command.full())
                                    .monospace()
                                    .size(13.0)
                                    .color(strong),
                            )
                            .wrap(),
                        );
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(
                                    "Process command line; execution is not verified.",
                                )
                                .size(10.0)
                                .color(muted),
                            )
                            .wrap(),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new("Command line unavailable")
                                .size(13.0)
                                .color(strong),
                        );
                    }
                    if let Some(action) = &self.subject.action {
                        ui.add_space(12.0);
                        ui.label(
                            egui::RichText::new("Permission request")
                                .size(10.0)
                                .color(muted),
                        );
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(crate::invocation::metadata(
                                    &self.subject.message,
                                ))
                                .size(12.0)
                                .color(description),
                            )
                            .wrap(),
                        );
                        ui.add_space(8.0);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(crate::invocation::metadata(action))
                                    .monospace()
                                    .size(10.0)
                                    .color(muted),
                            )
                            .wrap(),
                        );
                    }
                });
            });
    }

    fn resize(&mut self, ctx: &egui::Context, height: f32) {
        if (self.requested_height - height).abs() < 0.5 {
            return;
        }
        self.requested_height = height;
        let size = egui::vec2(self.width, height);
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(size));
        ctx.send_viewport_cmd(egui::ViewportCommand::MaxInnerSize(size));
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
    }
}

impl eframe::App for Window {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let field_focused =
            ctx.memory(|m| m.has_focus(egui::Id::new(crate::secure_input::FIELD_ID)));
        let accept = !self.cleanup_wait
            && raw.focused
            && matches!(self.phase,
            Phase::Password { prompt_id: Some(_), focus_set, .. } if field_focused || !focus_set);
        self.secure_input.protect(raw, accept);
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        if !self.drain(&ctx) {
            self.secure_input.clear();
            self.password.wipe();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        self.sync_size(&ctx);
        // Nothing wakes this loop when the helper speaks, so look often.
        ctx.request_repaint_after(Duration::from_millis(50));

        // SIGTERM from the agent (polkitd cancelled) takes the same road as
        // Esc, so the helper thread drops its channel before this process
        // ends -- see `prompt::TERMINATED`.
        if self.backstop_hit()
            || crate::prompt::terminated()
            || ctx.input(|i| i.key_pressed(egui::Key::Escape) || i.viewport().close_requested())
        {
            self.cancel(&ctx);
            return;
        }

        // The countdown goes in the top-right margin band, put rather than
        // laid out: it must not move the composition below it, and a centred
        // headline must not be able to collide with it.
        let panel = ui.max_rect();

        self.draw_body(ui);

        self.secure_input.clear();

        if let Some(left) = self.seconds_left() {
            let text = egui::RichText::new(format!("{left}s")).size(11.0);
            let text = if left <= HURRY_AT_OR_BELOW {
                text.color(ui.visuals().error_fg_color)
            } else {
                text.weak()
            };
            let badge = egui::Rect::from_min_max(
                egui::pos2(panel.right() - 56.0, panel.top() + 6.0),
                egui::pos2(panel.right() - 8.0, panel.top() + 22.0),
            );
            ui.put(badge, egui::Label::new(text).halign(egui::Align::RIGHT));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_wait_hides_input_preserves_phase_and_blocks_submission() {
        let (tx, to_ui) = std::sync::mpsc::channel();
        let (from_ui, rx) = std::sync::mpsc::channel();
        let subject = Subject {
            command: None,
            action: None,
            message: "test".into(),
            purpose: None,
            user: None,
            attempts: None,
            deadline: None,
            fingerprint_wait: false,
        };
        let mut window = Window::new(subject, font::Chain::new(), to_ui, from_ui, MIN_WIDTH);
        let ctx = egui::Context::default();
        window.enter_password(&ctx, 1, "Password:".into(), false);
        window
            .password
            .buffer_mut()
            .push_str("discard while waiting");
        tx.send(ToUi::CleanupWait(true)).unwrap();
        assert!(window.drain(&ctx));
        assert!(window.cleanup_wait);
        assert!(window.password.is_empty());
        assert!(matches!(window.phase, Phase::Password { .. }));
        window.submit();
        assert!(
            rx.try_recv().is_err(),
            "waiting cannot submit even an empty password"
        );
        tx.send(ToUi::CleanupWait(false)).unwrap();
        assert!(window.drain(&ctx));
        window.submit();
        assert!(
            rx.try_recv().is_err(),
            "cleanup completion cannot reopen the old prompt"
        );
        tx.send(ToUi::Prompt {
            id: 2,
            text: "Password:".into(),
            echo: false,
        })
        .unwrap();
        assert!(window.drain(&ctx));
        assert!(!window.cleanup_wait);
        window.password.buffer_mut().push_str("now allowed");
        window.submit();
        assert!(matches!(
            rx.try_recv(),
            Ok(FromUi::Answer { prompt_id: 2, .. })
        ));
    }

    #[test]
    fn cleanup_wait_obeys_the_existing_request_deadline() {
        let (tx, to_ui) = std::sync::mpsc::channel();
        let (from_ui, _rx) = std::sync::mpsc::channel();
        let subject = Subject {
            command: None,
            action: None,
            message: "test".into(),
            purpose: None,
            user: None,
            attempts: None,
            deadline: Some(Instant::now()),
            fingerprint_wait: true,
        };
        let mut window = Window::new(subject, font::Chain::new(), to_ui, from_ui, MIN_WIDTH);
        tx.send(ToUi::CleanupWait(true)).unwrap();
        assert!(window.drain(&egui::Context::default()));
        assert!(window.backstop_hit());
    }

    #[test]
    fn identical_fingerprint_responses_restart_feedback_and_prompt_ends_it() {
        let (tx, to_ui) = std::sync::mpsc::channel();
        let (from_ui, _rx) = std::sync::mpsc::channel();
        let subject = Subject {
            command: None,
            action: None,
            message: "test".into(),
            purpose: None,
            user: None,
            attempts: None,
            deadline: None,
            fingerprint_wait: true,
        };
        let mut window = Window::new(subject, font::Chain::new(), to_ui, from_ui, MIN_WIDTH);
        let ctx = egui::Context::default();
        let Phase::Fingerprint { feedback_at, .. } = &window.phase else {
            panic!()
        };
        assert!(feedback_at.is_none(), "waiting alone must not animate");
        tx.send(ToUi::Info(
            "PAM instruction that was never displayed".into(),
        ))
        .unwrap();
        assert!(window.drain(&ctx));
        let Phase::Fingerprint {
            notice,
            feedback_at,
        } = &window.phase
        else {
            panic!()
        };
        assert!(
            notice.is_none(),
            "initial hint must remain Touch the sensor"
        );
        assert!(
            feedback_at.is_none(),
            "hidden info must not trigger feedback"
        );
        for event in [
            ToUi::PamError("same response".into()),
            ToUi::PamError("same response".into()),
        ] {
            let old = Instant::now() - FINGERPRINT_FEEDBACK_DURATION;
            if let Phase::Fingerprint { feedback_at, .. } = &mut window.phase {
                *feedback_at = Some(old);
            }
            tx.send(event).unwrap();
            assert!(window.drain(&ctx));
            let Phase::Fingerprint {
                notice,
                feedback_at,
            } = &window.phase
            else {
                panic!()
            };
            assert_eq!(notice.as_deref(), Some("same response"));
            let started = feedback_at.unwrap();
            assert!(started > old);
            assert_eq!(fingerprint_feedback_strength(*feedback_at, started), 1.0);
            assert_eq!(
                fingerprint_feedback_strength(
                    *feedback_at,
                    started + FINGERPRINT_FEEDBACK_DURATION
                ),
                0.0
            );
            tx.send(ToUi::Info("different instruction".into())).unwrap();
            assert!(window.drain(&ctx));
            let Phase::Fingerprint {
                notice,
                feedback_at,
            } = &window.phase
            else {
                panic!()
            };
            assert_eq!(
                *feedback_at,
                Some(started),
                "hidden info cannot restart feedback"
            );
            assert_eq!(
                notice.as_deref(),
                Some("same response"),
                "hidden info cannot replace an error"
            );
        }
        tx.send(ToUi::Prompt {
            id: 2,
            text: "Password:".into(),
            echo: false,
        })
        .unwrap();
        assert!(window.drain(&ctx));
        assert!(matches!(window.phase, Phase::Password { .. }));
    }

    #[test]
    fn fingerprint_pulse_does_not_change_layout_and_disappears_when_idle() {
        let (_tx, to_ui) = std::sync::mpsc::channel();
        let (from_ui, _rx) = std::sync::mpsc::channel();
        let subject = Subject {
            command: None,
            action: None,
            message: "test".into(),
            purpose: None,
            user: None,
            attempts: None,
            deadline: None,
            fingerprint_wait: true,
        };
        let mut window = Window::new(subject, font::Chain::new(), to_ui, from_ui, MIN_WIDTH);
        let ctx = egui::Context::default();
        let mut bounds = Vec::new();
        for active in [true, false] {
            window.phase = Phase::Fingerprint {
                notice: Some("same response".into()),
                feedback_at: Some(if active {
                    Instant::now()
                } else {
                    Instant::now() - FINGERPRINT_FEEDBACK_DURATION
                }),
            };
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::Frame::central_panel(ui.style())
                    .inner_margin(PANEL_MARGIN as i8)
                    .show(ui, |ui| {
                        ui.vertical_centered_justified(|ui| {
                            window.draw_fingerprint_phase(ui);
                            bounds.push(ui.min_rect());
                        });
                    });
            });
            output.textures_delta.clear();
            let has_ring = output
                .shapes
                .iter()
                .any(|s| matches!(s.shape, egui::epaint::Shape::Circle(_)));
            assert_eq!(has_ring, active);
            for shape in &output.shapes {
                if let egui::epaint::Shape::Circle(circle) = &shape.shape {
                    assert!(
                        circle.radius < 30.0,
                        "ring must follow glyph height, not the full row: {}",
                        circle.radius
                    );
                }
            }
        }
        assert_eq!(
            bounds.first(),
            bounds.last(),
            "feedback must not move the icon or text"
        );
    }

    /// Exercise the real input hook and field, without forcing focus each frame.
    fn input_frame(
        window: &mut Window,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
        focused: bool,
    ) {
        use eframe::App;
        let mut raw = egui::RawInput {
            events,
            focused,
            ..Default::default()
        };
        window.raw_input_hook(ctx, &mut raw);
        let mut output = ctx.run_ui(raw, |ui| {
            if window.drain(ctx) && window.draw_password_phase(ui) {
                window.submit();
            }
            window.secure_input.clear();
        });
        output.textures_delta.clear();
    }

    #[test]
    fn real_input_hook_preserves_submission_and_rejects_unfocused_or_waiting_input() {
        let (tx, to_ui) = std::sync::mpsc::channel();
        let (from_ui, rx) = std::sync::mpsc::channel();
        let subject = Subject {
            command: None,
            action: None,
            message: "test".into(),
            purpose: None,
            user: None,
            attempts: None,
            deadline: None,
            fingerprint_wait: false,
        };
        let mut window = Window::new(subject, font::Chain::new(), to_ui, from_ui, MIN_WIDTH);
        let ctx = egui::Context::default();
        let enter = || egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        input_frame(
            &mut window,
            &ctx,
            vec![egui::Event::Text("before any PAM prompt".into()), enter()],
            true,
        );
        assert!(window.password.is_empty());
        assert!(rx.try_recv().is_err());
        tx.send(ToUi::Prompt {
            id: 1,
            text: "Password:".into(),
            echo: false,
        })
        .unwrap();
        input_frame(&mut window, &ctx, vec![], true);
        input_frame(
            &mut window,
            &ctx,
            vec![
                egui::Event::WindowFocused(false),
                egui::Event::Text("discard".into()),
            ],
            false,
        );
        assert!(window.password.is_empty());
        input_frame(
            &mut window,
            &ctx,
            vec![egui::Event::WindowFocused(true)],
            true,
        );
        input_frame(
            &mut window,
            &ctx,
            vec![egui::Event::Paste("  한🔐  ".into()), enter()],
            true,
        );
        let FromUi::Answer {
            prompt_id,
            secret: answer,
        } = rx.try_recv().expect("Enter must submit")
        else {
            panic!()
        };
        assert_eq!(prompt_id, 1);
        assert_eq!(answer.as_bytes(), "  한🔐  ".as_bytes());
        assert!(window.password.is_empty());
        input_frame(
            &mut window,
            &ctx,
            vec![egui::Event::Text("while checking".into()), enter()],
            true,
        );
        assert!(rx.try_recv().is_err());
        assert!(window.password.is_empty());
        tx.send(ToUi::Error(crate::attempts::WRONG_PASSWORD.into()))
            .unwrap();
        input_frame(&mut window, &ctx, vec![], true);
        input_frame(
            &mut window,
            &ctx,
            vec![egui::Event::Text("before the retry prompt".into()), enter()],
            true,
        );
        assert!(rx.try_recv().is_err());
        assert!(window.password.is_empty());
        tx.send(ToUi::Prompt {
            id: 2,
            text: "Password:".into(),
            echo: false,
        })
        .unwrap();
        input_frame(&mut window, &ctx, vec![], true);
        input_frame(
            &mut window,
            &ctx,
            vec![egui::Event::Text("retry".into()), enter()],
            true,
        );
        let FromUi::Answer {
            prompt_id,
            secret: answer,
        } = rx.try_recv().expect("retry must submit")
        else {
            panic!()
        };
        assert_eq!(prompt_id, 2);
        assert_eq!(answer.as_bytes(), b"retry");
    }

    #[test]
    fn changing_prompts_discards_hidden_input_before_rendering() {
        use eframe::App;
        for echo in [false, true] {
            let (tx, to_ui) = std::sync::mpsc::channel();
            let (from_ui, _rx) = std::sync::mpsc::channel();
            let subject = Subject {
                command: None,
                action: None,
                message: "test".into(),
                purpose: None,
                user: None,
                attempts: None,
                deadline: None,
                fingerprint_wait: false,
            };
            let mut window = Window::new(subject, font::Chain::new(), to_ui, from_ui, MIN_WIDTH);
            window.password.buffer_mut().push_str("hidden password");
            let ctx = egui::Context::default();
            window.enter_password(&ctx, 1, "Password:".into(), false);
            let mut raw = egui::RawInput {
                events: vec![egui::Event::Text("pending password".into())],
                focused: true,
                ..Default::default()
            };
            window.raw_input_hook(&ctx, &mut raw);
            tx.send(ToUi::Prompt {
                id: 2,
                text: "Follow-up:".into(),
                echo,
            })
            .unwrap();
            assert!(window.drain(&ctx));
            assert!(window.password.is_empty());
            let egui::Event::Text(token) = &raw.events[0] else {
                panic!()
            };
            let mut buffer = window.secure_input.buffer(&mut window.password, echo);
            assert_eq!(
                egui::TextBuffer::insert_text(&mut buffer, token, egui::text::CharIndex(0)),
                0
            );
        }
    }

    #[test]
    fn a_lock_notice_survives_helper_completion_and_never_accepts_input() {
        for fingerprint_wait in [false, true] {
            let (tx, to_ui) = std::sync::mpsc::channel();
            let (from_ui, rx) = std::sync::mpsc::channel();
            let subject = Subject {
                command: None,
                action: None,
                message: "test".into(),
                purpose: None,
                user: None,
                attempts: None,
                deadline: None,
                fingerprint_wait,
            };
            let mut window = Window::new(subject, font::Chain::new(), to_ui, from_ui, MIN_WIDTH);
            window.password.buffer_mut().push_str("discard me");
            tx.send(ToUi::Locked("account locked, 60s to go".into()))
                .unwrap();
            tx.send(ToUi::Done).unwrap();
            drop(tx);
            let ctx = egui::Context::default();
            assert!(
                window.drain(&ctx),
                "Done must not erase the notice before a frame"
            );
            assert!(
                window.drain(&ctx),
                "disconnection must also preserve the notice"
            );
            assert!(window.password.is_empty());
            window.submit();
            assert!(rx.try_recv().is_err(), "a locked window cannot submit");
            let Phase::Locked { close_at, .. } = &mut window.phase else {
                panic!("expected lock notice")
            };
            *close_at = Instant::now() - Duration::from_secs(1);
            assert!(!window.drain(&ctx), "the notice eventually closes");
        }
    }

    #[test]
    fn request_details_retain_full_text_and_follow_authentication_layout() {
        let (_tx, to_ui) = std::sync::mpsc::channel();
        let (from_ui, _rx) = std::sync::mpsc::channel();
        let full = format!("{} IMPORTANT_TAIL", "x".repeat(500));
        let subject = Subject {
            command: Some(crate::invocation::CommandInfo {
                arguments: vec!["run0".into(), full.clone()],
                truncated: false,
            }),
            action: Some("org.freedesktop.systemd1.manage-units".into()),
            message: "Start a service".into(),
            purpose: Some("Start a service".into()),
            user: None,
            attempts: None,
            deadline: None,
            fingerprint_wait: true,
        };
        assert!(!subject.headline().contains("IMPORTANT_TAIL"));
        let mut window = Window::new(subject, font::Chain::new(), to_ui, from_ui, MIN_WIDTH);
        let ctx = egui::Context::default();
        let render = |window: &mut Window, events| {
            let mut button = egui::Rect::NOTHING;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(MIN_WIDTH, 500.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    button = window.draw_headline(ui).rect;
                    window.draw_request_details(ui);
                },
            );
            out.textures_delta.clear();
            (button, out)
        };
        let (button, _) = render(&mut window, vec![]);
        let position = button.center();
        render(
            &mut window,
            vec![
                egui::Event::PointerMoved(position),
                egui::Event::PointerButton {
                    pos: position,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
            ],
        );
        render(
            &mut window,
            vec![egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        );
        assert!(window.details_open);
        let (_, output) = render(&mut window, vec![]);
        assert_eq!(
            window.desired_height(),
            FINGERPRINT_HEIGHT + HEADLINE_EXTRA_HEIGHT + DETAILS_EXTRA_HEIGHT
        );
        let texts: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.job.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.contains("IMPORTANT_TAIL"))
                .count(),
            1
        );
        assert!(
            !texts.contains(&window.subject.headline().as_str()),
            "expanded view must replace the summary"
        );
        assert!(
            !texts.contains(&"Technical information") && !texts.contains(&"Action ID"),
            "the action ID has no redundant label or nested disclosure"
        );
        let command_format = output
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.job.text.contains("IMPORTANT_TAIL") => {
                    Some(&t.galley.job.sections[0].format)
                }
                _ => None,
            })
            .unwrap();
        let label_format = output
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.job.text == "Request command" => {
                    Some(&t.galley.job.sections[0].format)
                }
                _ => None,
            })
            .unwrap();
        assert!(command_format.font_id.size > label_format.font_id.size);
        assert_ne!(command_format.color, label_format.color);
        window.enter_password(&ctx, 1, "Password:".into(), false);
        assert!(window.details_open);
        assert_eq!(
            window.desired_height(),
            WINDOW_HEIGHT + HEADLINE_EXTRA_HEIGHT + DETAILS_EXTRA_HEIGHT
        );
        assert!(window.password.is_empty());
        render(
            &mut window,
            vec![egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            }],
        );
        render(
            &mut window,
            vec![egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        );
        assert!(!window.details_open);
        assert_eq!(
            window.desired_height(),
            WINDOW_HEIGHT + HEADLINE_EXTRA_HEIGHT
        );
    }

    #[test]
    fn magnifier_tracks_elision_and_hover_never_resizes_the_window() {
        for (command, width, open, truncated, icon) in [
            ("true".to_owned(), 400.0, false, false, false),
            ("true".to_owned(), 400.0, true, false, true),
            ("x".repeat(150), 400.0, false, false, true),
            ("wide-command".to_owned(), 55.0, false, false, true),
            ("true".to_owned(), 400.0, false, true, true),
        ] {
            let (_tx, to_ui) = std::sync::mpsc::channel();
            let (from_ui, _rx) = std::sync::mpsc::channel();
            let subject = Subject {
                command: Some(crate::invocation::CommandInfo {
                    arguments: vec![command],
                    truncated,
                }),
                action: None,
                message: "test".into(),
                purpose: None,
                user: None,
                attempts: None,
                deadline: None,
                fingerprint_wait: false,
            };
            let mut window = Window::new(subject, font::Chain::new(), to_ui, from_ui, width);
            window.details_open = open;
            window.requested_height = window.desired_height();
            let ctx = egui::Context::default();
            let mut previous = None;
            for hovered in [false, true, true, false] {
                let mut raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 500.0),
                    )),
                    events: vec![egui::Event::PointerMoved(if hovered {
                        egui::pos2(width - 10.0, 9.0)
                    } else {
                        egui::pos2(width + 10.0, 100.0)
                    })],
                    ..Default::default()
                };
                // Simulate a compositor-reported fractional/rounded size difference.
                raw.viewports
                    .get_mut(&egui::ViewportId::ROOT)
                    .unwrap()
                    .inner_rect = Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, window.desired_height() + 2.0),
                ));
                let mut bounds = egui::Rect::NOTHING;
                let mut output = ctx.run_ui(raw, |ui| {
                    window.sync_size(ui.ctx());
                    bounds = window.draw_headline(ui).rect;
                });
                output.textures_delta.clear();
                assert_eq!(
                    output.shapes.iter().any(|s| matches!(
                        s.shape,
                        egui::Shape::Circle(_) | egui::Shape::LineSegment { .. }
                    )),
                    icon
                );
                if let Some(previous) = previous {
                    assert_eq!(bounds, previous);
                }
                previous = Some(bounds);
                assert!(
                    output
                        .viewport_output
                        .values()
                        .all(|v| v.commands.iter().all(|c| !matches!(
                            c,
                            egui::ViewportCommand::InnerSize(_)
                                | egui::ViewportCommand::MinInnerSize(_)
                                | egui::ViewportCommand::MaxInnerSize(_)
                        )))
                );
                assert_eq!(window.details_open, open);
            }
        }
    }

    #[test]
    fn request_details_fit_with_user_purpose_and_authentication_feedback() {
        let (_tx, to_ui) = std::sync::mpsc::channel();
        let (from_ui, _rx) = std::sync::mpsc::channel();
        let subject = Subject {
            command: Some(crate::invocation::CommandInfo {
                arguments: vec!["run0".into(), "x".repeat(500)],
                truncated: false,
            }),
            action: Some("org.freedesktop.systemd1.manage-units".into()),
            message: "Start a service".into(),
            purpose: Some("Start a service".into()),
            user: Some("test-user".into()),
            attempts: Some(("3 attempts remaining".into(), true)),
            deadline: None,
            fingerprint_wait: true,
        };
        let mut window = Window::new(subject, font::Chain::new(), to_ui, from_ui, MIN_WIDTH);
        let ctx = egui::Context::default();
        for question in [
            None,
            Some(("Password:", false)),
            Some(("Verification code:", false)),
            Some(("Account:", true)),
        ] {
            if let Some((text, echo)) = question {
                window.enter_password(&ctx, 1, text.into(), echo);
            }
            for open in [false, true] {
                window.details_open = open;
                let height = window.desired_height();
                let mut bounds = egui::Rect::NOTHING;
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(MIN_WIDTH, height),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        bounds = window.draw_body(ui);
                    },
                );
                out.textures_delta.clear();
                assert!(
                    bounds.bottom() <= height + 1.0,
                    "question={question:?}, open={open}: {bounds:?}, height={height}"
                );
                if let Some((text, echo)) = question {
                    assert_eq!(
                        out.shapes.iter().any(|shape| matches!(
                            &shape.shape,
                            egui::Shape::Text(label) if label.galley.job.text == text
                        )),
                        show_prompt_text(text, echo)
                    );
                }
            }
        }
    }

    /// The window is not unit-testable -- it owns an event loop -- but the
    /// countdown's arithmetic is, and getting it wrong is visible every second.
    #[test]
    fn the_countdown_rounds_up_so_the_last_second_is_shown() {
        assert_eq!(ceil_secs(Duration::ZERO), 0);
        assert_eq!(ceil_secs(Duration::from_millis(1)), 1);
        assert_eq!(ceil_secs(Duration::from_millis(999)), 1);
        assert_eq!(ceil_secs(Duration::from_millis(1000)), 1);
        assert_eq!(ceil_secs(Duration::from_millis(1001)), 2);
        assert_eq!(ceil_secs(Duration::from_secs(25)), 25);
    }

    #[test]
    fn short_lines_leave_the_window_at_its_usual_size() {
        assert_eq!(clamp_width(0.0), MIN_WIDTH);
        assert_eq!(clamp_width(MIN_WIDTH - CHROME_WIDTH - 1.0), MIN_WIDTH);
    }

    #[test]
    fn a_long_line_widens_the_window_but_only_so_far() {
        let grown = clamp_width(MIN_WIDTH);
        assert_eq!(grown, MIN_WIDTH + CHROME_WIDTH);
        assert!(grown > MIN_WIDTH && grown < MAX_WIDTH);
        assert_eq!(
            clamp_width(10_000.0),
            MAX_WIDTH,
            "a runaway argv cannot fill the screen"
        );
    }

    #[test]
    fn the_password_row_does_not_grow_with_the_window() {
        // It is sized to the narrow window and centred in anything wider, so
        // the box a password goes into looks the same whatever is asking.
        assert_eq!(FIELD_ROW_WIDTH, MIN_WIDTH - PANEL_MARGIN * 2.0);
        assert!(FIELD_ROW_WIDTH < MIN_WIDTH);
        assert!(LOCK_WIDTH + LOCK_GAP < FIELD_ROW_WIDTH);
    }

    #[test]
    fn a_spent_countdown_is_not_drawn_at_all() {
        assert_eq!(countdown(Duration::ZERO), None);
        assert_eq!(countdown(Duration::from_millis(1)), Some(1));
        assert_eq!(countdown(Duration::from_secs(25)), Some(25));
    }

    #[test]
    fn the_last_five_seconds_are_the_ones_that_alarm() {
        assert!(ceil_secs(Duration::from_millis(4500)) <= HURRY_AT_OR_BELOW);
        assert!(ceil_secs(Duration::from_millis(5000)) <= HURRY_AT_OR_BELOW);
        assert!(ceil_secs(Duration::from_millis(5001)) > HURRY_AT_OR_BELOW);
    }

    #[test]
    fn the_fingerprint_glyph_is_md_fingerprint_not_weather() {
        assert_eq!(FINGERPRINT_GLYPH, "\u{f0237}");
        assert_ne!(FINGERPRINT_GLYPH, "\u{f0597}");
    }

    #[test]
    fn fingerprint_wait_uses_a_shorter_window() {
        assert_eq!(window_height(true), FINGERPRINT_HEIGHT);
        assert_eq!(window_height(false), WINDOW_HEIGHT);
        assert_eq!(WINDOW_HEIGHT, 200.0);
    }
}
