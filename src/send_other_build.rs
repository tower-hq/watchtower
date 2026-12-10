//! `tower send` to a live session that runs another Claude Code build
//! (doc/0057).
//!
//! Claude Code updates itself. A background session keeps running the build
//! it started on, while every new command runs the installed one, and
//! `claude --resume <sessionId> -- <text>` from the installed build refuses a
//! session of another build: `… Your prompt was not sent to it: it runs a
//! different Claude Code build. …`, exit 1 (reported by a companion app,
//! reference/claude-code-cli.md). `claude attach` still reaches such a
//! session, so tower types the text into an attach, as a user would.
//!
//! It is that refusal when the `--resume` client ended and either its screen
//! says so ([`refused_for_build`], whitespace and case aside, as the message
//! wraps at the terminal's width), or it exited non-zero while the session's
//! build and the installed one are both known and differ ([`Builds`],
//! [`crate::builds`]). Then ([`type_text`]):
//!
//! 1. A text with a control character other than a line break or a tab is
//!    refused before anything runs: inside a paste an `ESC` could end the
//!    paste and act as a key.
//! 2. The owner's listing is read once more: a row now waiting on a dialog is
//!    refused, and the fresh row says whether the session is idle, in a turn
//!    or busy only with background work.
//! 3. `<owner> attach <id>` runs in the headless PTY at the session's size
//!    ([`crate::headless`]); never a mouse sequence, never `Esc`.
//! 4. The prompt box must show, the same on two reads in a row
//!    ([`crate::promptbox`]). A permission prompt, a question or plan
//!    approval in its place is refused (answer it first), and so is a box
//!    that already holds text: someone is typing there.
//! 5. Right before the paste the screen is read again. The text goes as one
//!    bracketed paste, `ESC[200~`, the text with every line break a `CR`,
//!    `ESC[201~`, as a terminal pastes it: it arrives as one prompt.
//! 6. Once the box holds the text, and read again right before it, `Enter`
//!    alone (`CR`).
//! 7. Confirmed when the box no longer holds text and the listing moved on
//!    (an idle session, or one busy with background work, as
//!    [`crate::send`] confirms it) or one more `Queued` row shows (a running
//!    turn, or any session). Never from Claude Code's transcript or any other
//!    file of its own (doc/0001).
//!
//! Exit codes: 6 ([`EXIT_OTHER_BUILD`]) when tower typed nothing (a control
//! character, text already in the box, no box, the attach failed); 5 for a
//! dialog, before or while typing; 1 when something was typed but not
//! confirmed, since the text may then have been sent.

use std::time::{Duration, Instant};

use crate::answer::{Host, row_state};
use crate::cli::{self, CliRunner};
use crate::config::Account;
use crate::control::{EXIT_FAILED, EXIT_OTHER_BUILD, EXIT_STATE};
use crate::headless::{self, ClientEnd, Headless};
use crate::listing::{Session, Status};
use crate::permission::{self, compact};
use crate::promptbox::{self, PromptBox};
use crate::question::{self, Row};
use crate::send::{CONFIRM_WAIT, Doing, LISTING_PAUSE, Taken, moved_on, queued_rows};

/// How long typing into the attach may take, at most: the listing, the
/// prompt box, the paste and the confirmation.
pub const TOTAL: Duration = Duration::from_secs(15);
/// How long the prompt box may take to show after the attach.
pub const BOX_WAIT: Duration = Duration::from_secs(5);
/// How long the pasted text may take to show in the box.
pub const PASTE_WAIT: Duration = Duration::from_secs(3);

/// What `claude --resume` says when the session runs another build.
pub const REFUSAL: &str = "runs a different Claude Code build";

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
const ENTER: &[u8] = b"\r";

/// The session's build and the installed one, as far as tower knows them
/// ([`crate::builds`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Builds {
    /// The build the session's process runs (`/proc/<pid>/exe`).
    pub session: Option<String>,
    /// The build the owner's command runs (`<command> --version`).
    pub installed: Option<String>,
}

impl Builds {
    /// Whether both are known and differ.
    pub fn differ(&self) -> bool {
        matches!((&self.session, &self.installed), (Some(s), Some(i)) if s != i)
    }

    /// The case for a message: both builds when they are known.
    pub fn case(&self) -> String {
        match (&self.session, &self.installed) {
            (Some(s), Some(i)) if s != i => {
                format!("it runs Claude Code {s}, the installed one is {i}")
            }
            (Some(s), Some(_)) => format!(
                "Claude Code says it runs a different build than the installed one (both report \
                 {s})"
            ),
            (Some(s), None) => {
                format!("it runs Claude Code {s}, a different build than the installed one")
            }
            (None, Some(i)) => {
                format!("it runs a different Claude Code build than the installed {i}")
            }
            (None, None) => "it runs a different Claude Code build than the installed one".into(),
        }
    }
}

/// Whether the screen `claude --resume` left says the session runs another
/// build ([`REFUSAL`]), with all whitespace removed from both and case
/// ignored: the message wraps at the terminal's width, maybe mid-word.
pub fn refused_for_build<S: AsRef<str>>(screen: &[S]) -> bool {
    let shown: String = screen.iter().map(AsRef::as_ref).collect();
    compact(&shown)
        .to_lowercase()
        .contains(&compact(REFUSAL).to_lowercase())
}

/// Whether the `--resume` client that ended as `end` was refused for
/// another build: `refused` (its screen said so), or a non-zero exit while
/// both builds are known and differ.
pub fn is_other_build(refused: bool, end: &ClientEnd, builds: &Builds) -> bool {
    refused || (end.exited_non_zero() && builds.differ())
}

/// The first control character in `text` that tower will not type: below
/// U+0020 except a line feed, a tab and a carriage return before a line
/// feed, U+007F, and U+0080 to U+009F.
pub fn control_character(text: &str) -> Option<char> {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let allowed = match c {
            '\n' | '\t' => true,
            '\r' => chars.peek() == Some(&'\n'),
            _ => !(c < ' ' || c == '\u{7f}' || ('\u{80}'..='\u{9f}').contains(&c)),
        };
        if !allowed {
            return Some(c);
        }
    }
    None
}

/// The bytes of `text` pasted as a terminal pastes it: `ESC[200~`, the text
/// with `CR LF` and `LF` turned into `CR`, `ESC[201~`.
pub fn paste_bytes(text: &str) -> Vec<u8> {
    let body = text.replace("\r\n", "\r").replace('\n', "\r");
    let mut bytes = Vec::with_capacity(PASTE_START.len() + body.len() + PASTE_END.len());
    bytes.extend_from_slice(PASTE_START);
    bytes.extend_from_slice(body.as_bytes());
    bytes.extend_from_slice(PASTE_END);
    bytes
}

/// What [`type_text`] types and where.
pub(crate) struct Typing<'a> {
    /// The row `--resume` was sent to.
    pub(crate) initial: &'a Session,
    /// The account whose command attaches.
    pub(crate) owner: &'a Account,
    /// The text, as `tower send` checked it.
    pub(crate) text: &'a str,
    /// The builds, for the messages.
    pub(crate) builds: &'a Builds,
}

/// An exit code and its one line.
type Fail = (u8, String);

/// Types the text into an attach of the session and confirms it (see the
/// module docs).
pub(crate) fn type_text(
    t: &Typing<'_>,
    runner: &CliRunner,
    host: &Host<'_>,
) -> Result<Taken, Fail> {
    let s = t.initial;
    let name = s.display_name();
    let id = s.id.clone().unwrap_or_default();
    let case = t.builds.case();
    let said = Said {
        name: &name,
        id: &id,
        case: &case,
        command: &t.owner.command,
    };
    if let Some(c) = control_character(t.text) {
        return Err(said.nothing_typed(&format!(
            "the text holds a control character (U+{:04X}), which would act as a key (only line \
             breaks and tabs are typed)",
            c as u32
        )));
    }
    let deadline = Instant::now() + host.scaled(TOTAL);

    // A fresh look at the row: it may wait on a dialog by now.
    let listing = runner.list_sessions(t.owner).map_err(|e| {
        (
            EXIT_FAILED,
            format!(
                "{name} ({id}): {case}, and the session list of {} failed ({e}); tower typed \
                 nothing",
                t.owner.name
            ),
        )
    })?;
    let Some(row) = listing.sessions.into_iter().find(|r| r.id == s.id) else {
        return Err((
            EXIT_FAILED,
            format!(
                "{name} ({id}): {case}, and {} no longer lists it; tower typed nothing",
                t.owner.name
            ),
        ));
    };
    if row.has_live_process() && (row.status == Some(Status::Waiting) || row.waiting_for.is_some())
    {
        let what = row.waiting_for.as_ref().map_or("dialog", |w| w.as_str());
        return Err(said.dialog(&format!("a {what}")));
    }
    let doing = match Doing::of(&row) {
        Some(doing) if row.has_live_process() => doing,
        _ => {
            return Err((
                EXIT_STATE,
                format!(
                    "{name} is neither idle nor busy now ({}); tower typed nothing",
                    row_state(&row)
                ),
            ));
        }
    };

    let size = headless::session_size(host.terminal, row.pid);
    let mut client = Headless::start(cli::attach_command(t.owner, &id), size, false)
        .map_err(|e| said.nothing_typed(&format!("cannot open a terminal: {e}")))?;
    let screen = Screen {
        said: &said,
        fresh: &row,
        doing,
        owner: t.owner,
        runner,
        host,
        deadline,
    };
    let result = screen.type_and_confirm(&mut client, t.text);
    client.close();
    result
}

/// The parts of every message.
struct Said<'a> {
    name: &'a str,
    id: &'a str,
    /// [`Builds::case`].
    case: &'a str,
    /// The owner's command, for the advice.
    command: &'a str,
}

impl Said<'_> {
    /// Exit 6: nothing was typed, for `why`.
    fn nothing_typed(&self, why: &str) -> Fail {
        let Said {
            name,
            id,
            case,
            command,
        } = self;
        (
            EXIT_OTHER_BUILD,
            format!(
                "{name} ({id}): {case}, so `claude --resume` cannot send to it and tower types \
                 into an attach instead, but {why}; tower typed nothing. Restart it onto the \
                 installed build when it is idle (`{command} respawn {id}`), then send again"
            ),
        )
    }

    /// Exit 5: `what` (`a permission prompt`, …) waits, nothing typed.
    fn dialog(&self, what: &str) -> Fail {
        let Said { name, case, .. } = self;
        (
            EXIT_STATE,
            format!("{name} is waiting on {what}; answer it first ({case}; tower typed nothing)"),
        )
    }

    /// Exit 5: `what` opened while the text was being typed.
    fn dialog_while_typing(&self, what: &str) -> Fail {
        let Said { name, id, case, .. } = self;
        (
            EXIT_STATE,
            format!(
                "{name} ({id}): {what} opened while tower typed the text into it ({case}); the \
                 text may be left in its input line; nothing was sent"
            ),
        )
    }

    /// Exit 1: typed, and `what` happened; the outcome is not certain.
    fn uncertain(&self, what: &str) -> Fail {
        let Said { name, id, case, .. } = self;
        (
            EXIT_FAILED,
            format!("{name} ({id}): tower typed the text into it ({case}), but {what}"),
        )
    }
}

/// What the screen shows where the prompt box belongs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    /// A dialog in its place: `a permission prompt`, `a question` or `plan
    /// approval`.
    Dialog(&'static str),
    /// The prompt box.
    Box(PromptBox),
}

/// The dialog or the prompt box on the screen whose rows are `rows`.
fn seen(rows: &[Row]) -> Option<Seen> {
    let plain: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
    if permission::parse(&plain).is_some() {
        return Some(Seen::Dialog("a permission prompt"));
    }
    if question::parse(rows).is_some() {
        return Some(Seen::Dialog("a question"));
    }
    if question::is_plan_approval(&plain) {
        return Some(Seen::Dialog("plan approval"));
    }
    promptbox::parse(rows).map(Seen::Box)
}

/// The attach and what it is checked against.
struct Screen<'a> {
    said: &'a Said<'a>,
    /// The row as listed right before the attach.
    fresh: &'a Session,
    doing: Doing,
    owner: &'a Account,
    runner: &'a CliRunner,
    host: &'a Host<'a>,
    deadline: Instant,
}

impl Screen<'_> {
    fn until(&self, bound: Duration) -> Instant {
        self.deadline.min(Instant::now() + self.host.scaled(bound))
    }

    fn type_and_confirm(&self, client: &mut Headless, text: &str) -> Result<Taken, Fail> {
        let said = self.said;
        // The prompt box, the same on two reads in a row.
        let mut last: Option<Seen> = None;
        let mut ended = None;
        let first = headless::wait_for(self.until(BOX_WAIT), || {
            if let Some(end) = client.end() {
                ended = Some(end.how);
                return Some(None);
            }
            let now = seen(&client.styled_rows());
            if now.is_some() && now == last {
                return Some(now);
            }
            last = now;
            None
        });
        if let Some(how) = ended {
            return Err(said.nothing_typed(&format!("`claude attach` ended: {how}")));
        }
        let Some(first) = first.flatten() else {
            return Err(said.nothing_typed(&format!(
                "its prompt box did not show on its screen within {} s",
                self.host.scaled(BOX_WAIT).as_secs()
            )));
        };
        self.ready_to_paste(&first)?;
        // Once more right before the paste.
        self.ready_to_paste(&seen(&client.styled_rows()).ok_or_else(|| {
            said.nothing_typed("its prompt box left the screen before tower typed")
        })?)?;
        client.send(&paste_bytes(text));

        // The text in the box.
        let mut ended = None;
        let shown = headless::wait_for(self.until(PASTE_WAIT), || {
            if let Some(end) = client.end() {
                ended = Some(end.how);
                return Some(Err(()));
            }
            match seen(&client.styled_rows()) {
                Some(Seen::Dialog(what)) => Some(Ok(Some(what))),
                Some(Seen::Box(b)) if b.text => Some(Ok(None)),
                _ => None,
            }
        });
        match shown {
            Some(Ok(None)) => {}
            Some(Ok(Some(what))) => return Err(said.dialog_while_typing(what)),
            Some(Err(())) => {
                return Err(said.uncertain(&format!(
                    "`claude attach` ended before it showed the text: {}; the text was not sent, \
                     but may be left in its input line",
                    ended.unwrap_or_default()
                )));
            }
            None => {
                return Err(said.uncertain(&format!(
                    "it did not show in its input line within {} s; nothing was sent, but the \
                     text may be there now: look at the session before you send it again",
                    self.host.scaled(PASTE_WAIT).as_secs()
                )));
            }
        }

        // Once more right before Enter: the box with the text, no dialog.
        let rows = client.styled_rows();
        match seen(&rows) {
            Some(Seen::Box(b)) if b.text => {}
            Some(Seen::Dialog(what)) => return Err(said.dialog_while_typing(what)),
            _ => {
                return Err(said.uncertain(
                    "its input line changed before tower pressed Enter; nothing was sent, but the \
                     text may be left there: look at the session before you send it again",
                ));
            }
        }
        let plain: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
        let queued_before = queued_rows(&plain);
        client.send(ENTER);
        self.confirm(client, queued_before)
    }

    /// Before the paste: the prompt box, empty; a dialog is refused (5), a
    /// box with text too (6).
    fn ready_to_paste(&self, seen: &Seen) -> Result<(), Fail> {
        match seen {
            Seen::Dialog(what) => Err(self.said.dialog(what)),
            Seen::Box(b) if b.text => Err(self
                .said
                .nothing_typed("its input line already holds text (someone may be typing there)")),
            Seen::Box(_) => Ok(()),
        }
    }

    /// After `Enter`: the box no longer holds the text, and the listing
    /// moved on, or one more `Queued` row shows than `queued_before`.
    fn confirm(&self, client: &mut Headless, queued_before: usize) -> Result<Taken, Fail> {
        let until = self.until(CONFIRM_WAIT);
        let mut next_listing = Instant::now();
        let mut moved = false;
        let mut listed = String::from("not listed yet");
        loop {
            if let Some(end) = client.end() {
                return Err(self.said.uncertain(&format!(
                    "`claude attach` ended after Enter: {}; it may have been sent: look at the \
                     session before you send it again",
                    end.how
                )));
            }
            let rows = client.styled_rows();
            let plain: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
            let now = seen(&rows);
            let still_typed = matches!(now, Some(Seen::Box(b)) if b.text);
            let cleared = now.is_some() && !still_typed;
            if cleared && queued_rows(&plain) > queued_before {
                return Ok(Taken::Queued);
            }
            if Instant::now() >= next_listing {
                if let Ok(listing) = self.runner.list_sessions(self.owner)
                    && let Some(row) = listing.sessions.iter().find(|r| r.id == self.fresh.id)
                {
                    listed = format!("listed as {}", row_state(row));
                    moved |= moved_on(self.fresh, self.doing, row);
                }
                next_listing = Instant::now() + LISTING_PAUSE;
            }
            if cleared && moved {
                return Ok(Taken::Next);
            }
            if Instant::now() >= until {
                let wanted = if self.doing == Doing::Turn {
                    "no new `Queued` row showed on its screen"
                } else {
                    "it did not start a turn"
                };
                let input = match now {
                    Some(Seen::Box(b)) if b.text => "its input line still holds text",
                    Some(Seen::Box(_)) => "its input line is empty",
                    Some(Seen::Dialog(what)) => what,
                    None => "no prompt box on its screen",
                };
                return Err(self.said.uncertain(&format!(
                    "after Enter it was not confirmed within {} s: {wanted} ({listed}, {input}); \
                     it may have been sent: look at the session before you send it again",
                    self.host.scaled(CONFIRM_WAIT).as_secs()
                )));
            }
            std::thread::sleep(headless::STEP);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::promptbox::tests::screen;

    /// The refusal as a companion app reported it, with a made-up id.
    const MESSAGE: &str = "That session is running in the background (1a2b3c4d). Your prompt was \
                           not sent to it: it runs a different Claude Code build. Run `claude \
                           attach 1a2b3c4d` to open it, or `claude stop 1a2b3c4d` first to \
                           resume it here. Add --fork-session to branch off a copy instead.";

    /// `text` cut into rows of `width` characters, as a terminal wraps it.
    fn wrapped(text: &str, width: usize) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        chars.chunks(width).map(|c| c.iter().collect()).collect()
    }

    #[test]
    fn finds_the_refusal_across_wrapped_rows() {
        for width in [40, 57, 80, 120, 200] {
            assert!(refused_for_build(&wrapped(MESSAGE, width)), "{width}");
        }
        // Cut mid-word, in another case, with blank rows around it.
        let rows = [
            "",
            "Your prompt was not sent to it: it runs a diff",
            "erent CLAUDE CODE build.",
            "",
        ];
        assert!(refused_for_build(&rows));
        assert!(!refused_for_build(&[
            "it runs a different build",
            "of Claude Code"
        ]));
        assert!(!refused_for_build(&wrapped(
            "Error: something else went wrong",
            20
        )));
        assert!(!refused_for_build::<&str>(&[]));
    }

    fn end(code: Option<i32>) -> ClientEnd {
        ClientEnd {
            code,
            rows: Vec::new(),
            how: String::new(),
        }
    }

    #[test]
    fn another_build_is_the_message_or_a_failure_between_known_builds() {
        let differ = Builds {
            session: Some("2.1.339".into()),
            installed: Some("2.1.340".into()),
        };
        let same = Builds {
            session: Some("2.1.340".into()),
            installed: Some("2.1.340".into()),
        };
        let half = Builds {
            session: None,
            installed: Some("2.1.340".into()),
        };
        // Its message decides, whatever the exit and the builds.
        assert!(is_other_build(true, &end(Some(0)), &Builds::default()));
        assert!(is_other_build(true, &end(None), &same));
        // Without it: a non-zero exit while the builds are known to differ.
        assert!(is_other_build(false, &end(Some(1)), &differ));
        assert!(!is_other_build(false, &end(Some(0)), &differ));
        assert!(!is_other_build(false, &end(None), &differ));
        assert!(!is_other_build(false, &end(Some(1)), &same));
        assert!(!is_other_build(false, &end(Some(1)), &half));
        assert!(!is_other_build(false, &end(Some(1)), &Builds::default()));
    }

    #[test]
    fn the_case_names_both_builds_when_known() {
        let builds = Builds {
            session: Some("2.1.339".into()),
            installed: Some("2.1.340".into()),
        };
        assert_eq!(
            builds.case(),
            "it runs Claude Code 2.1.339, the installed one is 2.1.340"
        );
        assert_eq!(
            Builds::default().case(),
            "it runs a different Claude Code build than the installed one"
        );
        let installed = Builds {
            session: None,
            installed: Some("2.1.340".into()),
        };
        assert!(installed.case().contains("installed 2.1.340"));
    }

    #[test]
    fn a_paste_is_bracketed_with_cr_for_each_line_break() {
        assert_eq!(paste_bytes("hello"), b"\x1b[200~hello\x1b[201~");
        assert_eq!(
            paste_bytes("one\ntwo\r\nthree\n\nfive"),
            b"\x1b[200~one\rtwo\rthree\r\rfive\x1b[201~"
        );
        assert_eq!(paste_bytes("a\tb"), b"\x1b[200~a\tb\x1b[201~");
        assert_eq!(
            paste_bytes("héllo ❯"),
            "\x1b[200~héllo ❯\x1b[201~".as_bytes()
        );
    }

    #[test]
    fn refuses_control_characters_but_line_breaks_and_tabs() {
        for fine in ["hello", "one\ntwo", "one\r\ntwo", "a\tb", "naïve ❯ text"] {
            assert_eq!(control_character(fine), None, "{fine:?}");
        }
        for (bad, c) in [
            ("a\x1b[201~b", '\x1b'),
            ("bell\x07", '\x07'),
            ("lone\rreturn", '\r'),
            ("del\x7f", '\x7f'),
            ("c1\u{9b}31m", '\u{9b}'),
            ("nul\0", '\0'),
            ("backspace\x08", '\x08'),
        ] {
            assert_eq!(control_character(bad), Some(c), "{bad:?}");
        }
    }

    #[test]
    fn reads_the_box_and_the_dialogs_in_its_place() {
        let empty = Some(Seen::Box(PromptBox {
            text: false,
            rows: 1,
        }));
        assert_eq!(seen(&screen("send", "idle-empty.ansi")), empty);
        assert_eq!(seen(&screen("send", "busy-queued.ansi")), empty);
        assert!(matches!(
            seen(&screen("send", "typed.ansi")),
            Some(Seen::Box(PromptBox { text: true, .. }))
        ));
        assert_eq!(
            seen(&screen("permission", "bash-wide.ansi")),
            Some(Seen::Dialog("a permission prompt"))
        );
        assert_eq!(
            seen(&screen("question", "one-wide.ansi")),
            Some(Seen::Dialog("a question"))
        );
        assert_eq!(
            seen(&screen("question", "plan-wide.ansi")),
            Some(Seen::Dialog("plan approval"))
        );
        // 2.1.341 writes the dialogs' hint rows in lowercase.
        for (dir, name, what) in [
            ("permission", "bash-lower-wide.ansi", "a permission prompt"),
            ("question", "two-colour-lower-wide.ansi", "a question"),
            ("question", "two-fruit-lower-wide.ansi", "a question"),
            ("question", "two-submit-lower-wide.ansi", "a question"),
            ("question", "plan-lower-wide.ansi", "plan approval"),
        ] {
            assert_eq!(seen(&screen(dir, name)), Some(Seen::Dialog(what)), "{name}");
        }
    }

    #[test]
    fn counts_the_queued_rows() {
        let count = |name: &str| {
            let rows = screen("send", name);
            let plain: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
            queued_rows(&plain)
        };
        assert_eq!(count("busy-empty.ansi"), 0);
        assert_eq!(count("busy-queued.ansi"), 1);
        assert_eq!(count("after-queued.ansi"), 0);
    }
}
