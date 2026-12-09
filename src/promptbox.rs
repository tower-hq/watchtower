//! A session's prompt box, read from its rendered screen, for `tower send`
//! when it types the text into an attach (doc/0057).
//!
//! On Claude Code 2.1.340 the box is, bottom-up (reference/claude-code-cli.md,
//! "Sending a prompt to a background session"):
//!
//! 1. the footer, one row or more;
//! 2. the bottom rule: `─` alone, from the first column to the last;
//! 3. the input rows: the first starts with `❯` and a no-break space (or a
//!    space), each continuation row with two spaces (a blank row inside a
//!    text with empty lines counts as one);
//! 4. the top rule: `─…─ <session name> ─`, or `─` alone, as wide as the
//!    bottom rule.
//!
//! [`parse`] anchors on the bottom-most row of `─` alone. Earlier prompts in
//! the conversation start with `❯ ` too, but are not between two rules. A
//! dialog takes the box's place; the caller looks for one first
//! ([`crate::permission`], [`crate::question`]).
//!
//! **Text in the box** is any character after `❯ ` that is neither blank nor
//! drawn dim, or any continuation row. The dim placeholder (`Press up to edit
//! queued messages`) and dim suggestions are not text; typed text is drawn in
//! the normal colour. This needs the cells' looks ([`crate::question::rows_of`]).

use crate::question::Row;

/// The rules above and below the box.
const RULE: char = '─';
/// The mark in front of the first input row.
const PROMPT: char = '❯';
/// What follows the mark on 2.1.340.
const NO_BREAK_SPACE: char = '\u{a0}';
/// Where typed text starts in the first input row.
const TEXT_COLUMN: usize = 2;

/// The prompt box on a screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptBox {
    /// Whether it holds text: anything but a dim placeholder or suggestion.
    pub text: bool,
    /// How many input rows it has: one while it holds a single row or
    /// nothing.
    pub rows: usize,
}

/// The prompt box on the screen whose rows (top to bottom, with their
/// looks) are `rows`; `None` when the bottom-most rule of `─` alone is not
/// the bottom of a box.
pub fn parse(rows: &[Row]) -> Option<PromptBox> {
    let bottom = rows.iter().rposition(|r| is_plain_rule(&r.text))?;
    let width = rows[bottom].text.chars().count();
    let mut continuation = 0;
    let mut at = bottom;
    while at > 0 {
        let row = &rows[at - 1];
        if is_first_input_row(&row.text) {
            let top = at.checked_sub(2).map(|i| rows[i].text.as_str())?;
            if !is_top_rule(top, width) {
                return None;
            }
            return Some(PromptBox {
                text: continuation > 0 || holds_text(row),
                rows: continuation + 1,
            });
        }
        if !is_continuation(&row.text) {
            return None;
        }
        continuation += 1;
        at -= 1;
    }
    None
}

/// A row of `─` alone, from column 0.
fn is_plain_rule(text: &str) -> bool {
    text.chars().count() >= 4 && text.chars().all(|c| c == RULE)
}

/// The box's top rule: from column 0 to the end, `─` at both ends (the
/// session name may be inside), as wide as the bottom rule (one column of
/// slack).
fn is_top_rule(text: &str, width: usize) -> bool {
    let n = text.chars().count();
    crate::permission::is_bottom_rule(text) && n + 1 >= width && n <= width + 1
}

/// `❯`, alone or followed by a no-break space or a space.
fn is_first_input_row(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next() == Some(PROMPT) && matches!(chars.next(), None | Some(' ' | NO_BREAK_SPACE))
}

/// A row that continues the input: two spaces first, or blank.
fn is_continuation(text: &str) -> bool {
    text.is_empty() || text.starts_with("  ")
}

/// Whether the first input row holds a character after `❯ ` that is
/// neither blank nor dim.
fn holds_text(row: &Row) -> bool {
    row.text
        .chars()
        .enumerate()
        .skip(TEXT_COLUMN)
        .any(|(i, c)| !c.is_whitespace() && !row.looks.get(i).is_some_and(|l| l.dim))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::question::rows_of;

    /// The rows of a `.ansi` capture under `tests/fixtures/<dir>/`, drawn in a
    /// 40 × 120 terminal as `tmux capture-pane -p -e` saved it.
    pub(crate) fn screen(dir: &str, name: &str) -> Vec<Row> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(dir)
            .join(name);
        let text = String::from_utf8(std::fs::read(path).unwrap()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let mut parser = vt100::Parser::new(40, 120, 0);
        parser.process(lines.join("\r\n").as_bytes());
        rows_of(parser.screen())
    }

    fn send(name: &str) -> Option<PromptBox> {
        parse(&screen("send", name))
    }

    #[test]
    fn an_empty_box_holds_no_text() {
        let empty = Some(PromptBox {
            text: false,
            rows: 1,
        });
        // `❯` and a no-break space, nothing after it.
        assert_eq!(send("idle-empty.ansi"), empty);
        assert_eq!(send("after-pasted1.ansi"), empty);
        assert_eq!(send("after-queued.ansi"), empty);
        // A running turn: the `❯` is dim.
        assert_eq!(send("busy-empty.ansi"), empty);
        // The dim placeholder under a queued text is no text.
        assert_eq!(send("busy-queued.ansi"), empty);
    }

    #[test]
    fn typed_and_pasted_text_is_text() {
        assert_eq!(
            send("typed.ansi"),
            Some(PromptBox {
                text: true,
                rows: 1
            })
        );
        // Three pasted lines: three input rows.
        assert_eq!(
            send("multi-pasted.ansi"),
            Some(PromptBox {
                text: true,
                rows: 3
            })
        );
    }

    #[test]
    fn the_placeholder_counts_only_while_dim() {
        let mut rows = screen("send", "busy-queued.ansi");
        let input = rows
            .iter_mut()
            .rev()
            .find(|r| r.text.starts_with(PROMPT))
            .unwrap();
        assert!(input.text.contains("Press up to edit queued messages"));
        for look in &mut input.looks {
            look.dim = false;
        }
        assert_eq!(parse(&rows).map(|b| b.text), Some(true));
    }

    #[test]
    fn a_dialog_or_the_conversation_is_no_box() {
        for (dir, name) in [
            ("permission", "bash-wide.ansi"),
            ("permission", "write-wide.ansi"),
            ("permission", "hook-wide.ansi"),
            ("question", "one-wide.ansi"),
            ("question", "plan-wide.ansi"),
        ] {
            assert_eq!(parse(&screen(dir, name)), None, "{dir}/{name}");
        }
        assert_eq!(parse(&[]), None);
        // A past prompt in the conversation is not between two rules.
        let rows: Vec<Row> = [
            "❯ Reply with the single word READY",
            "● READY",
            "",
            "❯ an older prompt",
            "  that wrapped",
        ]
        .iter()
        .map(|t| Row::plain(t))
        .collect();
        assert_eq!(parse(&rows), None);
    }

    #[test]
    fn needs_both_rules_as_wide() {
        let rule = "─".repeat(60);
        let named = format!("{} build-demo ─", "─".repeat(47));
        let rows = |top: &str, input: &[&str]| -> Vec<Row> {
            let mut all = vec![Row::plain(top)];
            all.extend(input.iter().map(|t| Row::plain(t)));
            all.push(Row::plain(&rule));
            all.push(Row::plain("  ⏵⏵ auto mode on (shift+tab to cycle)"));
            all
        };
        let empty = Some(PromptBox {
            text: false,
            rows: 1,
        });
        assert_eq!(parse(&rows(&named, &["❯\u{a0}"])), empty);
        assert_eq!(parse(&rows(&rule, &["❯ "])), empty);
        // An empty line inside a pasted text.
        assert_eq!(
            parse(&rows(&named, &["❯\u{a0}first", "", "  third"])),
            Some(PromptBox {
                text: true,
                rows: 3
            })
        );
        // A top rule of another width, or none.
        assert_eq!(parse(&rows(&"─".repeat(30), &["❯ "])), None);
        assert_eq!(parse(&rows("Some text", &["❯ "])), None);
        // Another mark (e.g. `!` for a shell command) is no prompt box.
        assert_eq!(parse(&rows(&named, &["! ls"])), None);
    }
}
