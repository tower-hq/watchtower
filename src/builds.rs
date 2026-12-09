//! Claude Code builds (doc/0057): the one a session's process runs and the
//! one an account's command runs now.
//!
//! Claude Code updates itself, and a background session keeps running the
//! build it started on while every new command runs the installed one.
//!
//! - **A session's build** is the file name of the target of
//!   `/proc/<pid>/exe` ([`of_process`]): the native binary lives at
//!   `…/claude/versions/<version>` (reference/claude-code-cli.md). The link
//!   is the one the pid-reuse guard already reads (doc/0017), and it is read
//!   only for a pid that guard accepted. A path that is not versioned (e.g.
//!   `node` for an npm install), an unreadable link or another system gives
//!   nothing.
//! - **The installed build** is the first word of `<command> --version`
//!   (`2.1.340 (Claude Code)`), run through the [`CliRunner`] like every
//!   other call, with a short timeout ([`VERSION_TIMEOUT`]).
//!
//! Either is kept only when it looks like a version ([`is_version`]).

use std::path::Path;
use std::time::Duration;

use crate::cli::CliRunner;
use crate::config::Account;
use crate::merge::{EnvironReader, strip_deleted};

/// How long `<command> --version` may take. It prints in about 10 ms; the
/// bound only matters when something is wrong.
pub const VERSION_TIMEOUT: Duration = Duration::from_secs(3);

/// Whether `text` looks like a Claude Code version: `^\d+\.\d+\.\d+`, then
/// nothing, or a suffix that starts with `-`, `+` or `.` and holds only
/// ASCII letters, digits and `.-+_`.
pub fn is_version(text: &str) -> bool {
    let mut rest = text;
    for part in 0..3 {
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        if digits == 0 {
            return false;
        }
        rest = &rest[digits..];
        if part < 2 {
            match rest.strip_prefix('.') {
                Some(r) => rest = r,
                None => return false,
            }
        }
    }
    match rest.chars().next() {
        None => true,
        Some('-' | '+' | '.') => {
            rest.len() > 1
                && rest
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
        }
        Some(_) => false,
    }
}

/// The build named by the target of a process's `exe` link: its file name,
/// without the ` (deleted)` Linux appends once the file was removed while
/// the process runs, when that looks like a version.
pub fn of_exe(target: &Path) -> Option<String> {
    let name = strip_deleted(target).file_name()?.to_str()?;
    is_version(name).then(|| name.to_owned())
}

/// The build `<command> --version` printed: its first word, when that looks
/// like a version.
pub fn of_version_output(stdout: &str) -> Option<String> {
    let first = stdout.split_whitespace().next()?;
    is_version(first).then(|| first.to_owned())
}

/// The build of the live process `pid`, from its `exe` link. The caller has
/// checked that the pid is the session's (doc/0017).
pub fn of_process(environ: &dyn EnvironReader, pid: u32) -> Option<String> {
    of_exe(&environ.exe(pid).ok()?)
}

/// The build `account`'s command runs now: `<command> --version` through
/// `runner` (its timeout applies). `None` when it fails, times out or
/// prints something else.
pub fn installed(runner: &CliRunner, account: &Account) -> Option<String> {
    let out = runner.run(account, ["--version"]).ok()?;
    if !out.success() {
        return None;
    }
    of_version_output(&out.stdout_text())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn versions_look_like_versions() {
        for good in [
            "2.1.340",
            "10.0.1",
            "2.1.340-beta.1",
            "2.1.340+build.7",
            "1.2.3.4",
        ] {
            assert!(is_version(good), "{good}");
        }
        for bad in [
            "",
            "2.1",
            "2.1.",
            "v2.1.340",
            "2.1.340-",
            "2.1.340 (Claude Code)",
            "2.1.x",
            "node",
            "claude",
            "2.1.340/x",
        ] {
            assert!(!is_version(bad), "{bad}");
        }
    }

    #[test]
    fn reads_the_build_from_the_exe_target() {
        let exe = |p: &str| of_exe(&PathBuf::from(p));
        assert_eq!(
            exe("/home/user/.local/share/claude/versions/2.1.340").as_deref(),
            Some("2.1.340")
        );
        // An old build whose file an update removed.
        assert_eq!(
            exe("/home/user/.local/share/claude/versions/2.1.339 (deleted)").as_deref(),
            Some("2.1.339")
        );
        assert_eq!(exe("/usr/bin/node"), None);
        assert_eq!(exe("/home/user/.local/bin/claude"), None);
        assert_eq!(exe("/"), None);
    }

    #[test]
    fn reads_the_build_from_version_output() {
        assert_eq!(
            of_version_output("2.1.340 (Claude Code)\n").as_deref(),
            Some("2.1.340")
        );
        assert_eq!(
            of_version_output("\n  2.1.316\n").as_deref(),
            Some("2.1.316")
        );
        assert_eq!(of_version_output(""), None);
        assert_eq!(of_version_output("[{\"id\": 1}]"), None);
        assert_eq!(of_version_output("Claude Code 2.1.340"), None);
    }

    #[test]
    fn no_process_information_gives_no_build() {
        assert_eq!(of_process(&crate::merge::NoProcessInfo, 42), None);
    }
}
