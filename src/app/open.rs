//! `tower open <id or name> [--account A] [--solo]` once the TUI runs
//! (doc/0053). `main` has found the session before anything was drawn
//! ([`crate::control::open_target`]); here tower waits for its own first poll
//! to list it, then selects and opens it as if the user had picked it:
//!
//! - in the workspace, when it is drawn, a running row attaches in the pane
//!   with the keys, as `Enter` does there;
//! - otherwise a running row is the checked attach of `Enter`, the hand-over
//!   of doc/0005, back to the list with the row selected;
//! - a row without a live process is only selected, so it shows as when it is
//!   picked in the list.
//!
//! `--solo` keeps to that one session: the pane alone, whatever the style,
//! with no list, card bar or Home. Tower ends (exit 0) on `Ctrl+Z`, `F12`, its
//! quit keys, and when the session goes away, after a short note. Like the rest
//! of [`App`] this does no I/O: it returns [`Effect`]s.

use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{Action, App, AttachRequest, Effect, Purpose, Severity, row_key};
use crate::config::{Account, UiStyle};
use crate::merge::MergedSession;

/// How long tower waits for its own polls to list the session `tower open`
/// found before it says so and gives up (doc/0053).
pub const OPEN_PATIENCE: Duration = Duration::from_secs(15);

/// How long the note that the session went away shows before `--solo` ends.
pub const SOLO_EXIT_DELAY: Duration = Duration::from_millis(1500);

/// The exit status when `--solo` ends because no terminal could start.
pub const SOLO_EXIT_FAILED: u8 = 1;

/// What `tower open` asks of the TUI (doc/0053).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenRequest {
    /// The session's short id; it is found by it, never by name.
    pub id: String,
    /// Its name as found, for messages.
    pub name: String,
    /// `--account` for a session whose owner is unknown: its command
    /// attaches and the answer is recorded as `asked`, as the account picker
    /// would (doc/0003). `None` when the owner is known.
    pub account: Option<Account>,
    /// `--solo`.
    pub solo: bool,
}

/// The state of a `tower open` in [`App`].
#[derive(Debug, Default)]
pub(super) struct OpenState {
    /// The open still to do, and until when tower waits for the row.
    pending: Option<(OpenRequest, Instant)>,
    /// `--solo`: the one session, once asked for.
    solo: Option<Solo>,
}

/// `--solo`'s session and how it ends.
#[derive(Debug)]
struct Solo {
    id: String,
    name: String,
    /// Its row was selected and opened.
    opened: bool,
    /// The note shown in the pane while tower ends, the time it ends and the
    /// exit status.
    leaving: Option<(String, Instant, u8)>,
    /// The terminal is below the solo minimum: the pane is not drawn.
    small: bool,
}

/// Keys that work in `--solo` while the terminal does not have them (a stopped
/// session's panel, a held or ended client): the row's own keys, help, refresh
/// and quit. The list's, the card bar's and Home's keys do nothing, and neither
/// do zoom, a new session, the orchestrator, past conversations, the Settings
/// window and restarting every session, which are about other sessions or the
/// layout (doc/0053).
fn solo_allows(action: Action) -> bool {
    matches!(
        action,
        Action::Attach
            | Action::Stop
            | Action::Remove
            | Action::Handoff
            | Action::Rename
            | Action::Reply
            | Action::Pin
            | Action::Restart
            | Action::Shell
            | Action::MarkSeen
            | Action::Close
            | Action::Refresh
            | Action::Help
            | Action::Quit
            | Action::DetachKeyHint
    )
}

impl App {
    /// Asks the TUI to open `request` once its polls list it (doc/0053). With
    /// `--solo` the style is the workspace's pane, whatever the config says.
    pub fn start_open(&mut self, request: OpenRequest) {
        if request.solo {
            self.style = UiStyle::Workspace;
            self.open.solo = Some(Solo {
                id: request.id.clone(),
                name: request.name.clone(),
                opened: false,
                leaving: None,
                small: false,
            });
        }
        let deadline = Instant::now() + OPEN_PATIENCE;
        self.open.pending = Some((request, deadline));
    }

    /// Whether tower runs `--solo` (doc/0053).
    pub fn solo(&self) -> bool {
        self.open.solo.is_some()
    }

    /// Whether `tower open` still waits for its session to be listed.
    pub fn open_pending(&self) -> bool {
        self.open.pending.is_some()
    }

    /// What the solo pane says while there is no terminal to show and the
    /// session is not selected yet, or tower is ending (doc/0053).
    pub fn solo_note(&self) -> Option<String> {
        let solo = self.open.solo.as_ref()?;
        if let Some((note, ..)) = &solo.leaving {
            return Some(note.clone());
        }
        (!solo.opened).then(|| format!("opening {} ({})…", solo.name, solo.id))
    }

    /// Set by the renderer: whether the terminal is below the solo minimum,
    /// so the pane is not drawn and the mouse does nothing.
    pub fn set_solo_small(&mut self, small: bool) {
        if let Some(solo) = self.open.solo.as_mut() {
            solo.small = small;
        }
    }

    /// Whether `--solo` draws no pane, the terminal being too small.
    pub fn solo_small(&self) -> bool {
        self.open.solo.as_ref().is_some_and(|s| s.small)
    }

    /// The exit status tower ends with after [`Effect::Quit`]: 0, or
    /// [`SOLO_EXIT_FAILED`] when `--solo` ended because no terminal started.
    pub fn exit_status(&self) -> u8 {
        self.open
            .solo
            .as_ref()
            .and_then(|s| s.leaving.as_ref())
            .map_or(0, |(_, _, code)| *code)
    }

    /// `--solo` ends after a short note: `why` shows in the pane and the status
    /// line, and tower quits after [`SOLO_EXIT_DELAY`].
    pub(super) fn solo_leave(&mut self, why: String, code: u8) {
        let Some(solo) = self.open.solo.as_mut() else {
            return;
        };
        if solo.leaving.is_some() {
            return;
        }
        let note = format!("{why}; tower ends");
        solo.leaving = Some((note.clone(), Instant::now() + SOLO_EXIT_DELAY, code));
        let severity = if code == 0 {
            Severity::Info
        } else {
            Severity::Error
        };
        self.set_message(note, severity);
    }

    /// `Ctrl+Z` or `F12`, which return to the list in the workspace, end
    /// `--solo` (doc/0053): tower's quit, with the hand-off question while one
    /// runs.
    pub(super) fn solo_quit(&mut self) -> Vec<Effect> {
        self.guard_quit(vec![Effect::Quit])
    }

    /// A key for the list while `--solo` runs: `Some` when solo decides it
    /// (quit, or nothing), `None` when the list handles it as usual.
    pub(super) fn solo_list_key(&mut self, key: &KeyEvent) -> Option<Vec<Effect>> {
        if !self.solo() {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let quits =
            key.code == KeyCode::F(12) || (ctrl && matches!(key.code, KeyCode::Char('z' | 'Z')));
        if quits {
            return Some(vec![Effect::Quit]);
        }
        match super::list_action(key) {
            Some(action) if solo_allows(action) => None,
            _ => Some(Vec::new()),
        }
    }

    /// Time passes (from [`App::tick`]): opens the session once it is listed,
    /// gives up after [`OPEN_PATIENCE`], and in `--solo` keeps to the session,
    /// ends when it went away and quits when the note has shown.
    pub(super) fn open_tick(&mut self, now: Instant) -> Vec<Effect> {
        if let Some(solo) = &self.open.solo
            && let Some((_, at, _)) = &solo.leaving
        {
            return if now >= *at {
                vec![Effect::Quit]
            } else {
                Vec::new()
            };
        }
        let mut effects = self.open_pending_tick(now);
        effects.extend(self.solo_tick());
        effects
    }

    /// The open still to do: fired once the row is listed and nothing else
    /// has the keys.
    fn open_pending_tick(&mut self, now: Instant) -> Vec<Effect> {
        let Some((request, deadline)) = &self.open.pending else {
            return Vec::new();
        };
        let listed = self
            .sessions
            .iter()
            .any(|m| m.session.id.as_deref() == Some(request.id.as_str()));
        if !listed {
            if now < *deadline {
                return Vec::new();
            }
            let Some((request, _)) = self.open.pending.take() else {
                return Vec::new();
            };
            let why = format!(
                "{} ({}) is not listed any more; nothing was opened",
                request.name, request.id
            );
            if self.solo() {
                self.solo_leave(why, 0);
            } else {
                self.set_message(why, Severity::Warning);
            }
            return Vec::new();
        }
        // A window, the filter line or an attach in progress has the keys;
        // the solo pane waits until it has its place.
        let solo_waits = self.solo() && !self.pane_active();
        if self.window_open() || self.filter.editing || self.pending_attach.is_some() || solo_waits
        {
            return Vec::new();
        }
        let Some((request, _)) = self.open.pending.take() else {
            return Vec::new();
        };
        self.open_now(&request)
    }

    /// Selects the listed row of `request` and opens it as if picked by hand.
    fn open_now(&mut self, request: &OpenRequest) -> Vec<Effect> {
        let Some(m) = self
            .sessions
            .iter()
            .find(|m| m.session.id.as_deref() == Some(request.id.as_str()))
        else {
            return Vec::new();
        };
        let key = row_key(m);
        let name = m.session.display_name();
        let live = m.session.is_attachable() && m.session.has_live_process();
        let busy = self.pane_row_busy(m);
        let owner = self.open_account(m, request);
        self.pane_select_row(&key);
        if let Some(solo) = self.open.solo.as_mut() {
            solo.opened = true;
        }
        if !live || busy {
            // Shown as when it is picked in the list: Enter wakes it.
            return self.logs_follow(false);
        }
        let Some((account, asked)) = owner else {
            // The owner became unknown meanwhile: Enter asks, as for any
            // such row (doc/0005).
            return if self.pane_active() {
                self.pane_enter()
            } else {
                self.request_action(Purpose::Attach)
            };
        };
        let request = AttachRequest {
            account,
            id: request.id.clone(),
            name,
        };
        if self.pane_active() && !asked {
            return self.pane_open_session(&key, &request);
        }
        if asked {
            // `--account` is the picker's answer: the checked attach records
            // it once the refresh still shows no owner (doc/0005).
            self.pane_mark_wake(&request.id);
            return self.begin_attach(key, request, true);
        }
        self.request_action(Purpose::Attach)
    }

    /// The account whose command attaches the row, and whether it is the
    /// `--account` answer for an unknown owner rather than the known owner.
    fn open_account(&self, m: &MergedSession, request: &OpenRequest) -> Option<(Account, bool)> {
        if let Some(owner) = m.owner.account().and_then(|a| self.config.account(a)) {
            return Some((owner.clone(), false));
        }
        request.account.clone().map(|a| (a, true))
    }

    /// `--solo` once its session is selected: it stays selected (a new
    /// `sessionId` after `/clear` keeps the short id), and when it is not
    /// listed any more tower ends.
    fn solo_tick(&mut self) -> Vec<Effect> {
        let Some(solo) = &self.open.solo else {
            return Vec::new();
        };
        if !solo.opened {
            return Vec::new();
        }
        let (id, name) = (solo.id.clone(), solo.name.clone());
        let Some(m) = self
            .sessions
            .iter()
            .find(|m| m.session.id.as_deref() == Some(id.as_str()))
        else {
            self.solo_leave(format!("{name} is no longer listed"), 0);
            return Vec::new();
        };
        let key = row_key(m);
        if self.selected_session().map(row_key).as_deref() != Some(key.as_str()) {
            self.pane_select_row(&key);
        }
        Vec::new()
    }
}
