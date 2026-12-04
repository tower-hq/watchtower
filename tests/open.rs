//! `tower open <id or name> [--account A] [--solo]` (doc/0053), as the real
//! binary against fake `claude` scripts.
//!
//! The first tests have no terminal: what `tower open` refuses before anything
//! is drawn, with its exit code and one line on stderr. The others run tower in
//! a pseudo-terminal this test plays: the session opened in the workspace's
//! pane, handed over in the list style, and `--solo`. Nothing here starts a
//! real `claude`, and no mouse event is sent.
//!
//! The waits are for something to happen, with a long deadline; what must not
//! happen is checked after what must happen, or after a generous pause.

#[path = "support/fake_claude.rs"]
mod fake_claude;
#[path = "support/process.rs"]
mod process;

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use fake_claude::{Fake, lock};

const WAIT: Duration = Duration::from_secs(20);
/// Long enough for tower to have done what it must not do.
const PAUSE: Duration = Duration::from_millis(800);

const ALPHA: &str = "aaaa1111";
const BETA: &str = "bbbb2222";
const GAMMA: &str = "cccc3333";
const TWIN_1: &str = "dddd0001";
const TWIN_2: &str = "dddd0002";

/// A `claude agents --json --all` row: live (idle, with a pid no Linux
/// reaches) or without a process.
fn row(id: &str, name: &str, cwd: &Path, live: bool) -> String {
    let process = if live {
        "\"pid\": 4194304, \"status\": \"idle\", \"state\": \"done\", "
    } else {
        "\"state\": \"done\", "
    };
    format!(
        "{{{process}\"id\": \"{id}\", \"cwd\": \"{}\", \"kind\": \"background\", \
         \"startedAt\": 1767232793428, \"sessionId\": \"{id}-5b2d-4f60-9a1e-7c3b2d4e5f60\", \
         \"name\": \"{name}\"}}",
        cwd.display()
    )
}

// ---- before anything is drawn ------------------------------------------------

/// A temp home with two accounts, `main` (`claude`) and `alt`
/// (`claude-alt`), whose fakes are on `PATH`. No terminal.
struct Setup {
    home: tempfile::TempDir,
    fakes: Vec<Fake>,
}

impl Setup {
    /// `main` lists `main_rows`, `alt` lists `alt_rows`; `None` makes that
    /// account's listing fail.
    fn new(main_rows: Option<&[String]>, alt_rows: Option<&[String]>) -> Setup {
        let home = tempfile::tempdir().unwrap();
        let serve = |file: &str, rows: Option<&[String]>| match rows {
            Some(rows) => {
                let path = home.path().join(file);
                std::fs::write(&path, format!("[{}]", rows.join(","))).unwrap();
                format!(
                    "case \"$1\" in agents) cat '{}' ;; *) ;; esac",
                    path.display()
                )
            }
            None => "echo 'cannot reach the service' >&2; exit 1".to_owned(),
        };
        let fakes = {
            let _guard = lock();
            vec![
                Fake::new("claude", &serve("main.json", main_rows)),
                Fake::new("claude-alt", &serve("alt.json", alt_rows)),
            ]
        };
        let setup = Setup { home, fakes };
        std::fs::create_dir_all(setup.config_dir()).unwrap();
        setup.write_config(
            "default_account = \"main\"\n\
             [[accounts]]\nname = \"main\"\ncommand = \"claude\"\n\
             [[accounts]]\nname = \"alt\"\ncommand = \"claude-alt\"\n\
             config_dir = \"~/.claude-alt\"\n",
        );
        setup
    }

    /// `main` lists alpha, the stopped gamma and two sessions named `twin`;
    /// `alt` lists beta. Each account is the only one to list its rows.
    fn split() -> Setup {
        let dir = PathBuf::from("/home/user/workspace/demo");
        let main = [
            row(ALPHA, "alpha-task", &dir, true),
            row(GAMMA, "gamma-stopped", &dir, false),
            row(TWIN_1, "twin", &dir, true),
            row(TWIN_2, "twin", &dir, false),
        ];
        let alt = [row(BETA, "beta-task", &dir, true)];
        Setup::new(Some(&main), Some(&alt))
    }

    /// Both accounts list the same stopped session: shared session storage
    /// without a process, so its owner is unknown (doc/0003).
    fn shared() -> Setup {
        let rows = [row(
            GAMMA,
            "gamma-stopped",
            Path::new("/home/user/workspace/demo"),
            false,
        )];
        Setup::new(Some(&rows), Some(&rows))
    }

    fn config_dir(&self) -> PathBuf {
        self.home.path().join(".config/watchtower")
    }

    fn write_config(&self, text: &str) {
        std::fs::write(self.config_dir().join("config.toml"), text).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut path: Vec<String> = self
            .fakes
            .iter()
            .map(|f| f.dir.path().display().to_string())
            .collect();
        path.push("/usr/bin:/bin".to_owned());
        Command::new(env!("CARGO_BIN_EXE_tower"))
            .args(args)
            .env_clear()
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join(".config"))
            .env("PATH", path.join(":"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap()
    }

    fn listings(&self) -> usize {
        self.fakes.iter().map(Fake::calls).sum()
    }
}

/// The one stderr line of a refusal; nothing on stdout, so nothing drawn.
fn refusal(out: &Output, code: i32) -> String {
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    assert!(out.stdout.is_empty(), "something was drawn: {out:?}");
    let err = String::from_utf8(out.stderr.clone()).unwrap();
    assert_eq!(err.lines().count(), 1, "one line: {err}");
    assert!(err.starts_with("tower: "), "{err}");
    err
}

#[test]
fn help_lists_open_and_its_own_usage() {
    let setup = Setup::split();
    let out = setup.run(&["--help"]);
    assert_eq!(out.status.code(), Some(0));
    let help = String::from_utf8(out.stdout).unwrap();
    assert!(
        help.contains("tower open <id or name> [--account <name>] [--solo]"),
        "{help}"
    );
    let line = help
        .lines()
        .find(|l| l.trim_start().starts_with("open "))
        .expect("open under Commands");
    assert!(line.contains("Start tower on one session"), "{line}");
    // One line: the next command follows at once.
    let next = help
        .lines()
        .skip_while(|l| !l.trim_start().starts_with("open "))
        .nth(1)
        .unwrap();
    // (a command's name at two spaces, not a continuation row)
    assert!(next.starts_with("  ") && !next.starts_with("   "), "{next}");

    for args in [&["open", "--help"][..], &["open", "aaaa1111", "-h"]] {
        let out = setup.run(args);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let usage = String::from_utf8(out.stdout).unwrap();
        assert!(
            usage.starts_with("Usage: tower open <id or name>"),
            "{usage}"
        );
        assert!(usage.contains("--solo"), "{usage}");
        assert!(usage.contains("--account <name>"), "{usage}");
    }
    assert_eq!(setup.listings(), 0, "help lists nothing");
}

#[test]
fn bad_arguments_exit_2_in_one_line_before_any_listing() {
    let setup = Setup::split();
    for (args, says) in [
        (&["open"][..], "needs a session"),
        (
            &["open", "aaaa1111", "stray"],
            "unexpected argument `stray`",
        ),
        (
            &["open", "aaaa1111", "--solo", "--solo"],
            "`--solo` given twice",
        ),
        (
            &["open", "aaaa1111", "--account", "main", "--account", "alt"],
            "`--account` given twice",
        ),
        (
            &["open", "aaaa1111", "--account"],
            "`--account` needs a value",
        ),
        (
            &["open", "aaaa1111", "--text", "x"],
            "unknown option `--text`",
        ),
    ] {
        let err = refusal(&setup.run(args), 2);
        assert!(err.contains(says), "{args:?}: {err}");
        assert!(err.contains("tower open --help"), "{err}");
    }
    let err = refusal(&setup.run(&["open", "aaaa1111", "--account", "nobody"]), 2);
    assert!(err.contains("no account named `nobody`"), "{err}");
    assert_eq!(setup.listings(), 0);
}

#[test]
fn a_session_not_found_or_named_twice_is_refused_with_4() {
    let setup = Setup::split();
    let err = refusal(&setup.run(&["open", "nosuch"]), 4);
    assert!(
        err.contains("no session with the id or name `nosuch`"),
        "{err}"
    );
    let err = refusal(&setup.run(&["open", "twin"]), 4);
    assert!(err.contains("2 sessions are named `twin`"), "{err}");
    assert!(
        err.contains(TWIN_1) && err.contains(TWIN_2),
        "the matches: {err}"
    );
    // Every account was listed, once per run.
    for fake in &setup.fakes {
        assert_eq!(fake.calls(), 2);
        assert_eq!(fake.argv(), ["agents", "--json", "--all"]);
    }
}

#[test]
fn an_unknown_owner_needs_account_and_a_known_one_keeps_its_own() {
    let shared = Setup::shared();
    let err = refusal(&shared.run(&["open", GAMMA]), 4);
    assert!(err.contains("account is unknown"), "{err}");
    assert!(err.contains("--account"), "{err}");
    // With `--account` it is found and tower goes on to its terminal UI,
    // which needs a terminal this run has not.
    let out = shared.run(&["open", "gamma-stopped", "--account", "alt"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("needs an interactive terminal"), "{err}");
    assert!(!err.contains("unknown"), "{err}");

    let split = Setup::split();
    let err = refusal(&split.run(&["open", ALPHA, "--account", "alt"]), 4);
    assert!(err.contains("belongs to main, not alt"), "{err}");
}

#[test]
fn a_listing_that_fails_everywhere_exits_1() {
    let setup = Setup::new(None, None);
    let err = refusal(&setup.run(&["open", ALPHA]), 1);
    assert!(err.contains("no account could be listed"), "{err}");
    assert!(err.contains("cannot reach the service"), "{err}");
    // One account down: the other one's sessions still open, and a session
    // not found says which account was not listed.
    let dir = PathBuf::from("/home/user/workspace/demo");
    let half = Setup::new(Some(&[row(ALPHA, "alpha-task", &dir, true)]), None);
    let err = refusal(&half.run(&["open", "nosuch"]), 4);
    assert!(err.contains("not listed: alt"), "{err}");
}

/// The config with `alt`'s command one that is not on `PATH`.
const ALT_GONE: &str = "default_account = \"main\"\n\
     [[accounts]]\nname = \"main\"\ncommand = \"claude\"\n\
     [[accounts]]\nname = \"alt\"\ncommand = \"claude-gone --flag\"\n\
     config_dir = \"~/.claude-alt\"\n";

#[test]
fn a_bad_config_exits_2() {
    let setup = Setup::split();
    setup.write_config("default_account = \"main\"\n[[accounts]\n");
    let err = refusal(&setup.run(&["open", ALPHA]), 2);
    assert!(!err.is_empty());
    assert_eq!(setup.listings(), 0, "nothing is listed");
}

#[test]
fn another_accounts_command_off_path_is_only_not_listed() {
    let setup = Setup::split();
    setup.write_config(ALT_GONE);
    // A session tower recorded under `main` is found and opened: tower goes on
    // to its terminal UI, which needs a terminal this run has not.
    let state = format!(
        "{{\"version\": 1, \"sessions\": {{\"{ALPHA}-5b2d-4f60-9a1e-7c3b2d4e5f60\": \
         {{\"account\": \"main\", \"account_source\": \"started\"}}}}, \
         \"recent_projects\": []}}"
    );
    std::fs::write(setup.config_dir().join("state.json"), state).unwrap();
    let passes = |out: Output| {
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(err.contains("needs an interactive terminal"), "{err}");
        assert!(!err.contains("PATH"), "{err}");
    };
    passes(setup.run(&["open", ALPHA]));
    // Without a record, `alt` not listed leaves the owner unknown, as in
    // tower's list (doc/0017); `--account main` says it.
    std::fs::remove_file(setup.config_dir().join("state.json")).unwrap();
    let err = refusal(&setup.run(&["open", "twin"]), 4);
    assert!(err.contains("2 sessions are named `twin`"), "{err}");
    let err = refusal(&setup.run(&["open", ALPHA]), 4);
    assert!(err.contains("account is unknown"), "{err}");
    passes(setup.run(&["open", ALPHA, "--account", "main"]));
    // A session only `alt` would list is not found, and the line says why.
    let err = refusal(&setup.run(&["open", BETA]), 4);
    assert!(
        err.contains("not listed: alt (`claude-gone` not on PATH)"),
        "{err}"
    );
}

#[test]
fn the_attaching_accounts_command_off_path_exits_2() {
    // `main` lists the session, its owner is unknown, and `--account alt`
    // names the account whose command would attach it.
    let setup = Setup::shared();
    setup.write_config(ALT_GONE);
    let err = refusal(&setup.run(&["open", GAMMA, "--account", "alt"]), 2);
    assert!(
        err.contains("account `alt`: its command `claude-gone` is not found on PATH"),
        "{err}"
    );
}

// ---- in a terminal ------------------------------------------------------------

/// What the fake's `attach` does once it has drawn `ATTACHED <id>`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Client {
    /// Records every byte it reads, until it is closed; its terminal's size
    /// is written to `size.<id>` five times a second.
    Records,
    /// Reads one byte and exits 0: a hand-over the test ends.
    OneKey,
    /// Exits 0 after a moment, as when its session goes away.
    Ends,
}

struct Options {
    rows: u16,
    cols: u16,
    style: &'static str,
    client: Client,
    /// A second account, `alt`, whose command is the same fake with
    /// `--alt` first: both list the same rows, so no owner is known.
    two_accounts: bool,
    /// A second account, `alt`, whose command is not on `PATH`, and alpha
    /// recorded under `main` in the state file.
    alt_gone: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            rows: 36,
            cols: 120,
            style: "workspace",
            client: Client::Records,
            two_accounts: false,
            alt_gone: false,
        }
    }
}

/// Tower in a pseudo-terminal, and what this test sees of it.
struct Tower {
    child: Child,
    master: File,
    raw: Arc<Mutex<Vec<u8>>>,
    screen: Arc<Mutex<vt100::Parser>>,
    home: tempfile::TempDir,
    fake: Fake,
}

fn set_size(fd: i32, rows: u16, cols: u16) {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: a valid winsize on an open pty descriptor.
    assert_eq!(unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) }, 0);
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

impl Tower {
    /// `tower <args>` with one account, `main`, listing alpha and beta
    /// (running) and gamma (stopped).
    fn start(options: Options, args: &[&str]) -> Tower {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("demo");
        std::fs::create_dir_all(&project).unwrap();
        let rows = [
            row(ALPHA, "alpha-task", &project, true),
            row(BETA, "beta-task", &project, true),
            row(GAMMA, "gamma-stopped", &project, false),
        ];
        let listing = home.path().join("agents.json");
        std::fs::write(&listing, format!("[{}]", rows.join(","))).unwrap();
        let after = match options.client {
            Client::Records => {
                "while :; do stty size < /dev/tty > \"$FAKE_DIR/size.$2\"; sleep 0.2; done &\n\
                                exec cat >> \"$FAKE_DIR/keys.$2\""
                    .to_owned()
            }
            Client::OneKey => "dd bs=1 count=1 >> \"$FAKE_DIR/keys.$2\" 2>/dev/null\n\
                               printf '\\033[?1049l'\nexit 0"
                .to_owned(),
            Client::Ends => "sleep 1\nexit 0".to_owned(),
        };
        let body = format!(
            "account=main\n\
             if [ \"$1\" = --alt ]; then account=alt; shift; fi\n\
             case \"$1\" in\n\
             agents) cat '{listing}' ;;\n\
             attach)\n\
               echo \"$2 $$\" >> \"$FAKE_DIR/attaches\"\n\
               echo \"$2 $account\" >> \"$FAKE_DIR/accounts\"\n\
               stty raw -echo\n\
               printf '\\033[?1049h\\033[2J\\033[HATTACHED %s\\r\\n' \"$2\"\n\
               {after}\n\
               ;;\n\
             *) ;;\n\
             esac",
            listing = listing.display(),
        );
        let fake = {
            let _guard = lock();
            Fake::new("claude", &body)
        };
        let config_dir = home.path().join(".config/watchtower");
        std::fs::create_dir_all(&config_dir).unwrap();
        let alt = if options.two_accounts {
            format!(
                "[[accounts]]\nname = \"alt\"\ncommand = \"'{}' --alt\"\n\
                 config_dir = \"~/.claude-alt\"\n",
                fake.program().display()
            )
        } else if options.alt_gone {
            std::fs::write(
                config_dir.join("state.json"),
                format!(
                    "{{\"version\": 1, \"sessions\": {{\"{ALPHA}-5b2d-4f60-9a1e-7c3b2d4e5f60\": \
                     {{\"account\": \"main\", \"account_source\": \"started\"}}}}, \
                     \"recent_projects\": []}}"
                ),
            )
            .unwrap();
            "[[accounts]]\nname = \"alt\"\ncommand = \"claude-gone\"\n\
             config_dir = \"~/.claude-alt\"\n"
                .to_owned()
        } else {
            String::new()
        };
        std::fs::write(
            config_dir.join("config.toml"),
            format!(
                "default_account = \"main\"\n\
                 project_roots = [\"{root}\"]\n\
                 [ui]\nstyle = \"{style}\"\n\
                 [[accounts]]\nname = \"main\"\ncommand = \"'{cmd}'\"\n{alt}",
                root = home.path().display(),
                style = options.style,
                cmd = fake.program().display(),
            ),
        )
        .unwrap();

        let (mut master_fd, mut slave_fd) = (0, 0);
        // SAFETY: openpty fills two descriptors; the null pointers ask for no
        // name, default settings and no size.
        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, 0, "openpty");
        // SAFETY: both were just opened and are owned here.
        let (master, slave) = unsafe {
            (
                OwnedFd::from_raw_fd(master_fd),
                OwnedFd::from_raw_fd(slave_fd),
            )
        };
        set_size(master.as_raw_fd(), options.rows, options.cols);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tower"));
        cmd.args(args)
            .env_clear()
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join(".config"))
            .env("PATH", "/usr/bin:/bin")
            .env("TERM", "xterm-256color")
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();

        let master = File::from(master);
        let raw = Arc::new(Mutex::new(Vec::new()));
        let screen = Arc::new(Mutex::new(vt100::Parser::new(
            options.rows,
            options.cols,
            0,
        )));
        let mut reader = master.try_clone().unwrap();
        let mut answer = master.try_clone().unwrap();
        let (sink, parser) = (Arc::clone(&raw), Arc::clone(&screen));
        thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let chunk = &buf[..n];
                if contains(chunk, b"\x1b[c") {
                    let _ = answer.write_all(b"\x1b[?62;22c");
                }
                if contains(chunk, b"\x1b[6n") {
                    let _ = answer.write_all(b"\x1b[1;1R");
                }
                sink.lock().unwrap().extend_from_slice(chunk);
                parser.lock().unwrap().process(chunk);
            }
        });
        Tower {
            child,
            master,
            raw,
            screen,
            home,
            fake,
        }
    }

    fn screen_text(&self) -> String {
        self.screen.lock().unwrap().screen().contents()
    }

    fn wrote(&self, needle: &[u8]) -> bool {
        contains(&self.raw.lock().unwrap(), needle)
    }

    fn wait_for(&self, what: &str, done: impl Fn(&Tower) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "never: {what}\nscreen:\n{}",
                self.screen_text()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_screen(&self, text: &str) {
        self.wait_for(&format!("the screen shows `{text}`"), |t| {
            t.screen_text().contains(text)
        });
    }

    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).unwrap();
    }

    /// Resizes the terminal, as the program running tower does.
    fn resize(&mut self, rows: u16, cols: u16) {
        self.screen
            .lock()
            .unwrap()
            .screen_mut()
            .set_size(rows, cols);
        set_size(self.master.as_raw_fd(), rows, cols);
    }

    /// The fake's `attach` calls so far: short id and pid.
    fn attaches(&self) -> Vec<(String, i32)> {
        std::fs::read_to_string(self.fake.dir.path().join("attaches"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (id, pid) = l.split_once(' ')?;
                Some((id.to_owned(), pid.parse().ok()?))
            })
            .collect()
    }

    fn wait_attaches(&self, n: usize) -> (String, i32) {
        self.wait_for(&format!("{n} attaches"), |t| t.attaches().len() >= n);
        self.attaches().pop().unwrap()
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.fake.dir.path().join(name)).unwrap_or_default()
    }

    fn wait_keys(&self, id: &str, want: &str) {
        self.wait_for(&format!("{id} reads {want:?}"), |t| {
            t.file(&format!("keys.{id}")).contains(want)
        });
    }

    /// Tower's exit code, waiting for it to end by itself.
    fn wait_exit(&mut self) -> Option<i32> {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return status.code();
            }
            assert!(
                Instant::now() < deadline,
                "tower did not end\nscreen:\n{}",
                self.screen_text()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn listing(&self) -> PathBuf {
        self.home.path().join("agents.json")
    }
}

impl Drop for Tower {
    fn drop(&mut self) {
        // SAFETY: plain kill of the child this test started.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The foreground attach leaves the alternate screen; the pane never does.
const LEFT_THE_SCREEN: &[u8] = b"\x1b[?1049l";

#[test]
fn the_workspace_opens_the_row_in_the_pane_with_the_keys() {
    let mut tower = Tower::start(Options::default(), &["open", "beta-task"]);
    let (id, _) = tower.wait_attaches(1);
    assert_eq!(id, BETA);
    tower.wait_screen(&format!("ATTACHED {BETA}"));
    tower.wait_screen("keyboard here");
    tower.wait_screen(" TERMINAL ");
    let text = tower.screen_text();
    assert!(text.contains("alpha-task"), "the list stays: {text}");
    assert!(text.contains('┏'), "its card is selected: {text}");
    // The keys are on the terminal: typed text reaches the client.
    tower.send(b"hello");
    tower.wait_keys(BETA, "hello");
    assert!(!tower.wrote(LEFT_THE_SCREEN), "no hand-over");
    // Everything else as usual: Ctrl+Z gives the list the keys, and `q` quits.
    tower.send(b"\x1a");
    tower.wait_screen(" LIST ");
    tower.send(b"q");
    assert_eq!(tower.wait_exit(), Some(0));
    assert_eq!(tower.attaches().len(), 1);
}

#[test]
fn account_attaches_a_session_of_unknown_owner_with_that_account() {
    let mut tower = Tower::start(
        Options {
            two_accounts: true,
            ..Options::default()
        },
        &["open", ALPHA, "--account", "alt"],
    );
    tower.wait_attaches(1);
    tower.wait_screen(&format!("ATTACHED {ALPHA}"));
    tower.wait_screen("keyboard here");
    assert_eq!(tower.file("accounts"), format!("{ALPHA} alt\n"));
    tower.send(b"typed");
    tower.wait_keys(ALPHA, "typed");
    // The answer is recorded as the account picker's would be (doc/0003).
    let state = tower.home.path().join(".config/watchtower/state.json");
    tower.wait_for("the owner recorded", |_| {
        std::fs::read_to_string(&state).is_ok_and(|t| t.contains("\"asked\""))
    });
    let text = std::fs::read_to_string(&state).unwrap();
    assert!(text.contains("\"alt\""), "{text}");
}

#[test]
fn another_accounts_command_off_path_does_not_stop_opening_a_main_session() {
    let mut tower = Tower::start(
        Options {
            alt_gone: true,
            ..Options::default()
        },
        &["open", "alpha-task"],
    );
    tower.wait_attaches(1);
    tower.wait_screen(&format!("ATTACHED {ALPHA}"));
    tower.wait_screen("keyboard here");
    assert_eq!(tower.file("accounts"), format!("{ALPHA} main\n"));
    tower.send(b"typed");
    tower.wait_keys(ALPHA, "typed");
}

#[test]
fn the_list_style_hands_over_and_returns_with_the_row_selected() {
    let mut tower = Tower::start(
        Options {
            style: "dashboard",
            client: Client::OneKey,
            ..Options::default()
        },
        &["open", ALPHA],
    );
    let (id, _) = tower.wait_attaches(1);
    assert_eq!(id, ALPHA);
    tower.wait_screen(&format!("ATTACHED {ALPHA}"));
    tower.wait_for("the hand-over", |t| t.wrote(LEFT_THE_SCREEN));
    // The fake detaches on a key; tower takes the terminal back.
    tower.send(b"x");
    tower.wait_screen("back from alpha-task (main)");
    // The details panel is the selected row's.
    tower.wait_screen("╭ alpha-task ─");
    let text = tower.screen_text();
    assert!(text.contains("beta-task"), "the list: {text}");
    thread::sleep(PAUSE);
    assert_eq!(tower.attaches().len(), 1, "one hand-over");
}

#[test]
fn a_small_workspace_hands_over_as_enter_does_there() {
    let mut tower = Tower::start(
        Options {
            rows: 24,
            cols: 80,
            client: Client::OneKey,
            ..Options::default()
        },
        &["open", BETA],
    );
    let (id, _) = tower.wait_attaches(1);
    assert_eq!(id, BETA);
    tower.wait_for("the hand-over", |t| t.wrote(LEFT_THE_SCREEN));
    tower.send(b"x");
    tower.wait_screen("back from beta-task (main)");
}

#[test]
fn a_stopped_session_is_only_selected_in_either_style() {
    // The workspace: the pane says how to wake it.
    let tower = Tower::start(Options::default(), &["open", "gamma-stopped"]);
    tower.wait_screen("Enter wakes it here (under main, its owner)");
    let text = tower.screen_text();
    assert!(text.contains("gamma-stopped"), "{text}");
    assert!(text.contains(" LIST "), "the list has the keys: {text}");
    thread::sleep(PAUSE);
    assert!(tower.attaches().is_empty(), "nothing wakes it");
    drop(tower);

    // The list style: the row is selected and nothing is handed over.
    let tower = Tower::start(
        Options {
            style: "dashboard",
            ..Options::default()
        },
        &["open", GAMMA],
    );
    tower.wait_screen("╭ gamma-stopped ─");
    thread::sleep(PAUSE);
    assert!(tower.attaches().is_empty());
    assert!(!tower.wrote(LEFT_THE_SCREEN));
}

#[test]
fn solo_draws_the_terminal_alone_resizes_and_ctrl_z_ends_it() {
    // `--solo` is the pane whatever `[ui] style` says.
    let mut tower = Tower::start(
        Options {
            style: "dashboard",
            ..Options::default()
        },
        &["open", ALPHA, "--solo"],
    );
    let (id, pid) = tower.wait_attaches(1);
    assert_eq!(id, ALPHA);
    tower.wait_screen(&format!("ATTACHED {ALPHA}"));
    tower.wait_screen(" SOLO ");
    let text = tower.screen_text();
    for absent in ["beta-task", "gamma-stopped", "◆ tower", "Home"] {
        assert!(!text.contains(absent), "no list, bar or Home: {text}");
    }
    // The client fills the window but the footer row.
    tower.wait_for("the client's size", |t| {
        t.file(&format!("size.{ALPHA}")) == "35 120\n"
    });
    tower.send(b"typed");
    tower.wait_keys(ALPHA, "typed");

    // The list's and zoom's keys go to the terminal like any other.
    tower.send(b"jk\x1bOQ");
    tower.wait_keys(ALPHA, "jk");

    tower.resize(20, 60);
    tower.wait_for("the client follows", |t| {
        t.file(&format!("size.{ALPHA}")) == "19 60\n"
    });
    tower.wait_screen(" SOLO ");

    // Below the minimum, a note; the client stays as it was.
    tower.resize(8, 30);
    tower.wait_screen("too small");
    tower.resize(20, 60);
    tower.wait_screen(&format!("ATTACHED {ALPHA}"));
    thread::sleep(PAUSE);
    assert_eq!(tower.attaches().len(), 1, "the same client");
    assert!(process::alive(pid));

    tower.send(b"\x1a");
    assert_eq!(tower.wait_exit(), Some(0));
    assert!(!tower.file(&format!("keys.{ALPHA}")).contains('\x1a'));
}

#[test]
fn solo_ends_with_0_when_the_terminal_or_the_session_goes_away() {
    // The client ends by itself: a note, then tower ends.
    let mut tower = Tower::start(
        Options {
            client: Client::Ends,
            ..Options::default()
        },
        &["open", ALPHA, "--solo"],
    );
    tower.wait_attaches(1);
    tower.wait_screen("tower ends");
    assert_eq!(tower.wait_exit(), Some(0));
    drop(tower);

    // The session leaves the listing.
    let mut tower = Tower::start(Options::default(), &["open", "beta-task", "--solo"]);
    tower.wait_attaches(1);
    tower.wait_screen(&format!("ATTACHED {BETA}"));
    let project = tower.home.path().join("demo");
    let left = [
        row(ALPHA, "alpha-task", &project, true),
        row(GAMMA, "gamma-stopped", &project, false),
    ];
    std::fs::write(tower.listing(), format!("[{}]", left.join(","))).unwrap();
    tower.wait_screen("beta-task is no longer listed; tower ends");
    assert_eq!(tower.wait_exit(), Some(0));
}

#[test]
fn solo_on_a_stopped_session_shows_wake_it_here() {
    let mut tower = Tower::start(Options::default(), &["open", "gamma-stopped", "--solo"]);
    tower.wait_screen("Enter wakes it here (under main, its owner)");
    tower.wait_screen(" SOLO ");
    // The list's, Home's and zoom's keys do nothing.
    tower.send(b"jkhz\t");
    thread::sleep(PAUSE);
    let text = tower.screen_text();
    assert!(text.contains("Enter wakes it here"), "{text}");
    assert!(!text.contains("alpha-task"), "{text}");
    assert!(tower.attaches().is_empty());
    tower.send(b"q");
    assert_eq!(tower.wait_exit(), Some(0));
}
