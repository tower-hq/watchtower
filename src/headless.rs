//! A Claude Code client in a pseudo-terminal that nobody sees, for
//! `tower answer` and `tower send` (doc/0055): the workspace style's PTY
//! client and its `vt100` screen ([`crate::embed`], doc/0045), used without a
//! pane. Its child gets `TERM=xterm-256color` and none of the variables that
//! name a terminal, as in the pane; tower reads the rendered screen and
//! writes only the keys it decides on, never a mouse sequence.
//!
//! The PTY has the session's **current size**, read as doc/0025 reads it
//! ([`session_size`]), so an attach changes nothing for the other clients:
//! the session's terminal takes the last client's size. When the size cannot
//! be read, 50 × 200, the size of a session no client attached yet.
//!
//! [`Headless::close`] hangs up the client and reaps it; the session keeps
//! running (reference/claude-code-cli.md).

use std::io;
use std::time::{Duration, Instant};

use crate::cli::CommandLine;
use crate::embed::{CLOSE_WAIT, ClientEvent, Embed, OpenSpec, PaneScreen};
use crate::merge::parse_start_ticks;
use crate::ptysize::{self, TerminalReader, TtyProbe};

/// The size of a session's terminal before any client attached, as
/// `(rows, cols)` (reference/claude-code-cli.md).
pub const FALLBACK_SIZE: (u16, u16) = (50, 200);

/// How often the screen or the listing is looked at while waiting.
pub const STEP: Duration = Duration::from_millis(50);

/// The terminal size of the live session process `pid`, as `(rows, cols)`,
/// read as doc/0025 reads it; [`FALLBACK_SIZE`] when it cannot be. The
/// listing that named the pid was just read, so the start ticks of its
/// `stat` stand for the pid-reuse guard's (doc/0017).
pub fn session_size(reader: &dyn TerminalReader, pid: Option<u32>) -> (u16, u16) {
    let size = pid.and_then(|pid| {
        let start_ticks = parse_start_ticks(&reader.stat(pid).ok()?)?;
        ptysize::session_size(reader, TtyProbe { pid, start_ticks })
    });
    size.unwrap_or(FALLBACK_SIZE)
}

/// How a client ended, as [`Headless::end`] tells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientEnd {
    /// Its exit code; `None` when it could not start, was ended by a signal
    /// or its folder was gone.
    pub code: Option<i32>,
    /// The screen's rows, read once it had ended, so they hold all it
    /// printed.
    pub rows: Vec<String>,
    /// [`ending`]: how it ended and the last rows, on one line.
    pub how: String,
}

impl ClientEnd {
    /// Whether it exited with a code other than 0.
    pub fn exited_non_zero(&self) -> bool {
        self.code.is_some_and(|c| c != 0)
    }
}

/// One client in a PTY, its screen and how it ended.
pub struct Headless {
    embed: Embed,
    screen: PaneScreen,
    ended: Option<ClientEvent>,
}

impl Headless {
    /// Starts `line` in a PTY of `size` (`(rows, cols)`). With `needs_cwd`
    /// nothing starts unless `line`'s folder exists, and [`Headless::ended`]
    /// says so.
    pub fn start(line: CommandLine, size: (u16, u16), needs_cwd: bool) -> io::Result<Headless> {
        let mut embed = Embed::default();
        let screen = embed.open(OpenSpec {
            generation: 1,
            line,
            rows: size.0,
            cols: size.1,
            needs_cwd,
            history: 0,
        })?;
        Ok(Headless {
            embed,
            screen,
            ended: None,
        })
    }

    /// The screen's rows, top to bottom, trailing blanks trimmed.
    pub fn rows(&self) -> Vec<String> {
        self.screen.with(|s| {
            let (_, cols) = s.size();
            s.rows(0, cols).map(|r| r.trim_end().to_owned()).collect()
        })
    }

    /// The screen's rows with each character's colour and inverse video,
    /// for the question dialog (doc/0056).
    pub fn styled_rows(&self) -> Vec<crate::question::Row> {
        self.screen.with(crate::question::rows_of)
    }

    /// Queues `bytes` for the client.
    pub fn send(&self, bytes: &[u8]) {
        self.embed.write(bytes);
    }

    /// How the client ended, once it has.
    pub fn ended(&mut self) -> Option<&ClientEvent> {
        if self.ended.is_none() {
            self.ended = self.embed.take_event();
        }
        self.ended.as_ref()
    }

    /// How the client ended, once it has, with the screen it left: the end
    /// is reported only after the last of its output was drawn.
    pub fn end(&mut self) -> Option<ClientEnd> {
        self.ended()?;
        let rows = self.rows();
        let event = self.ended.as_ref()?;
        let code = match event {
            ClientEvent::Exited { code, .. } => *code,
            _ => None,
        };
        Some(ClientEnd {
            code,
            how: ending(event, &rows),
            rows,
        })
    }

    /// Hangs up the client and waits for it to be reaped.
    pub fn close(mut self) {
        self.embed.shutdown(CLOSE_WAIT + Duration::from_millis(500));
    }
}

/// Calls `look` every [`STEP`] until it gives something or `deadline`
/// passes.
pub fn wait_for<T>(deadline: Instant, mut look: impl FnMut() -> Option<T>) -> Option<T> {
    loop {
        if let Some(found) = look() {
            return Some(found);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(STEP);
    }
}

/// What a client that ended said, for a message: its exit and the last
/// non-blank rows of its screen, on one line.
pub fn ending(event: &ClientEvent, rows: &[String]) -> String {
    let how = match event {
        ClientEvent::Failed { error, .. } => error.clone(),
        ClientEvent::Exited { code: Some(c), .. } => format!("it exited with {c}"),
        ClientEvent::Exited { code: None, .. } => "it was ended by a signal".to_owned(),
        ClientEvent::FolderGone { .. } => "its folder no longer exists".to_owned(),
    };
    let said: Vec<&str> = rows
        .iter()
        .map(|r| r.trim())
        .filter(|r| !r.is_empty())
        .collect();
    let tail = &said[said.len().saturating_sub(2)..];
    if tail.is_empty() {
        how
    } else {
        format!("{how}: {}", tail.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::NoProcessInfo;

    #[test]
    fn an_unreadable_size_falls_back_to_the_first_size() {
        assert_eq!(session_size(&NoProcessInfo, Some(42)), FALLBACK_SIZE);
        assert_eq!(session_size(&NoProcessInfo, None), FALLBACK_SIZE);
    }

    #[test]
    fn a_client_runs_in_a_pty_of_the_given_size_and_closes() {
        let line = CommandLine {
            program: "sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                "stty size; printf 'ready\\n'; exec cat".to_owned(),
            ],
            cwd: None,
        };
        let client = Headless::start(line, (30, 90), false).unwrap();
        let shown = wait_for(Instant::now() + Duration::from_secs(10), || {
            let rows = client.rows();
            rows.iter().any(|r| r == "ready").then_some(rows)
        })
        .expect("the client printed");
        assert_eq!(shown[0], "30 90");
        client.close();
    }
}
