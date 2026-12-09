//! `tower send <id or name> [--account <name>] (--text <text> | -- <text>)`
//! (doc/0055): a session's next prompt, with the command of the account that
//! owns it, found as `tower wake` and `tower open` find it.
//!
//! - **No live process** (stopped, done, failed): exactly `tower wake
//!   --text` (doc/0044), `--resume <sessionId> --bg -- <text>`
//!   ([`crate::control::run_wake`]). Never `--resume` without `--bg` there: on
//!   a stopped session that opens a foreground copy without its saved
//!   options (reference/claude-code-cli.md).
//! - **Live and waiting** (`status: waiting` or any `waitingFor`): refused;
//!   the text would only wait behind the dialog.
//! - **Live, idle or busy:** `<owner command> --resume <sessionId> -- <text>`
//!   in the row's `cwd`, in a headless PTY at the session's size
//!   ([`crate::headless`]). Its exit code says nothing (it exits 0 after a
//!   declined trust dialog too), so the result is confirmed from the listing
//!   (an idle session turns busy, or its turn otherwise moves on) or the
//!   screen (`Queued` under a busy session's turn). A row busy only because
//!   background work outlived its turn (`busy` in a `state` other than
//!   `working`, doc/0032) takes the text at once, as an idle one does, and is
//!   confirmed when its `state` changes. A trust dialog is closed at once,
//!   unanswered. Then the PTY is closed; the session keeps running and keeps
//!   the text.
//! - **Live, on another Claude Code build** (doc/0057): `--resume` from the
//!   installed build refuses a session that runs another one. When it ends
//!   that way, tower types the text into an attach instead, checking the
//!   screen before each key ([`crate::send_other_build`]).

use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::answer::{self, Host, fail, find_target, owner_of, row_state};
use crate::attach::printable;
use crate::builds;
use crate::cli::{CliRunner, CommandLine};
use crate::config::{Account, Config};
use crate::control::{self, EXIT_FAILED, EXIT_OK, EXIT_REFUSED, EXIT_STATE, EXIT_USAGE};
use crate::headless::{self, ClientEnd, Headless};
use crate::listing::{Session, State, Status};
use crate::paths::Dirs;
use crate::reply::{END_OF_OPTIONS, MAX_TEXT_BYTES};
use crate::send_other_build::{self, Builds, Typing};
use crate::sidecar::AccountSource;
use crate::wake;

/// The whole command, at most (doc/0055), before it types the text into an
/// attach, which takes up to [`send_other_build::TOTAL`] more (doc/0057).
pub const TOTAL: Duration = Duration::from_secs(15);
/// How long the session may take to take the text.
pub const CONFIRM_WAIT: Duration = Duration::from_secs(10);
/// How long the wake of a session without a live process may take.
pub const WAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the client may take to draw the session once it has the text.
pub const OPEN_WAIT: Duration = Duration::from_secs(3);
/// The pause between two listings while confirming.
pub(crate) const LISTING_PAUSE: Duration = Duration::from_millis(250);

/// The arguments of `tower send`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendArgs {
    /// The session: its short id, its `sessionId` or its exact name.
    pub session: String,
    /// `--account`: the account for a session whose owner is unknown.
    pub account: Option<String>,
    /// The text, trimmed, not blank, at most 100 KiB, without NUL.
    pub text: String,
}

/// The usage of `tower send` (`tower send --help`).
pub const USAGE: &str = "\
Usage: tower send <id or name> [--account <name>] (--text <text> | -- <text>)

Send a session its next prompt, with the command of the account that owns it.
The session is its short id (as `tower status --json` and `claude agents` show
it), its sessionId, or its exact name, across every account tower polls.

- A session without a live process (stopped, done, failed) is woken with the
  text as its next prompt, exactly as `tower wake --text` wakes it.
- A live, idle session gets the text as its next prompt; a busy one queues it
  after its current turn. A session whose turn has ended while background work
  (e.g. a shell) still runs gets it as its next prompt at once, as an idle one
  does. Tower runs `claude --resume <sessionId> -- <text>` in
  the session's folder, in a terminal of the session's size that nobody sees,
  waits until the session has the text, and closes that terminal; the session
  keeps running.
- A session waiting on a permission prompt or a question is refused: answer it
  first (`tower answer`).
- A live session that runs another Claude Code build than the installed one
  (Claude Code updated itself since it started) refuses `claude --resume`.
  Tower then attaches, as you would, and types the text into its prompt box as
  a paste, then Enter, only while the box is empty and no dialog shows, and
  confirms as above. It types nothing into a box that already holds text, and
  no text with control characters other than line breaks and tabs.
  Restarting the session when it is idle (`claude respawn <id>`) brings it
  onto the installed build.

The text is trimmed, may span lines, and is at most 100 KiB. A text that starts
with `-` goes after `--`. The command takes about 15 s at most, about 30 s when
it types into an attach.

Options:
  --text <text>     The text (or give it after `--`)
  --account <name>  The account of a session whose owner tower does not know
  -h, --help        Print this help

It does not run inside a Claude Code session (CLAUDECODE set).

Exit codes: 0 sent, 1 failed (claude failed or started a copy, the folder is
not trusted for the account, or the session did not take the text; after
typing into an attach, the text may have been sent: look before you send it
again), 2 bad arguments or config, 3 folder not trusted (a session woken as
`tower wake` wakes it), 4 refused (not found, several sessions with the name,
owner unknown or another account, inside a Claude Code session, the folder
gone), 5 the session waits on a prompt or a dialog, 6 the session runs another
Claude Code build and tower typed nothing (a control character in the text,
text already in its input line, no prompt box, or the attach failed).
";

/// Parses the arguments after `send`; `Ok(None)` for `--help`.
pub fn parse_args(rest: &[&str]) -> Result<Option<SendArgs>, String> {
    let mut session: Option<String> = None;
    let (mut account, mut text) = (None, None);
    let mut after_dashes: Option<&[&str]> = None;
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        match *arg {
            "--" => {
                after_dashes = Some(iter.as_slice());
                break;
            }
            "--help" | "-h" => return Ok(None),
            other => match crate::args::option_value(other, &["--account", "--text"], &mut iter) {
                Some(found) => {
                    let (flag, value) = found?;
                    let slot = if flag == "--account" {
                        &mut account
                    } else {
                        &mut text
                    };
                    crate::args::set_once(slot, flag, value)?;
                }
                None if other.starts_with('-') => {
                    return Err(format!(
                        "unknown option `{other}` for `send` (a text that starts with `-` goes \
                         after `--`)"
                    ));
                }
                None if session.is_some() => {
                    return Err(format!(
                        "unexpected argument `{other}` for `send`; pass the text with `--text \
                         <text>` or after `--`"
                    ));
                }
                None => session = Some(other.to_owned()),
            },
        }
    }
    if let Some(words) = after_dashes {
        if text.is_some() {
            return Err("give the text either with `--text` or after `--`, not both".to_owned());
        }
        text = Some(words.join(" "));
    }
    if account.as_deref().is_some_and(|a| a.trim().is_empty()) {
        return Err("`--account` needs an account name".to_owned());
    }
    let session = session
        .filter(|s| !s.trim().is_empty())
        .ok_or("`send` needs a session: its short id or its name")?;
    let text = text.ok_or("`send` needs a text: `--text <text>` or `-- <text>`")?;
    let text = crate::reply::text_to_send(&text).ok_or("the text is empty")?;
    if text.contains('\0') {
        return Err("the text contains a NUL character".to_owned());
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err(format!(
            "the text is {} KiB; at most {} KiB",
            text.len().div_ceil(1024),
            MAX_TEXT_BYTES / 1024
        ));
    }
    Ok(Some(SendArgs {
        session,
        account,
        text,
    }))
}

/// What the session was doing when the text was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Doing {
    /// `status: idle`: the text is its next prompt.
    Idle,
    /// `busy` with `state: working`: a turn runs, the text is queued.
    Turn,
    /// `busy` in another `state`: only background work (e.g. a shell) outlived
    /// the turn (doc/0032). Claude Code takes the text at once as a new turn
    /// (reference/claude-code-cli.md), not queued.
    Background,
}

impl Doing {
    /// What a live row is doing; `None` when it is neither idle nor busy.
    pub(crate) fn of(s: &Session) -> Option<Doing> {
        match s.status {
            Some(Status::Idle) => Some(Doing::Idle),
            Some(Status::Busy) if s.state == Some(State::Working) => Some(Doing::Turn),
            Some(Status::Busy) => Some(Doing::Background),
            _ => None,
        }
    }
}

/// Where the text went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Taken {
    /// An idle session runs it now.
    Next,
    /// A busy session runs it after the current turn.
    Queued,
}

/// `tower send` (doc/0055). See the module docs.
pub fn send(
    dirs: &Dirs,
    config: &Config,
    args: &SendArgs,
    runner: &CliRunner,
    host: &Host<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let deadline = Instant::now() + host.scaled(TOTAL);
    let account = match args
        .account
        .as_deref()
        .map(|n| control::account_named(config, n))
    {
        Some(Err(e)) => return fail(err, EXIT_USAGE, &e),
        Some(Ok(a)) => Some(a),
        None => None,
    };
    let target = match find_target(dirs, config, &args.session, runner, host, "send") {
        Ok(t) => t,
        Err((code, text)) => return fail(err, code, &text),
    };
    let m = target.row();
    let s = &m.session;
    let name = s.display_name();

    if s.has_live_process() && (s.status == Some(Status::Waiting) || s.waiting_for.is_some()) {
        let what = s.waiting_for.as_ref().map_or("dialog", |w| w.as_str());
        return fail(
            err,
            EXIT_STATE,
            &format!("{name} is waiting on a {what}; answer it first"),
        );
    }
    let (owner, known) = match owner_of(config, m, account, host, "send") {
        Ok(o) => o,
        Err((code, text)) => return fail(err, code, &text),
    };

    if !s.has_live_process() {
        // `tower wake --text`, its checks, output and exit codes (doc/0044).
        let plan = match wake::plan(config, m, account, Some(args.text.clone())) {
            Ok(plan) => plan,
            Err(refusal) => return fail(err, EXIT_REFUSED, &refusal),
        };
        let wake_runner = runner.clone().with_timeout(host.scaled(WAKE_TIMEOUT));
        return control::run_wake(
            dirs,
            &target.polled.sidecar,
            &target.polled.merged.sessions,
            &plan,
            &wake_runner,
            out,
            err,
        );
    }

    let Some(doing) = Doing::of(s) else {
        return fail(
            err,
            EXIT_STATE,
            &format!("{name} is neither idle nor busy ({})", row_state(s)),
        );
    };
    let id = s.id.clone().expect("find_target checked the id");
    let Some(session_id) = s.session_id.clone() else {
        return fail(
            err,
            EXIT_REFUSED,
            &format!("{name} has no sessionId; tower cannot send it a text"),
        );
    };
    let cwd = PathBuf::from(&s.cwd);
    if !cwd.is_dir() {
        return fail(
            err,
            EXIT_REFUSED,
            &format!("the session's folder {} no longer exists", cwd.display()),
        );
    }
    let line = CommandLine::for_account(
        owner,
        [
            "--resume",
            session_id.as_str(),
            END_OF_OPTIONS,
            args.text.as_str(),
        ],
    )
    .with_cwd(&cwd);
    let size = headless::session_size(host.terminal, s.pid);
    let mut client = match Headless::start(line, size, true) {
        Ok(c) => c,
        Err(e) => return fail(err, EXIT_FAILED, &format!("cannot open a terminal: {e}")),
    };
    // The ids already listed for the conversation; another one is a copy.
    let ids: HashSet<String> = target
        .polled
        .merged
        .sessions
        .iter()
        .filter(|r| r.session.session_id.as_deref() == Some(session_id.as_str()))
        .filter_map(|r| r.session.id.clone())
        .collect();
    let watch = Watch {
        initial: s,
        session_id: &session_id,
        ids: &ids,
        owner,
        doing,
        wait: host.scaled(CONFIRM_WAIT),
    };
    let result = watch.confirm(
        &mut client,
        runner,
        deadline.min(Instant::now() + host.scaled(CONFIRM_WAIT)),
    );
    if result.is_ok() {
        // The client prints `Sent your prompt …; opening it…` and then turns
        // into an attach. Closed before the attach has drawn the session, it
        // left the session's terminal at another size (reference); once it
        // has, it leaves it as it is.
        headless::wait_for(
            deadline.min(Instant::now() + host.scaled(OPEN_WAIT)),
            || shows_prompt_box(&client.rows()).then_some(()),
        );
    }
    client.close();
    let sent = |taken: Taken, out: &mut dyn Write, err: &mut dyn Write| -> u8 {
        if !known {
            answer::record_asked(dirs, s, owner, err);
        }
        let what = match taken {
            Taken::Next => "its next prompt",
            Taken::Queued => "queued after the current turn",
        };
        let line = printable(&format!(
            "sent to {id} · {name} under {} · {what}",
            owner.name
        ));
        if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
            return EXIT_FAILED;
        }
        EXIT_OK
    };
    match result {
        Ok(taken) => sent(taken, out, err),
        Err(Failure::Copied(new_id)) => {
            control::save_owner(
                &dirs.state_file(),
                &new_id,
                &owner.name,
                AccountSource::Started,
                err,
            );
            fail(
                err,
                EXIT_FAILED,
                &format!(
                    "--resume started a copy {new_id} instead of sending to {name} ({id}); the \
                     copy is left as it is"
                ),
            )
        }
        Err(Failure::Untrusted) => fail(
            err,
            EXIT_FAILED,
            &format!(
                "{} has not trusted {}, so Claude Code asked to trust the folder; nothing was \
                 sent and nothing was answered. Start a session there once from tower (`n`, \
                 then `Ctrl+T` to trust the folder), then try again",
                owner.name,
                cwd.display()
            ),
        ),
        Err(Failure::Ended(end)) => {
            // Another Claude Code build (doc/0057): its message on the
            // screen, or a failure while the two builds are known to differ.
            let refused = send_other_build::refused_for_build(&end.rows);
            let session = target.build().map(str::to_owned);
            let installed = (refused || (end.exited_non_zero() && session.is_some()))
                .then(|| {
                    let versions = runner
                        .clone()
                        .with_timeout(host.scaled(builds::VERSION_TIMEOUT));
                    builds::installed(&versions, owner)
                })
                .flatten();
            let builds = Builds { session, installed };
            if !send_other_build::is_other_build(refused, &end, &builds) {
                return fail(
                    err,
                    EXIT_FAILED,
                    &format!(
                        "{name} ({id}): `claude --resume` ended before the session had the text: \
                         {}",
                        end.how
                    ),
                );
            }
            let typing = Typing {
                initial: s,
                owner,
                text: &args.text,
                builds: &builds,
            };
            match send_other_build::type_text(&typing, runner, host) {
                Ok(taken) => sent(taken, out, err),
                Err((code, text)) => fail(err, code, &text),
            }
        }
        Err(Failure::Other(text)) => fail(err, EXIT_FAILED, &format!("{name} ({id}): {text}")),
    }
}

/// Why the text was not confirmed.
enum Failure {
    /// A new row for the conversation, with this id.
    Copied(String),
    /// The trust dialog showed.
    Untrusted,
    /// The client ended first.
    Ended(ClientEnd),
    /// Anything else, for people.
    Other(String),
}

/// What [`Watch::confirm`] compares the session with.
struct Watch<'a> {
    initial: &'a Session,
    session_id: &'a str,
    ids: &'a HashSet<String>,
    owner: &'a Account,
    doing: Doing,
    /// The confirmation's bound, for the message.
    wait: Duration,
}

impl Watch<'_> {
    /// Watches the screen and the owner's listing until the session took the
    /// text, by `deadline`.
    fn confirm(
        &self,
        client: &mut Headless,
        runner: &CliRunner,
        deadline: Instant,
    ) -> Result<Taken, Failure> {
        let mut next_listing = Instant::now();
        let mut seen = String::from("nothing yet");
        loop {
            let rows = client.rows();
            if shows_trust_dialog(&rows) {
                return Err(Failure::Untrusted);
            }
            // A real turn may have started meanwhile (the background work
            // ended and Claude Code went on): then the text is queued.
            if self.doing != Doing::Idle && shows_queued(&rows) {
                return Ok(Taken::Queued);
            }
            if Instant::now() >= next_listing {
                if let Ok(listing) = runner.list_sessions(self.owner) {
                    if let Some(copy) = listing.sessions.iter().find(|r| {
                        r.session_id.as_deref() == Some(self.session_id)
                            && r.id.as_ref().is_some_and(|id| !self.ids.contains(id))
                    }) {
                        return Err(Failure::Copied(copy.id.clone().unwrap_or_default()));
                    }
                    if let Some(row) = listing.sessions.iter().find(|r| r.id == self.initial.id) {
                        seen = format!("listed as {}", row_state(row));
                        if self.moved_on(row) {
                            return Ok(Taken::Next);
                        }
                    }
                }
                next_listing = Instant::now() + LISTING_PAUSE;
            }
            if let Some(end) = client.end() {
                return Err(Failure::Ended(end));
            }
            if Instant::now() >= deadline {
                let wanted = if self.doing == Doing::Turn {
                    "no `Queued` showed on its screen"
                } else {
                    "it did not start a turn"
                };
                return Err(Failure::Other(format!(
                    "the text was not confirmed within {} s: {wanted} ({seen})",
                    self.wait.as_secs()
                )));
            }
            std::thread::sleep(headless::STEP);
        }
    }

    /// [`moved_on`] from the row the text was sent to.
    fn moved_on(&self, row: &Session) -> bool {
        moved_on(self.initial, self.doing, row)
    }
}

/// Whether `row` shows that the text started a turn, compared with
/// `initial`, the row when it was sent: for an idle session busy, waiting on
/// something, or another state; for one busy with background work, waiting
/// or another state (`done` to `working`), as it was busy already. Never for
/// a running turn, whose text queues.
pub(crate) fn moved_on(initial: &Session, doing: Doing, row: &Session) -> bool {
    let waiting = row.status == Some(Status::Waiting) || row.waiting_for.is_some();
    match doing {
        Doing::Idle => row.status == Some(Status::Busy) || waiting || row.state != initial.state,
        Doing::Background => waiting || row.state != initial.state,
        Doing::Turn => false,
    }
}

/// Whether Claude Code shows its trust dialog, or says it did not start
/// because the folder is not trusted.
fn shows_trust_dialog(rows: &[String]) -> bool {
    rows.iter().any(|r| {
        r.contains("Yes, I trust this folder")
            || r.contains("Quick safety check")
            || r.contains("this folder isn't trusted")
    })
}

/// Whether the session's prompt box is drawn: a rule from the first column to
/// the last, `──── <name> ─` above the box or a plain one below it.
fn shows_prompt_box(rows: &[String]) -> bool {
    rows.iter().any(|r| {
        r.starts_with('─') && r.ends_with('─') && r.chars().filter(|&c| c == '─').count() >= 4
    })
}

/// Whether a queued text shows under the running turn
/// (`⎿  Queued · ctrl+x ctrl+s to send now`).
fn shows_queued(rows: &[String]) -> bool {
    queued_rows(rows) > 0
}

/// How many queued texts show under the running turn: rows that start with
/// `Queued`, after blanks and a `⎿`.
pub(crate) fn queued_rows<S: AsRef<str>>(rows: &[S]) -> usize {
    rows.iter()
        .filter(|r| {
            r.as_ref()
                .trim_start()
                .trim_start_matches('⎿')
                .trim_start()
                .starts_with("Queued")
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(name: &str) -> Vec<String> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/permission")
            .join(name);
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn parses_the_text_either_way() {
        let a = parse_args(&["demo", "--text", "  hello  "])
            .unwrap()
            .unwrap();
        assert_eq!(a.text, "hello");
        let a = parse_args(&["demo", "--account", "alt", "--", "-v", "two words"])
            .unwrap()
            .unwrap();
        assert_eq!(a.text, "-v two words");
        assert_eq!(a.account.as_deref(), Some("alt"));
        let a = parse_args(&["--text=a\nb", "demo"]).unwrap().unwrap();
        assert_eq!(a.text, "a\nb");
        assert_eq!(parse_args(&["--help"]), Ok(None));
    }

    #[test]
    fn refuses_bad_arguments() {
        let big = "x".repeat(MAX_TEXT_BYTES + 1);
        for args in [
            &[][..],
            &["demo"],
            &["--text", "hi"],
            &["demo", "--text", "   "],
            &["demo", "--"],
            &["demo", "--", " "],
            &["demo", "--text", "a", "--", "b"],
            &["demo", "--text", "a", "--text", "b"],
            &["demo", "other", "--text", "a"],
            &["demo", "-v"],
            &["demo", "--text", "a\0b"],
            &["demo", "--text", big.as_str()],
        ] {
            assert!(parse_args(args).is_err(), "{args:?}");
        }
    }

    fn row(state: State, status: Status) -> Session {
        Session {
            id: Some("1a2b3c4d".to_owned()),
            state: Some(state),
            status: Some(status),
            ..Session::default()
        }
    }

    #[test]
    fn a_busy_row_outside_working_is_confirmed_like_an_idle_one() {
        let owner =
            Account::new("main", "claude", None, std::path::Path::new("/home/user")).unwrap();
        let ids = HashSet::new();
        let moved_from = |initial: &Session, doing: Doing, now: &Session| {
            Watch {
                initial,
                session_id: "1a2b3c4d-0000-4000-8000-000000000000",
                ids: &ids,
                owner: &owner,
                doing,
                wait: CONFIRM_WAIT,
            }
            .moved_on(now)
        };
        let working = row(State::Working, Status::Busy);
        let mut waiting = row(State::Blocked, Status::Waiting);
        waiting.waiting_for = Some(crate::listing::WaitingFor::PermissionPrompt);

        // Idle: busy at all is the text's turn.
        let idle = row(State::Done, Status::Idle);
        let moved = |now: &Session| moved_from(&idle, Doing::Idle, now);
        assert!(moved(&working) && moved(&row(State::Done, Status::Busy)));
        assert!(moved(&waiting) && !moved(&idle));

        // Busy only with background work (doc/0032): already busy, so only a
        // new state or a dialog says the text started a turn.
        let background = row(State::Done, Status::Busy);
        let moved = |now: &Session| moved_from(&background, Doing::Background, now);
        assert!(moved(&working) && moved(&waiting));
        assert!(!moved(&background));

        // A running turn: never by the listing; `Queued` on the screen.
        let moved = |now: &Session| moved_from(&working, Doing::Turn, now);
        assert!(!moved(&row(State::Done, Status::Idle)) && !moved(&working));
    }

    #[test]
    fn reads_the_trust_dialog_and_a_queued_text() {
        assert!(shows_trust_dialog(&lines("trust.txt")));
        assert!(!shows_trust_dialog(&lines("queued.txt")));
        assert!(shows_queued(&lines("queued.txt")));
        // 2.1.339: a text sent while only a background shell ran became the
        // next turn at once; nothing was queued.
        assert!(!shows_queued(&lines("bg-task-sent.txt")));
        assert!(shows_prompt_box(&lines("bg-task-sent.txt")));
        assert!(!shows_queued(&lines("bash-wide.txt")));
        assert!(shows_prompt_box(&lines("after-no.txt")));
        let sending = ["Sent your prompt to the background session (1a2b3c4d); opening it…"];
        assert!(!shows_prompt_box(&sending.map(str::to_owned)));
    }
}
