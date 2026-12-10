//! `tower answer` and `tower send` (doc/0055), as the real binary against a
//! fake `claude`:
//!
//! - its `agents --json --all` prints a state file, and its `--version`
//!   `2.1.340 (Claude Code)`;
//! - its `attach <id>` draws a sanitized capture of the permission dialog
//!   (`tests/fixtures/permission/`), reads keys from its terminal in raw mode,
//!   records them, and on a digit replaces the state file and clears the
//!   dialog;
//! - its `--resume <sessionId> [--bg] -- <text>` records its arguments and
//!   replaces the state file; without `--bg` it draws a screen when one is
//!   set (a queued text, the trust dialog) and stays, as the real one turns
//!   into an attach. When a message is set, it prints that instead and exits
//!   1, as the real one refuses a session that runs another Claude Code build
//!   (doc/0057).
//! - With screens set for a paste, `attach` is a prompt box
//!   (`tests/fixtures/send/`): after a whole bracketed paste it draws the box
//!   holding text, and on `CR` after that it replaces the state file and
//!   draws the box after `Enter`. Digits are then text, not answers.
//!
//! Nothing here starts a real `claude`. The session rows have a pid no Linux
//! reaches, so the session's size falls back to 50 × 200. Every run has a
//! clean environment without `CLAUDECODE`, except the test of that refusal.
//!
//! The fakes write the state file atomically (a copy, then a rename), so a
//! listing never reads half of it. Every run sets `TOWER_TEST_PATIENCE` to
//! [`PATIENCE`]: the fakes create files on every call, and on a machine whose
//! disk is still writing out a fresh build such a call was seen to stall for
//! seconds, past the 5 s listing timeout and the 3 s the dialog has to leave
//! the screen. The two tests that wait for a bound to pass take that much
//! longer.

#[path = "support/fake_claude.rs"]
mod fake_claude;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use fake_claude::{Fake, fixture_path, lock};
use serde_json::Value;

const ID: &str = "1a2b3c4d";
const SID: &str = "1a2b3c4d-0000-4000-8000-000000000000";
const NAME: &str = "touch-demo-one";
/// How many times its usual bounds tower waits here.
const PATIENCE: &str = "4";

/// A live row: `status`, `state` and an optional `waitingFor`.
fn live(status: &str, state: &str, waiting_for: Option<&str>) -> Option<String> {
    let waiting = waiting_for
        .map(|w| format!("\"waitingFor\": \"{w}\", "))
        .unwrap_or_default();
    Some(format!(
        "\"pid\": 4194304, \"status\": \"{status}\", {waiting}\"state\": \"{state}\", "
    ))
}

/// The session's row; `process` from [`live`], `None` for no live process.
fn row(id: &str, name: &str, cwd: &Path, process: Option<String>) -> String {
    let process = process.unwrap_or_else(|| "\"state\": \"done\", ".to_owned());
    let sid = if id == ID {
        SID.to_owned()
    } else {
        format!("{id}-0000-4000-8000-000000000000")
    };
    format!(
        "{{{process}\"id\": \"{id}\", \"cwd\": \"{}\", \"kind\": \"background\", \
         \"startedAt\": 1790000100000, \"sessionId\": \"{sid}\", \"name\": \"{name}\"}}",
        cwd.display()
    )
}

fn waiting(cwd: &Path) -> String {
    row(
        ID,
        NAME,
        cwd,
        live("waiting", "blocked", Some("permission prompt")),
    )
}

/// A temp home with one account, `main` (`claude`), the fake on `PATH`, and
/// a session folder.
struct Rig {
    home: tempfile::TempDir,
    work: tempfile::TempDir,
    fake: Fake,
}

impl Rig {
    fn new() -> Rig {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let t = home.path().display().to_string();
        let body = format!(
            r#"T='{t}'
case "$1" in
  --version) echo '2.1.340 (Claude Code)' ;;
  agents) cat "$T/state.json" ;;
  attach)
    stty raw -echo 2>/dev/null
    printf '\033[?1049h\033[H\033[2J'
    sed 's/$/\r/' "$T/screen.ansi"
    E=$(printf '\033')
    R=$(printf '\r')
    pasted=
    while :; do
      k=$(dd bs=1 count=1 2>/dev/null)
      [ -z "$k" ] && exit 0
      printf '%s' "$k" >> "$T/keys"
      if [ -f "$T/pasted.ansi" ]; then
        if [ -n "$pasted" ] && [ "$k" = "$R" ]; then
          [ -f "$T/after.json" ] && cp "$T/after.json" "$T/state.json.$$" && mv "$T/state.json.$$" "$T/state.json"
          printf '\033[H\033[2J'
          sed 's/$/\r/' "$T/entered.ansi"
        fi
        case "$(cat "$T/keys")" in
          *"$E[201~")
            pasted=1
            printf '\033[H\033[2J'
            sed 's/$/\r/' "$T/pasted.ansi" ;;
        esac
        continue
      fi
      case "$k" in
        [0-9])
          [ -f "$T/after.json" ] && cp "$T/after.json" "$T/state.json.$$" && mv "$T/state.json.$$" "$T/state.json"
          printf '\033[H\033[2J  Running the command\r\n' ;;
      esac
    done ;;
  --resume)
    printf '%s\0' "$@" > "$T/resume.argv"
    pwd -P > "$T/resume.cwd"
    if [ "$3" = "--bg" ]; then
      cp "$T/after.json" "$T/state.json.$$" && mv "$T/state.json.$$" "$T/state.json"
      echo "backgrounded · {ID} · {NAME}"
      echo "note: woke session {ID} with its saved options (--name, --model)." >&2
      exit 0
    fi
    if [ -f "$T/resume-says" ]; then
      cat "$T/resume-says"
      exit 1
    fi
    stty raw -echo 2>/dev/null
    if [ -f "$T/resume.ansi" ]; then
      printf '\033[?1049h\033[H\033[2J'
      sed 's/$/\r/' "$T/resume.ansi"
    fi
    [ -f "$T/after.json" ] && cp "$T/after.json" "$T/state.json.$$" && mv "$T/state.json.$$" "$T/state.json"
    while :; do
      k=$(dd bs=1 count=1 2>/dev/null)
      [ -z "$k" ] && exit 0
      printf '%s' "$k" >> "$T/keys"
    done ;;
esac"#
        );
        let fake = {
            let _guard = lock();
            Fake::new("claude", &body)
        };
        let rig = Rig { home, work, fake };
        std::fs::create_dir_all(rig.config_dir()).unwrap();
        std::fs::write(
            rig.config_dir().join("config.toml"),
            "default_account = \"main\"\n[[accounts]]\nname = \"main\"\ncommand = \"claude\"\n",
        )
        .unwrap();
        rig.state(&[]);
        rig
    }

    fn config_dir(&self) -> PathBuf {
        self.home.path().join(".config/watchtower")
    }

    fn cwd(&self) -> &Path {
        self.work.path()
    }

    fn state(&self, rows: &[String]) {
        let text = format!("[{}]", rows.join(","));
        std::fs::write(self.home.path().join("state.json"), text).unwrap();
    }

    fn after(&self, rows: &[String]) {
        let text = format!("[{}]", rows.join(","));
        std::fs::write(self.home.path().join("after.json"), text).unwrap();
    }

    /// The screen `attach` draws.
    fn screen(&self, fixture: &str) {
        std::fs::copy(
            fixture_path(&format!("permission/{fixture}")),
            self.home.path().join("screen.ansi"),
        )
        .unwrap();
    }

    /// The screen `attach` draws, from `tests/fixtures/send/`.
    fn send_screen(&self, fixture: &str) {
        self.screen(&format!("../send/{fixture}"));
    }

    /// Makes `attach` a prompt box that takes a paste: it draws `pasted`
    /// after a whole bracketed paste, then `entered` on `CR`.
    fn paste_screens(&self, pasted: &str, entered: &str) {
        for (fixture, file) in [(pasted, "pasted.ansi"), (entered, "entered.ansi")] {
            std::fs::copy(
                fixture_path(&format!("send/{fixture}")),
                self.home.path().join(file),
            )
            .unwrap();
        }
    }

    /// What `--resume` without `--bg` prints before it exits 1.
    fn resume_says(&self, text: &str) {
        std::fs::write(self.home.path().join("resume-says"), text).unwrap();
    }

    /// The screen `--resume` without `--bg` draws.
    fn resume_screen(&self, fixture: &str) {
        std::fs::copy(
            fixture_path(&format!("permission/{fixture}")),
            self.home.path().join("resume.ansi"),
        )
        .unwrap();
    }

    fn keys(&self) -> String {
        std::fs::read_to_string(self.home.path().join("keys")).unwrap_or_default()
    }

    fn run_with(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let path = format!("{}:/usr/bin:/bin", self.fake.dir.path().display());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tower"));
        cmd.args(args)
            .env_clear()
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join(".config"))
            .env("PATH", path)
            .env("TOWER_TEST_PATIENCE", PATIENCE)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert!(
            leftovers(self.fake.dir.path()).is_empty(),
            "a fake client outlived tower"
        );
        out
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with(args, &[])
    }

    /// Every call's arguments, in order.
    fn calls(&self) -> Vec<Vec<String>> {
        self.fake.all_argv()
    }

    /// The arguments and folder of the `--resume` call, recorded apart from
    /// the listings that run beside it.
    fn resume(&self) -> (Vec<String>, PathBuf) {
        let argv = std::fs::read(self.home.path().join("resume.argv")).expect("--resume ran");
        let mut args: Vec<String> = String::from_utf8(argv)
            .unwrap()
            .split('\0')
            .map(str::to_owned)
            .collect();
        assert_eq!(args.pop().as_deref(), Some(""));
        let cwd = std::fs::read_to_string(self.home.path().join("resume.cwd")).unwrap();
        (args, PathBuf::from(cwd.trim_end()))
    }
}

/// Processes whose command line names `dir`: a fake client left running.
fn leftovers(dir: &Path) -> Vec<String> {
    let needle = dir.display().to_string();
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let text = String::from_utf8_lossy(&cmdline).replace('\0', " ");
        if text.contains(&needle) {
            found.push(text);
        }
    }
    found
}

fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).unwrap()
}

/// The one stderr line of a non-zero exit, with nothing on stdout.
fn refusal(out: &Output, code: i32) -> String {
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    let err = String::from_utf8(out.stderr.clone()).unwrap();
    assert_eq!(err.lines().count(), 1, "one line: {err}");
    assert!(err.starts_with("tower: "), "{err}");
    err
}

fn success(out: &Output) -> String {
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    stdout(out)
}

// ---- discovery ---------------------------------------------------------------

#[test]
fn help_lists_both_commands_and_their_usages() {
    let rig = Rig::new();
    let help = success(&rig.run(&["--help"]));
    for (word, what) in [
        ("answer ", "Answer a session's permission prompt"),
        ("send ", "Send a session its next prompt"),
    ] {
        let line = help
            .lines()
            .find(|l| l.starts_with(&format!("  {word}")))
            .unwrap_or_else(|| panic!("{word} under Commands: {help}"));
        assert!(line.contains(what), "{line}");
        // One line: the next command follows at once.
        let next = help
            .lines()
            .skip_while(|l| !l.starts_with(&format!("  {word}")))
            .nth(1)
            .unwrap();
        assert!(!next.starts_with("               "), "{next}");
    }
    assert!(help.contains("tower answer <id or name> (--option <n|yes|no>"));
    assert!(
        help.contains("tower send <id or name> [--account <name>] (--text <text> | -- <text>)")
    );

    let usage = success(&rig.run(&["answer", "--help"]));
    assert!(
        usage.starts_with("Usage: tower answer <id or name>"),
        "{usage}"
    );
    assert!(usage.contains("--expect <text>") && usage.contains("--show"));
    let usage = success(&rig.run(&["send", "demo", "-h"]));
    assert!(
        usage.starts_with("Usage: tower send <id or name>"),
        "{usage}"
    );
    assert!(rig.calls().is_empty());
}

#[test]
fn status_lists_both_features() {
    let rig = Rig::new();
    let out = success(&rig.run(&["status", "--json"]));
    let report: Value = serde_json::from_str(&out).unwrap();
    let features: Vec<&str> = report["features"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(
        features.contains(&"answer")
            && features.contains(&"send")
            && features.contains(&"answer-question"),
        "{features:?}"
    );
}

// ---- refusals before anything runs -------------------------------------------

#[test]
fn argument_errors_exit_2_with_one_line() {
    let rig = Rig::new();
    for (args, command) in [
        (&["answer", "demo"][..], "answer"),
        (&["answer", "demo", "--option", "maybe"], "answer"),
        (&["answer", "demo", "--option", "1", "--show"], "answer"),
        (&["answer", "demo", "--show", "--expect", "x"], "answer"),
        (&["answer", "demo", "--choose", "0"], "answer"),
        (
            &["answer", "demo", "--choose", "1", "--option", "1"],
            "answer",
        ),
        (&["answer", "demo", "--text", "a", "--show"], "answer"),
        (&["answer", "demo", "--text", "  "], "answer"),
        (&["send", "demo"], "send"),
        (&["send", "demo", "--text", "   "], "send"),
        (&["send", "demo", "--text", "a", "--", "b"], "send"),
    ] {
        let err = refusal(&rig.run(args), 2);
        assert!(
            err.contains(&format!("see `tower {command} --help`")),
            "{err}"
        );
    }
    let err = refusal(
        &rig.run(&["answer", ID, "--show", "--account", "nobody"]),
        2,
    );
    assert!(err.contains("no account named `nobody`"), "{err}");
}

#[test]
fn both_refuse_inside_a_claude_code_session() {
    let rig = Rig::new();
    rig.state(&[waiting(rig.cwd())]);
    rig.screen("bash-wide.ansi");
    for args in [
        &["answer", ID, "--option", "yes"][..],
        &["answer", ID, "--show"],
        &["answer", ID, "--choose", "1"],
        &["send", ID, "--text", "hello"],
    ] {
        let err = refusal(&rig.run_with(args, &[("CLAUDECODE", "1")]), 4);
        assert!(err.contains("inside a Claude Code session"), "{err}");
    }
    assert!(rig.calls().is_empty(), "nothing ran");
    assert_eq!(rig.keys(), "");
    // An empty value is not a Claude Code session.
    let out = rig.run_with(&["answer", ID, "--show"], &[("CLAUDECODE", "")]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
}

#[test]
fn answer_finds_one_session_with_a_prompt_or_says_why_not() {
    let rig = Rig::new();
    let cwd = rig.cwd();
    rig.state(&[
        row(ID, NAME, cwd, live("idle", "done", None)),
        row(
            "5e6f7a8b",
            "twin",
            cwd,
            live("waiting", "blocked", Some("permission prompt")),
        ),
        row("9c8d7e6f", "twin", cwd, live("idle", "done", None)),
        row("0a0b0c0d", "stopped-one", cwd, None),
        row(
            "0e0f0a0b",
            "asking",
            cwd,
            live("waiting", "blocked", Some("input needed")),
        ),
    ]);
    let err = refusal(&rig.run(&["answer", "nothing-here", "--show"]), 4);
    assert!(
        err.contains("no session with the id or name `nothing-here`"),
        "{err}"
    );
    let err = refusal(&rig.run(&["answer", "twin", "--option", "yes"]), 4);
    assert!(
        err.contains("5e6f7a8b") && err.contains("9c8d7e6f"),
        "{err}"
    );
    let err = refusal(&rig.run(&["answer", NAME, "--option", "yes"]), 5);
    assert!(
        err.contains("no permission prompt waiting (done/idle)"),
        "{err}"
    );
    let err = refusal(&rig.run(&["answer", "stopped-one", "--show"]), 5);
    assert!(err.contains("(done/no process)"), "{err}");
    let err = refusal(&rig.run(&["answer", "0e0f0a0b", "--option", "yes"]), 5);
    assert!(
        err.contains(
            "no permission prompt waiting (blocked/waiting/input needed); it waits on a \
             question: answer it with --choose or --text"
        ),
        "{err}"
    );
    let err = refusal(&rig.run(&["answer", NAME, "--choose", "1"]), 5);
    assert!(err.contains("no question waiting (done/idle)"), "{err}");
    let err = refusal(&rig.run(&["answer", "5e6f7a8b", "--text", "x"]), 5);
    assert!(
        err.contains("no question waiting (blocked/waiting/permission prompt); answer a permission prompt with --option"),
        "{err}"
    );
    // Only listings ran: no attach.
    assert!(rig.calls().iter().all(|a| a[0] == "agents"));
}

// ---- answering ---------------------------------------------------------------

#[test]
fn yes_presses_its_digit_alone_and_confirms() {
    let rig = Rig::new();
    rig.state(&[waiting(rig.cwd())]);
    rig.after(&[row(ID, NAME, rig.cwd(), live("busy", "working", None))]);
    rig.screen("bash-wide.ansi");
    let out = success(&rig.run(&["answer", ID, "--option", "yes"]));
    assert_eq!(out, format!("answered {ID} · {NAME}: 1. Yes\n"));
    assert_eq!(rig.keys(), "1", "one digit, no Enter");
    let attaches: Vec<_> = rig
        .calls()
        .into_iter()
        .filter(|a| a[0] == "attach")
        .collect();
    assert_eq!(attaches, vec![vec!["attach".to_owned(), ID.to_owned()]]);
}

#[test]
fn no_is_the_option_labelled_no_whatever_its_number() {
    for (fixture, digit) in [("bash-wide.ansi", "4"), ("write-wide.ansi", "3")] {
        let rig = Rig::new();
        rig.state(&[waiting(rig.cwd())]);
        rig.after(&[row(ID, NAME, rig.cwd(), live("idle", "working", None))]);
        rig.screen(fixture);
        let out = success(&rig.run(&["answer", NAME, "--option", "No"]));
        assert_eq!(
            out,
            format!("answered {ID} · {NAME}: {digit}. No\n"),
            "{fixture}"
        );
        assert_eq!(rig.keys(), digit, "{fixture}");
    }
}

/// 2.1.339's hint row ends with `Esc to cancel` (a prompt a hook asked
/// for, in auto mode): it is answered as the older order is.
#[test]
fn answers_a_prompt_whose_hint_ends_with_esc_to_cancel() {
    for (fixture, option, digit, label) in [
        ("hook-wide.ansi", "yes", "1", "Yes"),
        ("hook-narrow.ansi", "no", "2", "No"),
    ] {
        let rig = Rig::new();
        rig.state(&[waiting(rig.cwd())]);
        rig.after(&[row(ID, NAME, rig.cwd(), live("busy", "working", None))]);
        rig.screen(fixture);
        let out = success(&rig.run(&["answer", ID, "--option", option, "--expect", "touch a.txt"]));
        assert_eq!(
            out,
            format!("answered {ID} · {NAME}: {digit}. {label}\n"),
            "{fixture}"
        );
        assert_eq!(rig.keys(), digit, "{fixture}");
    }

    let rig = Rig::new();
    rig.state(&[waiting(rig.cwd())]);
    rig.screen("hook-wide.ansi");
    let shown: Value = serde_json::from_str(&success(&rig.run(&["answer", ID, "--show"]))).unwrap();
    assert_eq!(shown["question"], "Do you want to proceed?");
    assert_eq!(shown["options"].as_array().unwrap().len(), 2);
    assert_eq!(
        shown["lines"][3],
        "Hook PreToolUse:Bash requires confirmation for this command:"
    );
    assert_eq!(rig.keys(), "");
}

/// 2.1.341 writes the hint row in lowercase (`… · esc to cancel`); tower
/// 0.7.5 found no prompt there.
#[test]
fn answers_a_prompt_whose_hint_is_lowercase() {
    let rig = Rig::new();
    rig.state(&[waiting(rig.cwd())]);
    rig.after(&[row(ID, NAME, rig.cwd(), live("idle", "working", None))]);
    rig.screen("bash-lower-wide.ansi");
    let shown: Value = serde_json::from_str(&success(&rig.run(&["answer", ID, "--show"]))).unwrap();
    assert_eq!(shown["kind"], "permission");
    assert_eq!(shown["question"], "Do you want to proceed?");
    assert_eq!(shown["cutOff"], false);
    assert_eq!(shown["lines"][2], "touch probe-file");
    let options = shown["options"].as_array().unwrap();
    let pressable: Vec<bool> = options
        .iter()
        .map(|o| o["pressable"].as_bool().unwrap())
        .collect();
    assert_eq!(pressable, [true, false, false, true]);
    assert_eq!(options[3]["label"], "No");
    assert_eq!(rig.keys(), "", "--show presses nothing");

    let out = success(&rig.run(&[
        "answer",
        ID,
        "--option",
        "no",
        "--expect",
        "touch probe-file",
    ]));
    assert_eq!(out, format!("answered {ID} · {NAME}: 4. No\n"));
    assert_eq!(rig.keys(), "4", "the digit alone");
}

#[test]
fn refuses_an_option_that_is_not_yes_or_no_or_not_shown() {
    let rig = Rig::new();
    rig.state(&[waiting(rig.cwd())]);
    rig.after(&[row(ID, NAME, rig.cwd(), live("busy", "working", None))]);
    rig.screen("bash-wide.ansi");
    let err = refusal(&rig.run(&["answer", ID, "--option", "2"]), 5);
    assert!(
        err.contains("option 2 is \"Yes, and always allow access to /home/us …\""),
        "{err}"
    );
    assert!(err.contains("tower answers only Yes or No (0016)"), "{err}");
    let err = refusal(&rig.run(&["answer", ID, "--option", "3"]), 5);
    assert!(
        err.contains("option 3 is \"Yes, and switch to auto mode"),
        "{err}"
    );
    let err = refusal(&rig.run(&["answer", ID, "--option", "7"]), 5);
    assert!(err.contains("there is no option 7"), "{err}");
    assert_eq!(rig.keys(), "", "nothing pressed");
}

#[test]
fn expect_matches_across_wraps_and_gutters() {
    let rig = Rig::new();
    rig.state(&[waiting(rig.cwd())]);
    rig.after(&[row(ID, NAME, rig.cwd(), live("busy", "working", None))]);
    rig.screen("long-narrow.txt");
    let out = success(&rig.run(&[
        "answer",
        ID,
        "--option",
        "1",
        "--expect",
        "touch some/rather/long/nested/folder/for/testing/the/wrapping/of/commands/d.txt",
    ]));
    assert_eq!(out, format!("answered {ID} · {NAME}: 1. Yes\n"));
    assert_eq!(rig.keys(), "1");
}

#[test]
fn expect_not_shown_presses_nothing() {
    let rig = Rig::new();
    rig.state(&[waiting(rig.cwd())]);
    rig.screen("bash-wide.ansi");
    let err = refusal(
        &rig.run(&["answer", ID, "--option", "yes", "--expect", "rm -rf"]),
        5,
    );
    assert!(err.contains("the prompt does not show `rm -rf`"), "{err}");
    assert!(!err.contains("cut off"), "{err}");

    // The title is above a prompt taller than the session's terminal.
    rig.screen("long-narrow.txt");
    let err = refusal(
        &rig.run(&["answer", ID, "--option", "yes", "--expect", "Bash command"]),
        5,
    );
    assert!(
        err.contains("its top is cut off at the session's size"),
        "{err}"
    );
    assert_eq!(rig.keys(), "", "nothing pressed");
}

#[test]
fn show_prints_the_prompt_and_presses_nothing() {
    let rig = Rig::new();
    rig.state(&[waiting(rig.cwd())]);
    rig.screen("write-wide.ansi");
    let out = success(&rig.run(&["answer", ID, "--show"]));
    let shown: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(shown["id"], ID);
    assert_eq!(shown["sessionId"], SID);
    assert_eq!(shown["name"], NAME);
    assert_eq!(shown["account"], "main");
    assert_eq!(shown["question"], "Do you want to create b.txt?");
    assert_eq!(shown["cutOff"], false);
    assert_eq!(shown["lines"][0], "Create file");
    assert_eq!(shown["lines"][1], "b.txt");
    let options = shown["options"].as_array().unwrap();
    assert_eq!(options.len(), 3);
    assert_eq!(options[0]["number"], 1);
    assert_eq!(options[0]["label"], "Yes");
    assert_eq!(options[0]["pressable"], true);
    assert_eq!(options[1]["pressable"], false);
    assert_eq!(options[2]["label"], "No");
    assert_eq!(options[2]["pressable"], true);
    assert_eq!(rig.keys(), "");

    rig.screen("long-narrow.txt");
    let out = success(&rig.run(&["answer", ID, "--show"]));
    let shown: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(shown["cutOff"], true);
}

// ---- questions (doc/0056) ------------------------------------------------------

fn asking(cwd: &Path) -> String {
    row(
        ID,
        NAME,
        cwd,
        live("waiting", "blocked", Some("input needed")),
    )
}

/// The screen of a question dialog, from `tests/fixtures/question/`.
fn question_screen(rig: &Rig, fixture: &str) {
    rig.screen(&format!("../question/{fixture}"));
}

#[test]
fn a_single_question_is_answered_by_its_digit() {
    let rig = Rig::new();
    rig.state(&[asking(rig.cwd())]);
    rig.after(&[row(ID, NAME, rig.cwd(), live("busy", "working", None))]);
    question_screen(&rig, "one-wide.ansi");
    let out = success(&rig.run(&["answer", ID, "--choose", "2", "--expect", "Cool"]));
    assert_eq!(out, format!("answered {ID} · {NAME}: Colour: 2. Blue\n"));
    assert_eq!(rig.keys(), "2", "one digit, no Enter");
}

#[test]
fn a_question_refuses_replies_that_do_not_fit_and_presses_nothing() {
    let rig = Rig::new();
    rig.state(&[asking(rig.cwd())]);
    question_screen(&rig, "one-wide.ansi");
    for (args, wanted) in [
        (
            &["--choose", "3"][..],
            "question 1 (Colour): there is no option 3",
        ),
        (&["--choose", "1,2"], "it takes one option"),
        (
            &["--choose", "1", "--choose", "2"],
            "the dialog asks 1 question and 2 answers were given",
        ),
        (
            &["--choose", "1", "--expect", "Purple"],
            "the question does not show `Purple`",
        ),
    ] {
        let mut all = vec!["answer", ID];
        all.extend_from_slice(args);
        let err = refusal(&rig.run(&all), 5);
        assert!(err.contains(wanted), "{err}");
    }
    // Typed text left by another client: partly answered.
    question_screen(&rig, "one-typed-wide.ansi");
    let err = refusal(&rig.run(&["answer", ID, "--text", "Green"]), 5);
    assert!(err.contains("already partly answered"), "{err}");
    assert_eq!(rig.keys(), "", "nothing pressed");
}

#[test]
fn show_prints_a_question_with_its_kind() {
    let rig = Rig::new();
    rig.state(&[asking(rig.cwd())]);
    question_screen(&rig, "long-wide.ansi");
    let shown: Value = serde_json::from_str(&success(&rig.run(&["answer", ID, "--show"]))).unwrap();
    assert_eq!(shown["kind"], "question");
    assert_eq!(shown["id"], ID);
    assert_eq!(shown["sessionId"], SID);
    assert_eq!(shown["account"], "main");
    let questions = shown["questions"].as_array().unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0]["header"], "Deploy");
    assert_eq!(questions[0]["multiSelect"], false);
    assert_eq!(
        questions[0]["options"][0]["label"],
        "Blue-green deployment with a full duplicate staging stack"
    );
    assert_eq!(
        questions[0]["options"][1]["description"],
        "Replaces instances one by one"
    );
    assert_eq!(questions[0]["options"].as_array().unwrap().len(), 2);
    assert!(shown.get("options").is_none());
    assert_eq!(rig.keys(), "");

    // A permission prompt's JSON is as before, with its kind first.
    rig.state(&[waiting(rig.cwd())]);
    rig.screen("hook-wide.ansi");
    let out = success(&rig.run(&["answer", ID, "--show"]));
    assert!(
        out.starts_with("{\n  \"kind\": \"permission\",\n  \"id\""),
        "{out}"
    );
}

#[test]
fn plan_approval_is_refused_whatever_is_asked() {
    // 2.1.339's, and 2.1.341's with its hint row lowercase.
    for fixture in ["plan-wide.ansi", "plan-lower-wide.ansi"] {
        let rig = Rig::new();
        rig.state(&[waiting(rig.cwd())]);
        question_screen(&rig, fixture);
        for args in [&["--show"][..], &["--option", "yes"], &["--option", "1"]] {
            let mut all = vec!["answer", ID];
            all.extend_from_slice(args);
            let err = refusal(&rig.run(&all), 5);
            assert!(
                err.contains("it waits on plan approval"),
                "{fixture}: {err}"
            );
            assert!(err.contains("(0016)"), "{fixture}: {err}");
        }
        assert_eq!(rig.keys(), "", "{fixture}");
    }
}

#[test]
fn the_wrong_flags_for_the_dialog_on_the_screen_press_nothing() {
    let rig = Rig::new();
    // Listed as a question, showing a permission prompt, and the reverse.
    rig.state(&[asking(rig.cwd())]);
    rig.screen("bash-wide.ansi");
    let err = refusal(&rig.run(&["answer", ID, "--choose", "1"]), 5);
    assert!(
        err.contains("it shows a permission prompt, not a question"),
        "{err}"
    );
    rig.state(&[waiting(rig.cwd())]);
    question_screen(&rig, "one-wide.ansi");
    let err = refusal(&rig.run(&["answer", ID, "--option", "1"]), 5);
    assert!(
        err.contains("it shows a question, not a permission prompt"),
        "{err}"
    );
    assert_eq!(rig.keys(), "");
}

#[test]
fn a_screen_without_the_prompt_fails_without_a_key() {
    let rig = Rig::new();
    rig.state(&[waiting(rig.cwd())]);
    rig.screen("queued.txt");
    let err = refusal(&rig.run(&["answer", ID, "--option", "yes"]), 1);
    assert!(
        err.contains("no permission prompt showed on its screen"),
        "{err}"
    );
    assert_eq!(rig.keys(), "");
}

#[test]
fn an_answer_the_listing_does_not_show_is_not_confirmed() {
    let rig = Rig::new();
    rig.state(&[waiting(rig.cwd())]);
    // The listing keeps the prompt waiting after the key.
    rig.after(&[waiting(rig.cwd())]);
    rig.screen("bash-wide.ansi");
    let err = refusal(&rig.run(&["answer", ID, "--option", "yes"]), 1);
    assert!(err.contains("still shows it waiting"), "{err}");
    assert_eq!(rig.keys(), "1");
}

// ---- sending -----------------------------------------------------------------

#[test]
fn send_wakes_a_stopped_session_as_wake_does() {
    let rig = Rig::new();
    rig.state(&[row(ID, NAME, rig.cwd(), None)]);
    rig.after(&[row(ID, NAME, rig.cwd(), live("busy", "working", None))]);
    let out = success(&rig.run(&["send", NAME, "--text", "  rebase on main  "]));
    assert_eq!(
        out,
        format!("woke {ID} · {NAME} under main · with your text as its next prompt\n")
    );
    let (args, cwd) = rig.resume();
    assert_eq!(args, ["--resume", SID, "--bg", "--", "rebase on main"]);
    assert_eq!(cwd, std::fs::canonicalize(rig.cwd()).unwrap());
}

#[test]
fn send_refuses_a_session_waiting_on_a_prompt() {
    let rig = Rig::new();
    rig.state(&[waiting(rig.cwd())]);
    let err = refusal(&rig.run(&["send", ID, "--text", "hello"]), 5);
    assert!(
        err.contains("is waiting on a permission prompt; answer it first"),
        "{err}"
    );
    assert!(rig.calls().iter().all(|a| a[0] == "agents"));
}

#[test]
fn send_to_an_idle_session_resumes_it_without_bg() {
    let rig = Rig::new();
    rig.state(&[row(ID, NAME, rig.cwd(), live("idle", "done", None))]);
    rig.after(&[row(ID, NAME, rig.cwd(), live("busy", "working", None))]);
    rig.resume_screen("after-no.txt");
    let out = success(&rig.run(&["send", ID, "--", "-v", "now line two"]));
    assert_eq!(
        out,
        format!("sent to {ID} · {NAME} under main · its next prompt\n")
    );
    let (args, cwd) = rig.resume();
    assert_eq!(args, ["--resume", SID, "--", "-v now line two"]);
    assert_eq!(cwd, std::fs::canonicalize(rig.cwd()).unwrap());
    assert_eq!(rig.keys(), "", "nothing typed into it");
}

#[test]
fn send_to_a_busy_session_reports_it_queued() {
    let rig = Rig::new();
    let busy = row(ID, NAME, rig.cwd(), live("busy", "working", None));
    rig.state(std::slice::from_ref(&busy));
    rig.after(&[busy]);
    rig.resume_screen("queued.txt");
    let out = success(&rig.run(&["send", ID, "--text", "and then this"]));
    assert_eq!(
        out,
        format!("sent to {ID} · {NAME} under main · queued after the current turn\n")
    );
    assert_eq!(rig.resume().0, ["--resume", SID, "--", "and then this"]);
}

/// Busy only because background work outlived the turn (doc/0032): the text
/// is the session's next turn at once, as on an idle session (2.1.339).
#[test]
fn send_to_a_session_busy_only_with_background_work_is_its_next_prompt() {
    let rig = Rig::new();
    rig.state(&[row(ID, NAME, rig.cwd(), live("busy", "done", None))]);
    rig.after(&[row(ID, NAME, rig.cwd(), live("busy", "working", None))]);
    rig.resume_screen("bg-task-sent.txt");
    let out = success(&rig.run(&["send", ID, "--text", "and then this"]));
    assert_eq!(
        out,
        format!("sent to {ID} · {NAME} under main · its next prompt\n")
    );
    assert_eq!(rig.resume().0, ["--resume", SID, "--", "and then this"]);
    assert_eq!(rig.keys(), "", "nothing typed into it");

    // The screen shows it queued (a real turn started meanwhile): queued it
    // is. The listing does not move, so only the screen can say so.
    let rig = Rig::new();
    let background = row(ID, NAME, rig.cwd(), live("busy", "done", None));
    rig.state(std::slice::from_ref(&background));
    rig.after(&[background]);
    rig.resume_screen("queued.txt");
    let out = success(&rig.run(&["send", ID, "--text", "and then this"]));
    assert_eq!(
        out,
        format!("sent to {ID} · {NAME} under main · queued after the current turn\n")
    );
}

#[test]
fn send_closes_a_trust_dialog_without_answering_it() {
    let rig = Rig::new();
    rig.state(&[row(ID, NAME, rig.cwd(), live("idle", "done", None))]);
    rig.resume_screen("trust.txt");
    let err = refusal(&rig.run(&["send", ID, "--text", "hello"]), 1);
    assert!(err.contains("main has not trusted"), "{err}");
    assert!(err.contains("nothing was sent"), "{err}");
    assert_eq!(rig.keys(), "", "the dialog was not answered");
}

#[test]
fn send_refuses_a_folder_that_is_gone() {
    let rig = Rig::new();
    let gone = rig.home.path().join("no-such-folder");
    rig.state(&[row(ID, NAME, &gone, live("idle", "done", None))]);
    let err = refusal(&rig.run(&["send", ID, "--text", "hello"]), 4);
    assert!(err.contains("no longer exists"), "{err}");
    assert!(rig.calls().iter().all(|a| a[0] == "agents"));
}

// ---- a session on another Claude Code build (doc/0057) -----------------------

/// What `claude --resume` says, as a companion app reported it for a session
/// that runs another build; the id is the made-up one of these tests.
const OTHER_BUILD: &str = "That session is running in the background (1a2b3c4d). Your prompt \
                           was not sent to it: it runs a different Claude Code build. Run `claude \
                           attach 1a2b3c4d` to open it, or `claude stop 1a2b3c4d` first to \
                           resume it here. Add --fork-session to branch off a copy instead.";

/// The bytes a terminal pastes `body` as (its line breaks already `CR`).
fn pasted(body: &str) -> String {
    format!("\x1b[200~{body}\x1b[201~")
}

fn attaches(rig: &Rig) -> Vec<Vec<String>> {
    rig.calls()
        .into_iter()
        .filter(|a| a[0] == "attach")
        .collect()
}

#[test]
fn send_types_into_an_idle_session_on_another_build() {
    let rig = Rig::new();
    rig.state(&[row(ID, NAME, rig.cwd(), live("idle", "done", None))]);
    rig.after(&[row(ID, NAME, rig.cwd(), live("busy", "working", None))]);
    rig.resume_says(OTHER_BUILD);
    rig.send_screen("idle-empty.ansi");
    rig.paste_screens("multi-pasted.ansi", "after-pasted1.ansi");
    let text = "Reply with only the number of lines\nline two\r\nline three";
    let out = success(&rig.run(&["send", ID, "--text", text]));
    assert_eq!(
        out,
        format!("sent to {ID} · {NAME} under main · its next prompt\n")
    );
    // `--resume` was refused first.
    assert_eq!(rig.resume().0, ["--resume", SID, "--", text]);
    // One paste, every line break a CR, then Enter alone.
    assert_eq!(
        rig.keys(),
        format!(
            "{}\r",
            pasted("Reply with only the number of lines\rline two\rline three")
        )
    );
    assert_eq!(
        attaches(&rig),
        vec![vec!["attach".to_owned(), ID.to_owned()]]
    );
}

#[test]
fn send_types_into_a_running_turn_on_another_build_and_sees_it_queued() {
    let rig = Rig::new();
    let busy = row(ID, NAME, rig.cwd(), live("busy", "working", None));
    rig.state(std::slice::from_ref(&busy));
    rig.after(&[busy]);
    rig.resume_says(OTHER_BUILD);
    rig.send_screen("busy-empty.ansi");
    rig.paste_screens("typed.ansi", "busy-queued.ansi");
    let out = success(&rig.run(&["send", ID, "--", "and then this"]));
    assert_eq!(
        out,
        format!("sent to {ID} · {NAME} under main · queued after the current turn\n")
    );
    assert_eq!(rig.keys(), format!("{}\r", pasted("and then this")));
}

#[test]
fn send_types_nothing_into_an_input_line_that_holds_text() {
    let rig = Rig::new();
    rig.state(&[row(ID, NAME, rig.cwd(), live("idle", "done", None))]);
    rig.resume_says(OTHER_BUILD);
    rig.send_screen("typed.ansi");
    rig.paste_screens("typed.ansi", "after-pasted1.ansi");
    let err = refusal(&rig.run(&["send", ID, "--text", "hello"]), 6);
    assert!(err.contains("its input line already holds text"), "{err}");
    assert!(err.contains("tower typed nothing"), "{err}");
    // The builds as far as tower knows them: the fake rows' pid has no exe.
    assert!(
        err.contains("a different Claude Code build than the installed 2.1.340"),
        "{err}"
    );
    assert!(
        err.contains("when it is idle (`claude respawn 1a2b3c4d`)"),
        "{err}"
    );
    assert_eq!(rig.keys(), "", "nothing typed");
    assert_eq!(attaches(&rig).len(), 1);
}

#[test]
fn send_types_nothing_while_a_dialog_shows_in_the_attach() {
    let rig = Rig::new();
    rig.state(&[row(ID, NAME, rig.cwd(), live("idle", "done", None))]);
    rig.resume_says(OTHER_BUILD);
    rig.screen("bash-wide.ansi");
    rig.paste_screens("typed.ansi", "after-pasted1.ansi");
    let err = refusal(&rig.run(&["send", ID, "--text", "hello"]), 5);
    assert!(
        err.contains(&format!(
            "{NAME} is waiting on a permission prompt; answer it first"
        )),
        "{err}"
    );
    assert_eq!(rig.keys(), "", "nothing typed");
}

#[test]
fn send_refuses_a_control_character_before_it_attaches() {
    let rig = Rig::new();
    rig.state(&[row(ID, NAME, rig.cwd(), live("idle", "done", None))]);
    rig.resume_says(OTHER_BUILD);
    rig.send_screen("idle-empty.ansi");
    rig.paste_screens("typed.ansi", "after-pasted1.ansi");
    let err = refusal(&rig.run(&["send", ID, "--text", "one\x1b[201~two"]), 6);
    assert!(err.contains("control character (U+001B)"), "{err}");
    assert!(attaches(&rig).is_empty(), "no attach");
    assert_eq!(rig.keys(), "");
}

#[test]
fn another_resume_failure_is_reported_as_before() {
    let rig = Rig::new();
    rig.state(&[row(ID, NAME, rig.cwd(), live("idle", "done", None))]);
    rig.resume_says("Something else went wrong.\n");
    rig.send_screen("idle-empty.ansi");
    let err = refusal(&rig.run(&["send", ID, "--text", "hello"]), 1);
    assert!(
        err.contains(
            "`claude --resume` ended before the session had the text: it exited with 1: \
             Something else went wrong."
        ),
        "{err}"
    );
    assert!(attaches(&rig).is_empty(), "no attach");
}

/// Typed and entered, but the listing never shows a turn: not confirmed,
/// and never typed twice. Waits for the confirmation's bound, so with less
/// patience than the other tests (20 s).
#[test]
fn a_typed_text_the_listing_does_not_show_is_not_confirmed() {
    let rig = Rig::new();
    let idle = row(ID, NAME, rig.cwd(), live("idle", "done", None));
    rig.state(std::slice::from_ref(&idle));
    rig.after(&[idle]);
    rig.resume_says(OTHER_BUILD);
    rig.send_screen("idle-empty.ansi");
    rig.paste_screens("typed.ansi", "after-pasted1.ansi");
    let out = rig.run_with(
        &["send", ID, "--text", "hello there"],
        &[("TOWER_TEST_PATIENCE", "2")],
    );
    let err = refusal(&out, 1);
    assert!(err.contains("it may have been sent"), "{err}");
    assert!(err.contains("it did not start a turn"), "{err}");
    assert_eq!(rig.keys(), format!("{}\r", pasted("hello there")));
}

#[test]
fn status_reports_each_accounts_installed_build_and_the_feature() {
    let rig = Rig::new();
    rig.state(&[row(ID, NAME, rig.cwd(), live("idle", "done", None))]);
    let report: Value = serde_json::from_str(&success(&rig.run(&["status", "--json"]))).unwrap();
    assert_eq!(
        report["accounts"],
        serde_json::json!([{"account": "main", "accountCommand": "claude", "version": "2.1.340"}])
    );
    // A pid no Linux reaches has no exe to read.
    let sessions = report["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["version"], Value::Null);
    assert!(
        report["features"]
            .as_array()
            .unwrap()
            .contains(&Value::from("send-other-build"))
    );
    // Without --json nothing asks the version.
    let before = rig.calls().len();
    success(&rig.run(&["status"]));
    let after = rig.calls();
    assert!(
        after[before..].iter().all(|a| a[0] == "agents"),
        "{after:?}"
    );
}
