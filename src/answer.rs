//! `tower answer <id or name> (--option <n|yes|no> [--expect <text>] |
//! --show) [--account <name>]` (doc/0055): answers the permission prompt a
//! session waits on, as if the user had pressed the option's number in it,
//! or shows that prompt as JSON.
//!
//! 1. The session is found as `tower wake` and `tower open` find it
//!    ([`crate::wake::find`], [`crate::wake::owner`], one poll of every
//!    account). Its row must be live, `status: waiting`, `waitingFor:
//!    "permission prompt"`.
//! 2. `<owner command> attach <id>` runs in a headless PTY at the session's
//!    size ([`crate::headless`]); the dialog is read from the screen
//!    ([`crate::permission::parse`]) once it shows, the same twice in a row.
//! 3. Only an option labelled exactly `Yes` or `No` is pressed (doc/0016);
//!    `--expect` must be in the dialog's text. The screen is read again just
//!    before the key, which is the option's digit alone: never `Enter`, which
//!    takes whatever another client highlighted, never `Esc`.
//! 4. The answer is confirmed when the dialog leaves the screen and the
//!    owner's listing no longer shows `waitingFor`; then the PTY is closed
//!    and the session keeps running.
//!
//! Messages are one line on stderr; the exit codes are `control::EXIT_*`.

use std::ffi::OsStr;
use std::io::Write;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::app::one_line;
use crate::attach::printable;
use crate::cli::{self, CliRunner};
use crate::config::{Account, Config};
use crate::control::{self, EXIT_FAILED, EXIT_OK, EXIT_REFUSED, EXIT_STATE, EXIT_USAGE, Polled};
use crate::headless::{self, Headless};
use crate::listing::{Session, Status, WaitingFor};
use crate::merge::{EnvironReader, MergedSession};
use crate::paths::Dirs;
use crate::permission::{self, Dialog};
use crate::ptysize::TerminalReader;
use crate::sidecar::AccountSource;
use crate::wake;

/// The whole command, at most (doc/0055).
pub const TOTAL: Duration = Duration::from_secs(15);
/// How long the dialog may take to show after the attach.
pub const DIALOG_WAIT: Duration = Duration::from_secs(5);
/// How long the dialog may take to leave the screen after the key.
pub const LEAVE_WAIT: Duration = Duration::from_secs(3);
/// How long the listing may take to drop `waitingFor` after that.
pub const LISTING_WAIT: Duration = Duration::from_secs(5);
/// The pause between two listings while confirming.
const LISTING_PAUSE: Duration = Duration::from_millis(200);
/// How long one listing may take.
pub const LISTING_TIMEOUT: Duration = Duration::from_secs(5);

/// The option `--option` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// Its number.
    Number(u32),
    /// The option labelled exactly `Yes`.
    Yes,
    /// The option labelled exactly `No`.
    No,
}

/// What `tower answer` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// `--option`, with `--expect` when given.
    Press { pick: Pick, expect: Option<String> },
    /// `--show`.
    Show,
}

/// The arguments of `tower answer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerArgs {
    /// The session: its short id, its `sessionId` or its exact name.
    pub session: String,
    /// `--account`: the account for a session whose owner is unknown.
    pub account: Option<String>,
    /// What to do.
    pub action: Action,
}

/// The usage of `tower answer` (`tower answer --help`).
pub const USAGE: &str = "\
Usage: tower answer <id or name> --option <n|yes|no> [--expect <text>] [--account <name>]
       tower answer <id or name> --show [--account <name>]

Answer the permission prompt a session waits on, as if you had pressed the
option's number in it, or show that prompt. The session is its short id (as
`tower status --json` and `claude agents` show it), its sessionId, or its exact
name, across every account tower polls.

Tower attaches with the command of the account that owns the session, in a
terminal of the session's own size that nobody sees, reads the prompt from the
screen and presses the option's digit alone (never Enter or Esc). It waits
until the prompt has left the screen and the session list no longer shows it,
then detaches; the session keeps running.

Options:
  --option <n|yes|no>  The option to press: its number, or yes / no for the
                       option labelled exactly Yes or No. Only those two are
                       ever pressed: the others write a permission rule or
                       change the session's permission mode
  --expect <text>      Press only when the prompt shows this text (the command,
                       the file). Whitespace does not count, as long paths
                       wrap mid-word
  --show               Press nothing: print the prompt as JSON, with its text,
                       its question and its options, each with whether tower
                       would press it
  --account <name>     The account of a session whose owner tower does not know
  -h, --help           Print this help

It does not run inside a Claude Code session (CLAUDECODE set), so that no agent
answers another session's prompts.

Exit codes: 0 answered (or shown), 1 failed (the attach failed, or the answer
could not be confirmed), 2 bad arguments or config, 4 refused (not found,
several sessions with the name, owner unknown or another account, inside a
Claude Code session), 5 no permission prompt waiting, an option that is not
shown or not Yes or No, or a prompt without the --expect text.
";

/// Parses the arguments after `answer`; `Ok(None)` for `--help`.
pub fn parse_args(rest: &[&str]) -> Result<Option<AnswerArgs>, String> {
    let mut session: Option<String> = None;
    let (mut account, mut option, mut expect) = (None, None, None);
    let mut show = false;
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        match *arg {
            "--help" | "-h" => return Ok(None),
            "--show" if !show => show = true,
            "--show" => return Err("`--show` given twice".to_owned()),
            other => {
                let flags = ["--account", "--option", "--expect"];
                match crate::args::option_value(other, &flags, &mut iter) {
                    Some(found) => {
                        let (flag, value) = found?;
                        let slot = match flag {
                            "--account" => &mut account,
                            "--option" => &mut option,
                            _ => &mut expect,
                        };
                        crate::args::set_once(slot, flag, value)?;
                    }
                    None if other.starts_with('-') => {
                        return Err(format!("unknown option `{other}` for `answer`"));
                    }
                    None if session.is_some() => {
                        return Err(format!(
                            "unexpected argument `{other}` for `answer`; it takes one session"
                        ));
                    }
                    None => session = Some(other.to_owned()),
                }
            }
        }
    }
    if account.as_deref().is_some_and(|a| a.trim().is_empty()) {
        return Err("`--account` needs an account name".to_owned());
    }
    let action = match (option, show) {
        (Some(_), true) => return Err("give either `--option` or `--show`, not both".to_owned()),
        (None, false) => {
            return Err("`answer` needs `--option <n|yes|no>` or `--show`".to_owned());
        }
        (None, true) if expect.is_some() => {
            return Err("`--expect` goes with `--option`".to_owned());
        }
        (None, true) => Action::Show,
        (Some(value), false) => {
            if expect
                .as_deref()
                .is_some_and(|e| permission::compact(e).is_empty())
            {
                return Err("`--expect` needs a text".to_owned());
            }
            Action::Press {
                pick: parse_pick(&value)?,
                expect,
            }
        }
    };
    let session = session
        .filter(|s| !s.trim().is_empty())
        .ok_or("`answer` needs a session: its short id or its name")?;
    Ok(Some(AnswerArgs {
        session,
        account,
        action,
    }))
}

/// `--option`'s value: a number from 1, or `yes` / `no` in any case.
fn parse_pick(value: &str) -> Result<Pick, String> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("yes") {
        return Ok(Pick::Yes);
    }
    if value.eq_ignore_ascii_case("no") {
        return Ok(Pick::No);
    }
    match value.parse::<u32>() {
        Ok(n) if n >= 1 => Ok(Pick::Number(n)),
        _ => Err(format!(
            "`--option` takes an option's number, `yes` or `no`, not `{value}`"
        )),
    }
}

/// The refusal inside a Claude Code session (doc/0055): `Some(line)` when
/// `claudecode`, the value of `CLAUDECODE`, is set and not empty.
pub fn inside_claude_code(claudecode: Option<&OsStr>, command: &str) -> Option<String> {
    claudecode.filter(|v| !v.is_empty()).map(|_| {
        format!(
            "`tower {command}` does not run inside a Claude Code session (CLAUDECODE is set); \
             run it from your own terminal"
        )
    })
}

/// Writes the one stderr line of a non-zero exit and returns `code`.
pub(crate) fn fail(err: &mut dyn Write, code: u8, text: &str) -> u8 {
    let _ = writeln!(err, "tower: {}", one_line(&printable(text)));
    code
}

/// What the OS gives the two commands: the reads behind the ownership
/// evidence and the session's terminal size, and `PATH`.
pub struct Host<'a> {
    /// `/proc/<pid>/environ` and friends (doc/0017).
    pub environ: &'a dyn EnvironReader,
    /// The session terminal's size (doc/0025).
    pub terminal: &'a dyn TerminalReader,
    /// The value of `PATH`, to check the owner's command.
    pub path: Option<&'a OsStr>,
    /// How many times the usual bounds the command waits: 1, except in the
    /// tests of a debug build ([`test_patience`]).
    pub patience: u32,
}

impl Host<'_> {
    /// `bound` times [`Host::patience`].
    pub fn scaled(&self, bound: Duration) -> Duration {
        bound * self.patience.max(1)
    }
}

/// The variable a test sets to make `tower answer` and `tower send` wait
/// longer, so that a machine that stalls for seconds (a slow CI runner, or a
/// disk still writing out a fresh build) does not fail them. Only a debug
/// build reads it ([`test_patience`]).
pub const PATIENCE_VAR: &str = "TOWER_TEST_PATIENCE";

/// The patience `value` (the value of [`PATIENCE_VAR`]) asks for: a whole
/// number from 1 to 20, else 1. `main` passes the variable only in a debug
/// build, so a release build always waits the usual bounds.
pub fn test_patience(value: Option<&OsStr>) -> u32 {
    value
        .and_then(OsStr::to_str)
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|n| (1..=20).contains(n))
        .unwrap_or(1)
}

/// The session `target` names and the account whose command works on it,
/// found as `tower wake` and `tower open` find them (doc/0055).
pub(crate) struct Target {
    /// The listings.
    pub(crate) polled: Polled,
    /// The row's index in `polled.merged.sessions`.
    pub(crate) index: usize,
}

impl Target {
    pub(crate) fn row(&self) -> &MergedSession {
        &self.polled.merged.sessions[self.index]
    }
}

/// Polls every account and finds `target`: refused (4) when it is not found,
/// several rows have the name, or it is interactive or without a short id;
/// failed (1) when no account could be listed. `command` names the tower
/// command in messages.
pub(crate) fn find_target(
    dirs: &Dirs,
    config: &Config,
    target: &str,
    runner: &CliRunner,
    host: &Host<'_>,
    command: &str,
) -> Result<Target, (u8, String)> {
    let polled = control::poll_merged(dirs, config, runner, host.environ);
    let merged = &polled.merged;
    if merged.errors.len() == config.accounts.len() {
        let why: Vec<String> = merged
            .errors
            .iter()
            .map(|e| format!("{}: {}", e.account, e.error))
            .collect();
        return Err((
            EXIT_FAILED,
            format!("no account could be listed ({})", why.join("; ")),
        ));
    }
    let found = wake::find(&merged.sessions, target).map_err(|e| {
        (
            EXIT_REFUSED,
            format!("{e}{}", control::unlisted(config, merged, host.path)),
        )
    })?;
    let name = found.session.display_name();
    if found.session.is_interactive() {
        return Err((
            EXIT_REFUSED,
            format!(
                "{name} runs in another terminal; `tower {command}` works on background sessions only"
            ),
        ));
    }
    if found.session.id.is_none() {
        return Err((
            EXIT_REFUSED,
            format!("{name} has no short id; `tower {command}` cannot reach it"),
        ));
    }
    let index = merged
        .sessions
        .iter()
        .position(|m| std::ptr::eq(m, found))
        .expect("the row is one of the merged rows");
    Ok(Target { polled, index })
}

/// The owner rule of `tower wake` (doc/0044), and the owner's command on
/// `PATH` (doc/0053): the account and whether it was the known owner.
pub(crate) fn owner_of<'a>(
    config: &'a Config,
    m: &MergedSession,
    account: Option<&'a Account>,
    host: &Host<'_>,
    command: &str,
) -> Result<(&'a Account, bool), (u8, String)> {
    let (owner, known) = wake::owner(config, m, account, &format!("`tower {command}`"))
        .map_err(|e| (EXIT_REFUSED, e))?;
    if let Some(program) = control::missing_program(owner, host.path) {
        return Err((EXIT_USAGE, control::not_on_path(&owner.name, program)));
    }
    Ok((owner, known))
}

/// `state/status[/waitingFor]` of a row, for messages.
pub(crate) fn row_state(s: &Session) -> String {
    let state = s.state.as_ref().map_or("?", |v| v.as_str());
    let status = s.status.as_ref().map_or("no process", |v| v.as_str());
    match &s.waiting_for {
        Some(w) => format!("{state}/{status}/{}", w.as_str()),
        None => format!("{state}/{status}"),
    }
}

/// The JSON of `--show`, in the naming style of `tower status --json`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Shown<'a> {
    id: &'a str,
    session_id: Option<&'a str>,
    name: &'a str,
    account: &'a str,
    lines: &'a [String],
    question: &'a str,
    options: Vec<ShownOption<'a>>,
    cut_off: bool,
}

#[derive(Debug, Serialize)]
struct ShownOption<'a> {
    number: u32,
    label: &'a str,
    pressable: bool,
}

/// `tower answer` (doc/0055). See the module docs.
pub fn answer(
    dirs: &Dirs,
    config: &Config,
    args: &AnswerArgs,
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
    let target = match find_target(dirs, config, &args.session, runner, host, "answer") {
        Ok(t) => t,
        Err((code, text)) => return fail(err, code, &text),
    };
    let m = target.row();
    let s = &m.session;
    let name = s.display_name();
    let id = s.id.clone().expect("find_target checked the id");
    let waiting = s.has_live_process()
        && s.status == Some(Status::Waiting)
        && s.waiting_for == Some(WaitingFor::PermissionPrompt);
    if !waiting {
        return fail(
            err,
            EXIT_STATE,
            &format!("no permission prompt waiting ({})", row_state(s)),
        );
    }
    let (owner, known) = match owner_of(config, m, account, host, "answer") {
        Ok(o) => o,
        Err((code, text)) => return fail(err, code, &text),
    };
    let size = headless::session_size(host.terminal, s.pid);
    let mut client = match Headless::start(cli::attach_command(owner, &id), size, false) {
        Ok(c) => c,
        Err(e) => return fail(err, EXIT_FAILED, &format!("cannot open a terminal: {e}")),
    };
    let result = answer_on_screen(
        &mut client,
        args,
        s,
        owner,
        size,
        (deadline, host),
        runner,
        out,
    );
    client.close();
    match result {
        Ok(pressed) => {
            if pressed && !known {
                record_asked(dirs, s, owner, err);
            }
            EXIT_OK
        }
        Err((code, text)) => fail(err, code, &format!("{name} ({id}): {text}")),
    }
}

/// Records `owner` as the `asked` owner of `s` (doc/0003), as `tower open`
/// does for `--account`.
pub(crate) fn record_asked(dirs: &Dirs, s: &Session, owner: &Account, err: &mut dyn Write) {
    if let Some(key) = s.key() {
        control::save_owner(
            &dirs.state_file(),
            key,
            &owner.name,
            AccountSource::Asked,
            err,
        );
    }
}

/// The part with the client open: reads the dialog, shows it or presses the
/// key and confirms. `Ok(true)` when a key was pressed.
#[allow(clippy::too_many_arguments)]
fn answer_on_screen(
    client: &mut Headless,
    args: &AnswerArgs,
    s: &Session,
    owner: &Account,
    size: (u16, u16),
    (deadline, host): (Instant, &Host<'_>),
    runner: &CliRunner,
    out: &mut dyn Write,
) -> Result<bool, (u8, String)> {
    let id = s.id.as_deref().unwrap_or_default();
    let name = s.display_name();
    let dialog = read_dialog(client, deadline, host.scaled(DIALOG_WAIT))?;
    let (pick, expect) = match &args.action {
        Action::Show => {
            let shown = Shown {
                id,
                session_id: s.session_id.as_deref(),
                name: &name,
                account: &owner.name,
                lines: &dialog.lines,
                question: &dialog.question,
                options: dialog
                    .options
                    .iter()
                    .map(|c| ShownOption {
                        number: c.number,
                        label: &c.label,
                        pressable: c.pressable(),
                    })
                    .collect(),
                cut_off: dialog.cut_off(),
            };
            let mut text = serde_json::to_string_pretty(&shown).expect("always serialises");
            text.push('\n');
            out.write_all(text.as_bytes())
                .and_then(|()| out.flush())
                .map_err(|e| (EXIT_FAILED, format!("cannot write the prompt: {e}")))?;
            return Ok(false);
        }
        Action::Press { pick, expect } => (*pick, expect.as_deref()),
    };
    let choice = chosen(&dialog, pick)?;
    if let Some(expected) = expect
        && !dialog.shows(expected)
    {
        let mut text = format!("the prompt does not show `{expected}`");
        if dialog.cut_off() {
            text.push_str(&format!(
                "; its top is cut off at the session's size ({} x {}), so part of it cannot \
                 be read",
                size.1, size.0
            ));
        }
        return Err((EXIT_STATE, text));
    }
    // Once more right before the key: the same dialog, the same option.
    if permission::parse(&client.rows()).as_ref() != Some(&dialog) {
        return Err((
            EXIT_STATE,
            "the prompt changed before tower pressed a key; nothing was pressed".to_owned(),
        ));
    }
    client.send(choice.number.to_string().as_bytes());
    let pressed = format!("{}. {}", choice.number, choice.label);

    let left = headless::wait_for(
        deadline.min(Instant::now() + host.scaled(LEAVE_WAIT)),
        || (permission::parse(&client.rows()).as_ref() != Some(&dialog)).then_some(()),
    );
    if left.is_none() {
        return Err((
            EXIT_FAILED,
            format!("pressed {pressed}, but the prompt is still on the screen"),
        ));
    }
    let listed = headless::wait_for(
        deadline.min(Instant::now() + host.scaled(LISTING_WAIT)),
        || {
            let answered = match runner.list_sessions(owner) {
                Ok(listing) => listing
                    .sessions
                    .iter()
                    .find(|r| r.id.as_deref() == Some(id))
                    .is_some_and(|r| {
                        r.waiting_for.is_none()
                        // A next prompt that already waits on the screen.
                        || (r.waiting_for == Some(WaitingFor::PermissionPrompt)
                            && permission::parse(&client.rows())
                                .is_some_and(|d| d != dialog))
                    }),
                Err(_) => false,
            };
            if !answered {
                std::thread::sleep(LISTING_PAUSE);
            }
            answered.then_some(())
        },
    );
    if listed.is_none() {
        return Err((
            EXIT_FAILED,
            format!(
                "pressed {pressed} and the prompt left the screen, but the session list still \
                 shows it waiting"
            ),
        ));
    }
    let line = printable(&format!("answered {id} · {name}: {pressed}"));
    writeln!(out, "{line}")
        .and_then(|()| out.flush())
        .map_err(|e| (EXIT_FAILED, format!("answered, but cannot say so: {e}")))?;
    Ok(true)
}

/// The dialog once it shows the same twice in a row, within `wait` and by
/// `deadline`.
fn read_dialog(
    client: &mut Headless,
    deadline: Instant,
    wait: Duration,
) -> Result<Dialog, (u8, String)> {
    let mut last: Option<Dialog> = None;
    let mut ended = None;
    let found = headless::wait_for(deadline.min(Instant::now() + wait), || {
        let rows = client.rows();
        if let Some(event) = client.ended() {
            ended = Some(headless::ending(event, &rows));
            return Some(None);
        }
        let now = permission::parse(&rows);
        if now.is_some() && now == last {
            return Some(now);
        }
        last = now;
        None
    });
    if let Some(how) = ended {
        return Err((EXIT_FAILED, format!("`claude attach` ended: {how}")));
    }
    found.flatten().ok_or_else(|| {
        (
            EXIT_FAILED,
            format!(
                "no permission prompt showed on its screen within {} s",
                wait.as_secs()
            ),
        )
    })
}

/// The option `pick` names in `dialog`, if tower may press it.
fn chosen(dialog: &Dialog, pick: Pick) -> Result<&permission::Choice, (u8, String)> {
    let numbers = || {
        let last = dialog.options.len();
        format!("the prompt shows options 1 to {last}")
    };
    let choice = match pick {
        Pick::Number(n) => dialog
            .option(n)
            .ok_or_else(|| (EXIT_STATE, format!("there is no option {n}; {}", numbers())))?,
        Pick::Yes | Pick::No => {
            let label = if pick == Pick::Yes { "Yes" } else { "No" };
            dialog.labelled(label).ok_or_else(|| {
                (
                    EXIT_STATE,
                    format!("no option is labelled exactly \"{label}\"; {}", numbers()),
                )
            })?
        }
    };
    if !choice.pressable() {
        return Err((
            EXIT_STATE,
            format!(
                "option {} is \"{}\"; tower answers only Yes or No (0016)",
                choice.number,
                shortened(&choice.label)
            ),
        ));
    }
    if choice.number > 9 {
        return Err((
            EXIT_STATE,
            format!("option {} cannot be chosen with one key", choice.number),
        ));
    }
    Ok(choice)
}

/// `label` cut to about 40 characters, with `…`.
fn shortened(label: &str) -> String {
    const MAX: usize = 40;
    if label.chars().count() <= MAX {
        return label.to_owned();
    }
    let cut: String = label.chars().take(MAX).collect();
    format!("{} …", cut.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Result<Option<AnswerArgs>, String> {
        parse_args(args)
    }

    #[test]
    fn parses_the_options() {
        let a = parsed(&["1a2b3c4d", "--option", "YES", "--expect", "touch a"])
            .unwrap()
            .unwrap();
        assert_eq!(a.session, "1a2b3c4d");
        assert_eq!(
            a.action,
            Action::Press {
                pick: Pick::Yes,
                expect: Some("touch a".to_owned())
            }
        );
        let a = parsed(&["--option=no", "demo"]).unwrap().unwrap();
        assert_eq!(
            a.action,
            Action::Press {
                pick: Pick::No,
                expect: None
            }
        );
        let a = parsed(&["demo", "--option", "3", "--account", "alt"])
            .unwrap()
            .unwrap();
        assert_eq!(a.account.as_deref(), Some("alt"));
        assert!(matches!(
            a.action,
            Action::Press {
                pick: Pick::Number(3),
                ..
            }
        ));
        let a = parsed(&["demo", "--show"]).unwrap().unwrap();
        assert_eq!(a.action, Action::Show);
        assert_eq!(parsed(&["--help"]), Ok(None));
        assert_eq!(parsed(&["demo", "-h"]), Ok(None));
    }

    #[test]
    fn refuses_bad_arguments() {
        for args in [
            &[][..],
            &["demo"],
            &["--option", "1"],
            &["demo", "--option", "0"],
            &["demo", "--option", "maybe"],
            &["demo", "--option"],
            &["demo", "--option", "1", "--show"],
            &["demo", "--show", "--expect", "x"],
            &["demo", "--option", "1", "--expect", "  "],
            &["demo", "--option", "1", "--option", "2"],
            &["demo", "--show", "--show"],
            &["demo", "other", "--show"],
            &["demo", "--show", "--account", ""],
            &["demo", "--show", "--force"],
        ] {
            assert!(parsed(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn patience_is_a_small_whole_number_or_one() {
        assert_eq!(test_patience(None), 1);
        assert_eq!(test_patience(Some(OsStr::new("4"))), 4);
        for odd in ["", "0", "21", "-2", "1.5", "lots"] {
            assert_eq!(test_patience(Some(OsStr::new(odd))), 1, "{odd}");
        }
        let host = Host {
            environ: &crate::merge::NoProcessInfo,
            terminal: &crate::merge::NoProcessInfo,
            path: None,
            patience: 3,
        };
        assert_eq!(host.scaled(LEAVE_WAIT), Duration::from_secs(9));
    }

    #[test]
    fn refuses_inside_claude_code_only_when_set() {
        assert!(inside_claude_code(Some(OsStr::new("1")), "answer").is_some());
        assert!(inside_claude_code(Some(OsStr::new("")), "answer").is_none());
        assert!(inside_claude_code(None, "send").is_none());
    }

    fn dialog(labels: &[&str]) -> Dialog {
        Dialog {
            lines: vec!["Do you want to proceed?".to_owned()],
            question: "Do you want to proceed?".to_owned(),
            options: labels
                .iter()
                .zip(1..)
                .map(|(l, n)| permission::Choice {
                    number: n,
                    label: (*l).to_owned(),
                })
                .collect(),
            more_lines: None,
            top_rule: true,
        }
    }

    #[test]
    fn picks_only_yes_or_no() {
        let bash = dialog(&[
            "Yes",
            "Yes, and always allow access to ~/workspace/demo from this project",
            "Yes, and switch to auto mode",
            "No",
        ]);
        let write = dialog(&["Yes", "Yes, and switch to accept edits", "No"]);
        assert_eq!(chosen(&bash, Pick::Yes).unwrap().number, 1);
        assert_eq!(chosen(&bash, Pick::No).unwrap().number, 4);
        assert_eq!(chosen(&write, Pick::No).unwrap().number, 3);
        assert_eq!(chosen(&bash, Pick::Number(4)).unwrap().label, "No");
        let (code, text) = chosen(&bash, Pick::Number(2)).unwrap_err();
        assert_eq!(code, EXIT_STATE);
        assert!(
            text.starts_with("option 2 is \"Yes, and always allow access to ~/worksp …\""),
            "{text}"
        );
        assert!(
            text.ends_with("tower answers only Yes or No (0016)"),
            "{text}"
        );
        let (code, text) = chosen(&write, Pick::Number(4)).unwrap_err();
        assert_eq!(code, EXIT_STATE);
        assert!(text.contains("there is no option 4"), "{text}");
        let odd = dialog(&["Allow", "Deny"]);
        assert!(chosen(&odd, Pick::Yes).is_err());
    }
}
