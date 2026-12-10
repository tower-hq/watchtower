//! Claude Code's permission dialog, read from a session's rendered screen
//! for `tower answer` (doc/0055).
//!
//! The dialog replaces the prompt box at the bottom of the screen
//! (reference/claude-code-cli.md, "Answering a permission prompt through an
//! attach"). [`parse`] reads it bottom-up, so that nothing in the
//! conversation above can be taken for it:
//!
//! 1. the hint line, one of whose ` · `-separated parts is `Esc to cancel`,
//!    ASCII case ignored (first up to 2.1.336, last from 2.1.339, lowercase
//!    `esc to cancel` from 2.1.341), directly above the bottom rule (a row of
//!    `─` from column 0, the session name inside);
//! 2. above it, after blank rows and an `↑ N more lines` row, the options:
//!    `^ (❯| ) (\d+)\. (.*)`, numbered from 1, with six-space continuation
//!    rows joined into the label by single spaces;
//! 3. directly above the options, the question: a row ending in `?`;
//! 4. the dialog's top: the nearest row above the question made only of `─`
//!    and as wide as the bottom rule. When there is none, the screen begins
//!    inside the dialog: its top is cut off.
//!
//! The dialog's text is every row from below its top to the question, with
//! the `│ ` gutters of a long command and the `╌` rules left out. `--expect`
//! matches against that text with all whitespace removed ([`Dialog::shows`]),
//! as a path or command too long for its row is cut mid-word.

use serde::Serialize;

/// The part of the hint row under the options that marks it: the row is
/// parts separated by [`HINT_SEPARATOR`], and this is one of them, compared
/// with ASCII case ignored (2.1.341 writes it `esc to cancel`).
pub const HINT: &str = "Esc to cancel";
/// What separates the parts of the hint row.
const HINT_SEPARATOR: &str = " · ";

/// The full-width rules above and below the dialog.
const RULE: char = '─';
/// The dashed rules around a command or a file's content.
const DASHED: char = '╌';
/// The gutter in front of each row of a command too long for one row.
const GUTTER: char = '│';
/// The highlight in front of the selected option.
const HIGHLIGHT: char = '❯';
/// How far a continuation row of an option is indented.
const CONTINUATION: &str = "      ";
/// The most rows the question may wrap over.
const QUESTION_ROWS: usize = 3;

/// One numbered option of the dialog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Choice {
    /// Its number, the key that chooses it.
    pub number: u32,
    /// Its label, continuation rows joined by single spaces.
    pub label: String,
}

impl Choice {
    /// Whether tower may press it: only an option labelled exactly `Yes` or
    /// `No`. Every other one writes a permission rule or changes the
    /// session's permission mode, which doc/0016 forbids tower to cause.
    pub fn pressable(&self) -> bool {
        self.label == "Yes" || self.label == "No"
    }
}

/// The permission dialog on a screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dialog {
    /// Its text rows from below its top down to the question, trimmed, with
    /// the gutters stripped and the dashed rules and blank rows left out.
    pub lines: Vec<String>,
    /// The question, e.g. `Do you want to proceed?`.
    pub question: String,
    /// The options, numbered from 1.
    pub options: Vec<Choice>,
    /// `N` of an `↑ N more lines` row.
    pub more_lines: Option<u32>,
    /// Whether the top rule is on the screen.
    pub top_rule: bool,
}

impl Dialog {
    /// Whether the dialog's top is not on the screen: taller than the
    /// session's terminal.
    pub fn cut_off(&self) -> bool {
        self.more_lines.is_some() || !self.top_rule
    }

    /// The option numbered `number`.
    pub fn option(&self, number: u32) -> Option<&Choice> {
        self.options.iter().find(|c| c.number == number)
    }

    /// The option labelled exactly `label`.
    pub fn labelled(&self, label: &str) -> Option<&Choice> {
        self.options.iter().find(|c| c.label == label)
    }

    /// Whether the dialog's text contains `expected`, with all whitespace
    /// removed from both.
    pub fn shows(&self, expected: &str) -> bool {
        let wanted = compact(expected);
        compact(&self.lines.concat()).contains(&wanted)
    }
}

/// `text` without any whitespace.
pub fn compact(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// The permission dialog on the screen whose rows (top to bottom, as
/// `vt100` gives them) are `rows`; `None` when there is none.
pub fn parse<S: AsRef<str>>(rows: &[S]) -> Option<Dialog> {
    let rows: Vec<&str> = rows.iter().map(|r| r.as_ref().trim_end()).collect();
    let (hint, width) = find_hint(&rows)?;

    let mut at = hint;
    let mut more_lines = None;
    while at > 0 {
        let row = rows[at - 1];
        if row.trim().is_empty() {
            at -= 1;
        } else if let Some(n) = more_lines_count(row) {
            more_lines = Some(n);
            at -= 1;
        } else {
            break;
        }
    }

    // Options, bottom-up: continuation rows come before their option.
    let mut options = Vec::new();
    let mut pending: Vec<&str> = Vec::new();
    while at > 0 {
        let row = rows[at - 1];
        if let Some((number, first)) = option_row(row) {
            let mut parts = vec![first.trim()];
            parts.extend(pending.drain(..).rev().map(str::trim));
            options.push(Choice {
                number,
                label: parts.join(" "),
            });
            at -= 1;
        } else if is_continuation(row) {
            pending.push(row);
            at -= 1;
        } else {
            break;
        }
    }
    if options.is_empty() || !pending.is_empty() {
        return None;
    }
    options.reverse();
    if options.iter().zip(1u32..).any(|(c, n)| c.number != n) {
        return None;
    }

    // The question, directly above the options.
    let question_at = at.checked_sub(1)?;
    if !rows[question_at].trim().ends_with('?') {
        return None;
    }
    let question = question_text(&rows, question_at);

    let top = (0..question_at)
        .rev()
        .find(|&i| is_top_rule(rows[i], width));
    let first = top.map_or(0, |t| t + 1);
    let lines = rows[first..=question_at]
        .iter()
        .filter_map(|row| text_line(row))
        .collect();
    Some(Dialog {
        lines,
        question,
        options,
        more_lines,
        top_rule: top.is_some(),
    })
}

/// The hint row and the width of the bottom rule below it: the lowest
/// [`is_hint`] row whose next non-blank row is a bottom rule.
fn find_hint(rows: &[&str]) -> Option<(usize, usize)> {
    (0..rows.len()).rev().find_map(|i| {
        if !is_hint(rows[i]) {
            return None;
        }
        let below = rows[i + 1..].iter().find(|r| !r.trim().is_empty())?;
        is_bottom_rule(below).then(|| (i, below.chars().count()))
    })
}

/// A hint row: one of its ` · `-separated parts is [`HINT`], ASCII case
/// ignored, e.g. `Esc to cancel · Tab to amend` (up to 2.1.336), `Tab to
/// amend · ctrl+x r to report unwanted prompt · Esc to cancel` (2.1.339) or
/// `tab to amend · ctrl+x r to report unwanted prompt · esc to cancel`
/// (2.1.341).
fn is_hint(row: &str) -> bool {
    row.trim()
        .split(HINT_SEPARATOR)
        .any(|part| part.trim().eq_ignore_ascii_case(HINT))
}

/// A rule from column 0 to the row's end, with the session name inside
/// (`──── name ─`) or without.
pub(crate) fn is_bottom_rule(row: &str) -> bool {
    row.starts_with(RULE) && row.ends_with(RULE) && row.chars().filter(|&c| c == RULE).count() >= 4
}

/// A row of `─` alone, as wide as the bottom rule (one column of slack).
pub(crate) fn is_top_rule(row: &str, width: usize) -> bool {
    let n = row.chars().count();
    !row.is_empty() && row.chars().all(|c| c == RULE) && n + 1 >= width && n <= width + 1
}

/// `N` of `↑ N more lines`.
fn more_lines_count(row: &str) -> Option<u32> {
    let rest = row.trim().strip_prefix('↑')?.trim_start();
    let (n, words) = rest.split_once(' ')?;
    matches!(words, "more lines" | "more line").then_some(())?;
    n.parse().ok()
}

/// `(number, label)` of a row ` ❯ 1. Yes` or `   2. No`.
fn option_row(row: &str) -> Option<(u32, &str)> {
    let rest = row.strip_prefix(' ')?;
    let rest = rest
        .strip_prefix(HIGHLIGHT)
        .or_else(|| rest.strip_prefix(' '))?;
    let rest = rest.strip_prefix(' ')?;
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 || digits > 2 {
        return None;
    }
    let number = rest[..digits].parse().ok()?;
    let label = rest[digits..].strip_prefix(". ")?;
    (!label.trim().is_empty()).then_some((number, label))
}

/// A row that continues an option's label: indented by exactly six spaces.
fn is_continuation(row: &str) -> bool {
    row.strip_prefix(CONTINUATION)
        .and_then(|rest| rest.chars().next())
        .is_some_and(|c| !c.is_whitespace())
}

/// The question: its last row, with the rows above it up to a dashed rule
/// when the question wrapped (at most [`QUESTION_ROWS`] rows). Without a
/// dashed rule above it, only the last row: what is above is the dialog's
/// description, not the question.
fn question_text(rows: &[&str], last: usize) -> String {
    let mut first = last;
    while first > 0 && last + 1 - first < QUESTION_ROWS {
        let above = rows[first - 1].trim();
        if above.is_empty() || is_dashed(above) {
            break;
        }
        first -= 1;
    }
    let bounded = first == 0 || is_dashed(rows[first - 1].trim());
    let from = if bounded { first } else { last };
    let parts: Vec<&str> = rows[from..=last].iter().map(|r| r.trim()).collect();
    parts.join(" ")
}

fn is_dashed(row: &str) -> bool {
    !row.is_empty() && row.chars().all(|c| c == DASHED)
}

/// A row of the dialog's text: trimmed, without its gutter; `None` for a
/// blank row or a dashed rule.
fn text_line(row: &str) -> Option<String> {
    let text = row.trim();
    if text.is_empty() || is_dashed(text) {
        return None;
    }
    let text = match text.strip_prefix(GUTTER) {
        Some(rest) => rest.trim_start(),
        None => text,
    };
    (!text.is_empty()).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<String> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/permission")
            .join(name);
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn labels(d: &Dialog) -> Vec<(u32, &str)> {
        d.options
            .iter()
            .map(|c| (c.number, c.label.as_str()))
            .collect()
    }

    #[test]
    fn reads_the_wide_bash_prompt() {
        let d = parse(&fixture("bash-wide.txt")).expect("a dialog");
        assert_eq!(d.question, "Do you want to proceed?");
        assert_eq!(
            labels(&d),
            vec![
                (1, "Yes"),
                (
                    2,
                    "Yes, and always allow access to \
                     /home/user/projects/demo-app/services/billing-api/workers/queue-jobs from \
                     this project"
                ),
                (
                    3,
                    "Yes, and switch to auto mode · auto mode handles these prompts for you"
                ),
                (4, "No"),
            ]
        );
        assert_eq!(
            d.lines,
            vec![
                "Bash command",
                "Tip: auto mode handles these prompts for you — choose \"switch to auto mode\" below",
                "Create empty a.txt and confirm it exists",
                "touch a.txt && ls -l a.txt",
                "Do you want to proceed?",
            ]
        );
        assert!(d.top_rule && !d.cut_off());
        assert!(d.shows("touch a.txt"));
        assert!(d.shows("touch   a.txt &&\nls"));
        assert!(!d.shows("rm a.txt"));
        let pressable: Vec<u32> = d
            .options
            .iter()
            .filter(|c| c.pressable())
            .map(|c| c.number)
            .collect();
        assert_eq!(pressable, vec![1, 4]);
        assert_eq!(d.labelled("No").map(|c| c.number), Some(4));
    }

    #[test]
    fn reads_the_narrow_bash_prompt_with_wrapped_options() {
        let d = parse(&fixture("bash-narrow.txt")).expect("a dialog");
        assert_eq!(d.options.len(), 4);
        // A path cut mid-word gets a space where the row ended.
        assert_eq!(
            d.options[1].label,
            "Yes, and always allow access to /home/user/projects/d \
             emo-app/services/billing-api/workers/queue-jobs from this project"
        );
        assert_eq!(
            d.options[2].label,
            "Yes, and switch to auto mode · auto mode handles these prompts for you"
        );
        assert_eq!(d.option(4).unwrap().label, "No");
        assert!(d.top_rule && !d.cut_off());
        assert_eq!(d.lines[0], "Bash command");
        // The tip wrapped over two rows; whitespace does not count.
        assert!(d.shows("choose \"switch to auto mode\" below"));
    }

    #[test]
    fn reads_the_write_prompt_with_three_options() {
        for name in ["write-wide.txt", "write-narrow.txt"] {
            let d = parse(&fixture(name)).expect(name);
            assert_eq!(d.question, "Do you want to create b.txt?", "{name}");
            assert_eq!(d.options.len(), 3, "{name}");
            assert_eq!(d.labelled("Yes").map(|c| c.number), Some(1), "{name}");
            assert_eq!(d.labelled("No").map(|c| c.number), Some(3), "{name}");
            assert!(
                d.options[1]
                    .label
                    .starts_with("Yes, and switch to accept edits")
            );
            assert!(!d.options[1].pressable());
            assert_eq!(d.lines[..2], ["Create file", "b.txt"], "{name}");
            assert!(d.lines.contains(&"1 hello".to_owned()), "{name}");
            // The conversation above the dialog is not part of it.
            assert!(!d.shows("Write(b.txt)"), "{name}");
        }
    }

    #[test]
    fn strips_the_gutters_of_a_long_command() {
        let d = parse(&fixture("long-wide.txt")).expect("a dialog");
        assert!(d.lines.contains(
            &"mkdir -p some/rather/long/nested/folder/for/testing/the/wrapping/of/commands && touch"
                .to_owned()
        ));
        assert!(d.lines.iter().all(|l| !l.starts_with('│')));
        assert!(d.shows(
            "touch some/rather/long/nested/folder/for/testing/the/wrapping/of/commands/d.txt"
        ));
        assert!(
            d.options[1]
                .label
                .starts_with("Yes, and don't ask again for mkdir")
        );
        assert!(!d.cut_off());
    }

    #[test]
    fn a_cut_off_top_still_reads_the_options() {
        let d = parse(&fixture("long-narrow.txt")).expect("a dialog");
        assert_eq!(d.more_lines, Some(4));
        assert!(!d.top_rule && d.cut_off());
        assert_eq!(d.question, "Do you want to proceed?");
        assert_eq!(d.options.len(), 4);
        assert_eq!(d.option(4).unwrap().label, "No");
        assert_eq!(d.lines[0], "Create nested directory and touch d.txt file");
        // Cut mid-word across three gutter rows.
        assert!(d.shows(
            "touch some/rather/long/nested/folder/for/testing/the/wrapping/of/commands/d.txt"
        ));
        // The title is above the screen.
        assert!(!d.shows("Bash command"));
    }

    #[test]
    fn a_numbered_list_in_the_conversation_is_not_the_dialog() {
        let mut rows = fixture("bash-wide.txt");
        // A reply above the dialog that looks like options and a question.
        let at = rows
            .iter()
            .position(|r| r.starts_with("● Running"))
            .unwrap();
        for (i, line) in [
            " Which one do you want?",
            " ❯ 1. Yes",
            "   2. No",
            "",
            " Esc to cancel",
        ]
        .iter()
        .enumerate()
        {
            rows.insert(at + i, (*line).to_owned());
        }
        let d = parse(&rows).expect("the real dialog");
        assert_eq!(d.options.len(), 4);
        assert_eq!(d.lines[0], "Bash command");

        // Without the dialog, the list alone is nothing.
        let end = rows.iter().position(|r| r == " Bash command").unwrap() - 1;
        rows.truncate(end);
        rows.push("─".repeat(100) + " name ─");
        assert_eq!(parse(&rows), None);
    }

    #[test]
    fn reads_a_prompt_a_hook_asked_for_with_esc_last_in_the_hint() {
        // 2.1.339, auto mode, a `PreToolUse` hook answering "ask" for Bash:
        // the hint ends with `Esc to cancel`.
        let d = parse(&fixture("hook-wide.txt")).expect("a dialog");
        assert_eq!(d.question, "Do you want to proceed?");
        assert_eq!(labels(&d), vec![(1, "Yes"), (2, "No")]);
        assert_eq!(
            d.lines,
            vec![
                "Bash command",
                "Create empty file a.txt",
                "touch a.txt",
                "Hook PreToolUse:Bash requires confirmation for this command:",
                "check by hand [settings]",
                "settings.json to update hooks",
                "Do you want to proceed?",
            ]
        );
        assert!(d.top_rule && !d.cut_off());
        assert!(d.shows("touch a.txt"));
        assert!(d.options.iter().all(Choice::pressable));

        // Narrow, the hint drops its middle part and still ends with it.
        let d = parse(&fixture("hook-narrow.txt")).expect("a dialog");
        assert_eq!(labels(&d), vec![(1, "Yes"), (2, "No")]);
        assert!(d.top_rule && !d.cut_off());
        assert!(d.shows("Hook PreToolUse:Bash requires confirmation for this command:"));
    }

    #[test]
    fn reads_a_plain_prompt_of_the_newer_hint_order() {
        // 2.1.339, manual mode: the same hint order, and no tip row.
        let d = parse(&fixture("plain-wide.txt")).expect("a dialog");
        assert_eq!(d.options.len(), 4);
        assert_eq!(d.labelled("Yes").map(|c| c.number), Some(1));
        assert_eq!(d.labelled("No").map(|c| c.number), Some(4));
        assert_eq!(
            d.lines,
            vec![
                "Bash command",
                "Create empty file b.txt",
                "touch b.txt",
                "Do you want to proceed?"
            ]
        );
        assert!(d.top_rule && !d.cut_off());
    }

    #[test]
    fn reads_the_lowercase_hint_of_2_1_341() {
        // 2.1.341, default mode: the hint row is lowercase.
        let d = parse(&fixture("bash-lower-wide.txt")).expect("a dialog");
        assert_eq!(d.question, "Do you want to proceed?");
        assert_eq!(
            labels(&d),
            vec![
                (1, "Yes"),
                (
                    2,
                    "Yes, and always allow access to /home/user/projects/demo-app from this project"
                ),
                (
                    3,
                    "Yes, and switch to auto mode · auto mode handles these prompts for you"
                ),
                (4, "No"),
            ]
        );
        assert_eq!(
            d.lines,
            vec![
                "Bash command",
                "Create empty file named probe-file",
                "touch probe-file",
                "Do you want to proceed?",
            ]
        );
        assert!(d.top_rule && !d.cut_off());
        assert!(d.shows("touch probe-file"));
        assert!(!d.shows("rm probe-file"));
        let pressable: Vec<u32> = d
            .options
            .iter()
            .filter(|c| c.pressable())
            .map(|c| c.number)
            .collect();
        assert_eq!(pressable, vec![1, 4]);
        assert_eq!(d.labelled("Yes").map(|c| c.number), Some(1));
        assert_eq!(d.labelled("No").map(|c| c.number), Some(4));
    }

    /// A rule of `width` columns, with `name` inside when given, as the
    /// bottom rule carries the session name.
    fn rule(width: usize, name: Option<&str>) -> String {
        match name {
            Some(name) => "─".repeat(width - name.chars().count() - 4) + &format!(" {name} ─"),
            None => "─".repeat(width),
        }
    }

    #[test]
    fn reads_the_lowercase_screens_a_companion_app_reported() {
        // 2.1.341, as a companion app reported them (made-up paths, rules
        // 80 wide). A Bash prompt in default mode, its last rows only.
        let dashed = "╌".repeat(80);
        let mut rows = vec![
            " Touch the probe file at the given path".to_owned(),
            dashed.clone(),
            " touch ~/workspace/demo/probe/touched".to_owned(),
            dashed.clone(),
            " Do you want to proceed?".to_owned(),
            " ❯ 1. Yes".to_owned(),
            "   2. Yes, and always allow access to ~/workspace/demo/probe from this".to_owned(),
            "      project".to_owned(),
            "   3. Yes, and switch to auto mode · auto mode handles these prompts for you"
                .to_owned(),
            "   4. No".to_owned(),
            " tab to amend · ctrl+x r to report unwanted prompt · esc to cancel".to_owned(),
            rule(80, Some("probe")),
        ];
        let d = parse(&rows).expect("a dialog");
        assert_eq!(d.question, "Do you want to proceed?");
        assert_eq!(
            labels(&d),
            vec![
                (1, "Yes"),
                (
                    2,
                    "Yes, and always allow access to ~/workspace/demo/probe from this project"
                ),
                (
                    3,
                    "Yes, and switch to auto mode · auto mode handles these prompts for you"
                ),
                (4, "No"),
            ]
        );
        assert!(d.shows("touch ~/workspace/demo/probe/touched"));
        assert_eq!(d.labelled("No").map(|c| c.number), Some(4));
        // Its top is not among these rows.
        assert!(!d.top_rule && d.cut_off());
        rows.splice(0..0, [rule(80, None), " Bash command".to_owned()]);
        let d = parse(&rows).expect("a dialog");
        assert!(d.top_rule && !d.cut_off());
        assert_eq!(
            d.lines[..2],
            ["Bash command", "Touch the probe file at the given path"]
        );

        // A Bash prompt a `PreToolUse` hook asked for, in auto mode.
        let rows = [
            rule(80, None),
            " Bash command".to_owned(),
            " Print the probe string".to_owned(),
            String::new(),
            dashed.clone(),
            " echo probe-ok".to_owned(),
            dashed,
            String::new(),
            " │ Hook PreToolUse:Bash requires confirmation for this command:".to_owned(),
            " │ probe: ask before any command [settings]".to_owned(),
            " settings.json to update hooks".to_owned(),
            String::new(),
            " Do you want to proceed?".to_owned(),
            " ❯ 1. Yes".to_owned(),
            "   2. No".to_owned(),
            String::new(),
            " tab to amend · ctrl+x r to report unwanted prompt · esc to cancel".to_owned(),
            rule(80, Some("probe")),
        ];
        let d = parse(&rows).expect("a dialog");
        assert_eq!(d.question, "Do you want to proceed?");
        assert_eq!(labels(&d), vec![(1, "Yes"), (2, "No")]);
        assert!(d.options.iter().all(Choice::pressable));
        assert_eq!(
            d.lines,
            vec![
                "Bash command",
                "Print the probe string",
                "echo probe-ok",
                "Hook PreToolUse:Bash requires confirmation for this command:",
                "probe: ask before any command [settings]",
                "settings.json to update hooks",
                "Do you want to proceed?",
            ]
        );
        assert!(d.top_rule && !d.cut_off());
        assert!(d.shows("echo probe-ok"));
    }

    #[test]
    fn the_hint_is_esc_to_cancel_among_its_parts() {
        // The order up to 2.1.336, wide and narrow.
        assert!(is_hint(
            " Esc to cancel · Tab to amend · ctrl+x r to report unwanted prompt"
        ));
        assert!(is_hint(" Esc to cancel · Tab to amend"));
        // 2.1.339's order, wide and narrow.
        assert!(is_hint(
            " Tab to amend · ctrl+x r to report unwanted prompt · Esc to cancel"
        ));
        assert!(is_hint(" Tab to amend · Esc to cancel"));
        assert!(is_hint("Esc to cancel"));
        // 2.1.341's: the same parts, lowercase. Any ASCII case will do.
        assert!(is_hint(
            " tab to amend · ctrl+x r to report unwanted prompt · esc to cancel"
        ));
        assert!(is_hint(" tab to amend · esc to cancel"));
        assert!(is_hint(" ESC TO CANCEL"));
        // A sentence that only mentions it is not a part of its own.
        assert!(!is_hint(" Press Esc to cancel · or Tab to amend"));
        assert!(!is_hint(" Tab to amend · then Esc to cancel it"));
        assert!(!is_hint(" Esc to cancelled"));
        assert!(!is_hint(" press esc to cancel · or tab to amend"));
        assert!(!is_hint(" tab to amend · then esc to cancel it"));
        assert!(!is_hint(" esc to cancelled"));
        assert!(!is_hint(" esc  to cancel"));
        assert!(!is_hint(""));
    }

    #[test]
    fn a_hint_in_the_conversation_is_not_the_dialog_in_any_order_or_case() {
        for (name, hint) in [
            ("hook-wide.txt", " Esc to cancel · Tab to amend"),
            ("hook-wide.txt", " Tab to amend · Esc to cancel"),
            ("bash-lower-wide.txt", " tab to amend · esc to cancel"),
            ("bash-lower-wide.txt", " esc to cancel"),
        ] {
            let real = parse(&fixture(name)).expect(name);
            let mut rows = fixture(name);
            let at = rows.iter().position(|r| r.contains("Running")).unwrap();
            for (i, line) in [
                " Do you want to proceed?",
                " ❯ 1. Yes",
                "   2. No",
                "",
                hint,
            ]
            .iter()
            .enumerate()
            {
                rows.insert(at + i, (*line).to_owned());
            }
            // The real dialog below is the one read.
            assert_eq!(parse(&rows).as_ref(), Some(&real), "{name}: {hint}");

            // Without it, the copy in the conversation has no bottom rule
            // right below its hint, so it is nothing.
            let end = rows
                .iter()
                .rposition(|r| r.chars().all(|c| c == RULE) && !r.is_empty())
                .unwrap();
            rows.truncate(end);
            rows.push("─".repeat(100) + " name ─");
            assert_eq!(parse(&rows), None, "{name}: {hint}");
        }
    }

    #[test]
    fn other_screens_have_no_dialog() {
        assert_eq!(parse(&fixture("trust.txt")), None);
        assert_eq!(parse(&fixture("queued.txt")), None);
        assert_eq!(parse::<&str>(&[]), None);
        // The question tool's dialog has another hint.
        let question = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/logs/question.screen.txt"),
        )
        .unwrap();
        let rows: Vec<&str> = question.lines().collect();
        assert_eq!(parse(&rows), None);
        // The question dialogs and plan approval end their hint with `Esc to
        // cancel` (2.1.339) or `esc to cancel` (2.1.341) above the bottom
        // rule too; their options differ.
        for name in [
            "one-wide.txt",
            "long-narrow.txt",
            "two-fruit-wide.txt",
            "two-review-wide.txt",
            "multi-wide.txt",
            "plan-wide.txt",
            "plan-narrow.txt",
            "two-colour-lower-wide.txt",
            "two-fruit-lower-wide.txt",
            "two-submit-lower-wide.txt",
            "plan-lower-wide.txt",
        ] {
            let text = std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/question")
                    .join(name),
            )
            .unwrap();
            let rows: Vec<&str> = text.lines().collect();
            assert_eq!(parse(&rows), None, "{name}");
        }
    }

    #[test]
    fn options_must_be_numbered_from_one() {
        let rows = [
            " Do you want to proceed?",
            "   2. Yes",
            "   3. No",
            "",
            " Esc to cancel",
            "──────────── name ─",
        ];
        assert_eq!(parse(&rows), None);
        let rows = [
            "───────────────────",
            " Do you want to proceed?",
            " ❯ 1. Yes",
            "   2. No",
            "",
            " Esc to cancel",
            "──────────── name ─",
        ];
        let d = parse(&rows).unwrap();
        assert!(d.top_rule && !d.cut_off());
        assert_eq!(d.lines, vec!["Do you want to proceed?"]);
    }

    #[test]
    fn reads_the_more_lines_row() {
        assert_eq!(more_lines_count(" ↑ 4 more lines"), Some(4));
        assert_eq!(more_lines_count(" ↑ 1 more line"), Some(1));
        assert_eq!(more_lines_count(" ↑ more lines"), None);
        assert_eq!(option_row(" ❯ 1. Yes"), Some((1, "Yes")));
        assert_eq!(option_row("   4. No"), Some((4, "No")));
        assert_eq!(option_row("      project"), None);
        assert_eq!(option_row(" 1. Yes"), None);
    }
}
