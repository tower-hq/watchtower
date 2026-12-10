//! Claude Code's question dialog (the question tool, `AskUserQuestion`), read
//! from a session's rendered screen for `tower answer` (doc/0056), and the
//! plan approval dialog, recognised only to be refused.
//!
//! The dialog replaces the prompt box at the bottom of the screen, like the
//! permission dialog (reference/claude-code-cli.md, "Answering a question
//! through an attach"). [`parse`] reads it between two anchors:
//!
//! 1. the bottom rule (a row of `─` from column 0, the session name inside)
//!    as the screen's last non-blank row;
//! 2. the lowest row starting with `Ask` directly below a row of `─` alone
//!    as wide as the bottom rule: `Ask · <header>` for a single question,
//!    or a tab row `Ask  <header>  …  Submit` for several, the active tab
//!    in inverse video and an answered one marked ` ✔`.
//!
//! Between them, for a question: the question (rows behind a `│ ` gutter
//! when it is long), then the options `  (❯| ) N. <label>`, numbered from 1.
//! A multi-select question's labels start with `[ ] ` or `[✔] `; an answered
//! single choice ends with ` ✔`. Rows below an option are its label's
//! continuation when drawn in the label's colour, else its description. The
//! last option is Claude Code's own "Type something else", whose label is
//! the text typed into it. A multi-select question ends with an unnumbered
//! `Submit` (one question) or `Next` row. On the `Submit` tab the dialog is a
//! review: `<header>:  <answer>` rows, then `1. Submit answers`, `2. Cancel`.
//!
//! Colours and inverse video are read from the screen's cells ([`rows_of`]);
//! nothing depends on which colours the theme uses, only on which cells
//! share one.

use crate::permission::{compact, is_bottom_rule, is_top_rule};

/// The label of the "Type something else" option while nothing is typed.
pub const OTHER: &str = "Type something else";
/// The label of the review's option that submits the answers.
pub const SUBMIT_ANSWERS: &str = "Submit answers";
/// The review's answer of a question not answered yet.
pub const NOT_ANSWERED: &str = "Not answered";

const ASK: &str = "Ask";
const HIGHLIGHT: char = '❯';
const GUTTER: char = '│';
const CHECKED: &str = "[✔] ";
const UNCHECKED: &str = "[ ] ";
const ANSWERED: &str = " ✔";
const SUBMIT_TAB: &str = "Submit";

/// How a cell is drawn, as far as the dialog's and the prompt box's
/// reading needs it ([`crate::promptbox`], doc/0057). Only single fields are
/// compared, never whole looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Look {
    pub fg: vt100::Color,
    pub inverse: bool,
    /// Drawn dim (SGR 2): a placeholder or a suggestion in the prompt box,
    /// not typed text.
    pub dim: bool,
}

/// One screen row: its text, trailing blanks trimmed, and the look of each
/// of its characters.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Row {
    pub text: String,
    pub looks: Vec<Look>,
}

impl Row {
    /// A row of `text` drawn in one look.
    pub fn plain(text: &str) -> Row {
        let text = text.trim_end().to_owned();
        let looks = vec![Look::default(); text.chars().count()];
        Row { text, looks }
    }

    fn look(&self, at: usize) -> Look {
        self.looks.get(at).copied().unwrap_or_default()
    }

    /// The index of its first non-blank character.
    fn indent(&self) -> usize {
        self.text.chars().take_while(|c| *c == ' ').count()
    }
}

/// The rows of `screen`, top to bottom.
pub fn rows_of(screen: &vt100::Screen) -> Vec<Row> {
    let (rows, cols) = screen.size();
    (0..rows)
        .map(|r| {
            let mut text = String::new();
            let mut looks = Vec::new();
            for c in 0..cols {
                let Some(cell) = screen.cell(r, c) else { break };
                if cell.is_wide_continuation() {
                    continue;
                }
                let look = Look {
                    fg: cell.fgcolor(),
                    inverse: cell.inverse(),
                    dim: cell.dim(),
                };
                let contents = cell.contents();
                if contents.is_empty() {
                    text.push(' ');
                    looks.push(look);
                } else {
                    for ch in contents.chars() {
                        text.push(ch);
                        looks.push(look);
                    }
                }
            }
            let keep = text.trim_end().chars().count();
            looks.truncate(keep);
            Row {
                text: text.chars().take(keep).collect(),
                looks,
            }
        })
        .collect()
}

/// The tab row of a dialog with several questions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tabs {
    /// The questions' headers, in order.
    pub headers: Vec<String>,
    /// Whether each is marked answered (` ✔`).
    pub answered: Vec<bool>,
    /// The active tab: a question's index, or `headers.len()` for `Submit`.
    pub active: usize,
}

impl Tabs {
    /// Whether the `Submit` tab (the review) is active.
    pub fn on_review(&self) -> bool {
        self.active == self.headers.len()
    }
}

/// One numbered option of a question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// Its number, the key that chooses (or toggles) it.
    pub number: u32,
    /// Its label: continuation rows joined by single spaces, without the
    /// checkbox and the answered mark.
    pub label: String,
    /// Its description, rows joined by single spaces; empty when it has none.
    pub description: String,
    /// A multi-select option's checkbox: `Some(true)` when ticked.
    pub checked: Option<bool>,
    /// An answered single choice's mark (` ✔`).
    pub chosen: bool,
}

impl Choice {
    fn touched(&self) -> bool {
        self.chosen || self.checked == Some(true)
    }
}

/// Where the highlight (`❯`) is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spot {
    /// On the option with this number.
    Option(u32),
    /// On a multi-select question's `Submit` or `Next` row.
    Action,
}

/// The question a dialog (or its active tab) shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub header: String,
    /// Its text, rows joined by single spaces.
    pub question: String,
    pub multi_select: bool,
    /// Its own options, numbered from 1.
    pub options: Vec<Choice>,
    /// Claude Code's "Type something else", the last number: its label is
    /// [`OTHER`] while nothing is typed into it.
    pub other: Choice,
    pub highlight: Option<Spot>,
    /// A multi-select question's `Submit` or `Next` row.
    pub action: Option<String>,
}

impl Question {
    /// Whether nothing is chosen, ticked or typed in it yet.
    pub fn untouched(&self) -> bool {
        !self.options.iter().any(Choice::touched) && !self.other.touched() && !self.typed()
    }

    /// Whether text is typed into "Type something else".
    pub fn typed(&self) -> bool {
        self.other.label != OTHER
    }

    /// Its own option numbered `number`.
    pub fn option(&self, number: u32) -> Option<&Choice> {
        self.options.iter().find(|c| c.number == number)
    }

    /// Its text for `--expect`: the header, the question, and each option's
    /// label and description.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![self.header.clone(), self.question.clone()];
        for c in &self.options {
            lines.push(c.label.clone());
            if !c.description.is_empty() {
                lines.push(c.description.clone());
            }
        }
        lines
    }
}

/// The `Submit` tab of a dialog with several questions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Review {
    /// Each question's header and answer as listed ([`NOT_ANSWERED`] when
    /// it has none).
    pub answers: Vec<(String, String)>,
    /// The number of the option labelled [`SUBMIT_ANSWERS`].
    pub submit: Option<u32>,
}

/// What the dialog shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum View {
    Question(Question),
    Review(Review),
}

/// The question dialog on a screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dialog {
    /// The tab row; `None` for a single question.
    pub tabs: Option<Tabs>,
    pub view: View,
}

impl Dialog {
    /// The question shown, if it is not the review.
    pub fn question(&self) -> Option<&Question> {
        match &self.view {
            View::Question(q) => Some(q),
            View::Review(_) => None,
        }
    }

    /// The active tab's index; 0 for a single question.
    pub fn active(&self) -> usize {
        self.tabs.as_ref().map_or(0, |t| t.active)
    }

    /// How many questions it has.
    pub fn count(&self) -> usize {
        self.tabs.as_ref().map_or(1, |t| t.headers.len())
    }
}

/// The question dialog on the screen whose rows are `rows`; `None` when
/// there is none.
pub fn parse(rows: &[Row]) -> Option<Dialog> {
    let bottom = rows.iter().rposition(|r| !r.text.trim().is_empty())?;
    if !is_bottom_rule(&rows[bottom].text) {
        return None;
    }
    let width = rows[bottom].text.chars().count();
    let ask = (1..bottom)
        .rev()
        .find(|&i| is_top_rule(&rows[i - 1].text, width) && ask_kind(&rows[i].text).is_some())?;
    let body = &rows[ask + 1..bottom];
    match ask_kind(&rows[ask].text)? {
        AskRow::One(header) => Some(Dialog {
            tabs: None,
            view: View::Question(question(body, header)?),
        }),
        AskRow::Tabs => {
            let tabs = tabs(&rows[ask])?;
            let view = if tabs.on_review() {
                View::Review(review(body)?)
            } else {
                View::Question(question(body, tabs.headers[tabs.active].clone())?)
            };
            Some(Dialog {
                tabs: Some(tabs),
                view,
            })
        }
    }
}

/// Whether the screen shows the plan approval dialog (`ExitPlanMode`):
/// below its last `▔` rule, if any, a row `Ready to code?` or an option
/// `Tell Claude what to change`, above a bottom rule. Its options change
/// the session's permission mode, so tower never answers it (doc/0056).
pub fn is_plan_approval<S: AsRef<str>>(rows: &[S]) -> bool {
    let rows: Vec<&str> = rows.iter().map(|r| r.as_ref().trim_end()).collect();
    let Some(bottom) = rows.iter().rposition(|r| !r.trim().is_empty()) else {
        return false;
    };
    if !is_bottom_rule(rows[bottom]) {
        return false;
    }
    let top = rows[..bottom]
        .iter()
        .rposition(|r| r.starts_with('▔'))
        .unwrap_or(0);
    rows[top..bottom].iter().any(|r| {
        let t = r.trim().trim_start_matches(HIGHLIGHT).trim_start();
        let label = t
            .split_once(". ")
            .filter(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
            .map_or(t, |(_, l)| l);
        t == "Ready to code?" || label == "Tell Claude what to change"
    })
}

enum AskRow {
    /// `Ask · <header>`.
    One(String),
    /// `Ask  <header>  …  Submit`.
    Tabs,
}

fn ask_kind(text: &str) -> Option<AskRow> {
    let rest = text.strip_prefix("  ")?.strip_prefix(ASK)?;
    if let Some(header) = rest.strip_prefix(" · ") {
        let header = header.trim();
        return (!header.is_empty()).then(|| AskRow::One(header.to_owned()));
    }
    rest.starts_with("  ").then_some(AskRow::Tabs)
}

/// The tab row: fields separated by two spaces or more after `Ask`, the
/// last one `Submit`; the active one has inverse cells.
fn tabs(row: &Row) -> Option<Tabs> {
    let chars: Vec<char> = row.text.chars().collect();
    let start = row.text.find(ASK)? + ASK.len();
    let start = row.text[..start].chars().count();
    // (first char index, text) of each field.
    let mut fields: Vec<(usize, String)> = Vec::new();
    let mut i = start;
    while i < chars.len() {
        if chars[i] == ' ' {
            i += 1;
            continue;
        }
        let from = i;
        let mut text = String::new();
        while i < chars.len() && !(chars[i] == ' ' && chars.get(i + 1).is_none_or(|c| *c == ' ')) {
            text.push(chars[i]);
            i += 1;
        }
        fields.push((from, text));
    }
    let (submit_at, last) = fields.pop()?;
    if last != SUBMIT_TAB || fields.is_empty() {
        return None;
    }
    let first_inverse = (start..chars.len()).find(|&i| row.look(i).inverse)?;
    let mut starts: Vec<usize> = fields.iter().map(|(at, _)| *at).collect();
    starts.push(submit_at);
    // The inverse run begins with one space of padding before the field.
    let active = starts.iter().rposition(|&at| at <= first_inverse + 1)?;
    let (headers, answered) = fields
        .into_iter()
        .map(|(_, f)| match f.strip_suffix(ANSWERED) {
            Some(h) => (h.to_owned(), true),
            None => (f, false),
        })
        .unzip();
    Some(Tabs {
        headers,
        answered,
        active,
    })
}

/// `(highlighted, number, label, label's first char index)` of an option
/// row `  ❯ 1. Red` or `    2. Blue`.
fn option_row(row: &Row) -> Option<(bool, u32, String, usize)> {
    let rest = row.text.strip_prefix("  ")?;
    let (highlighted, rest) = match rest.strip_prefix(HIGHLIGHT) {
        Some(r) => (true, r),
        None => (false, rest.strip_prefix(' ')?),
    };
    let rest = rest.strip_prefix(' ')?;
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 || digits > 2 {
        return None;
    }
    let number = rest[..digits].parse().ok()?;
    let label = rest[digits..].strip_prefix(". ")?;
    if label.trim().is_empty() {
        return None;
    }
    let at = row.text.chars().count() - label.chars().count();
    Some((highlighted, number, label.to_owned(), at))
}

/// `(highlighted, text)` of a multi-select question's `Submit` / `Next` row.
fn action_row(row: &Row) -> Option<(bool, String)> {
    let rest = row.text.strip_prefix("  ")?;
    let (highlighted, rest) = match rest.strip_prefix(HIGHLIGHT) {
        Some(r) => (true, r),
        None => (false, rest.strip_prefix(' ')?),
    };
    let text = rest.trim();
    (rest.starts_with(' ') && (text == "Submit" || text == "Next"))
        .then(|| (highlighted, text.to_owned()))
}

struct Building {
    choice: Choice,
    label_look: Look,
    label_rows: Vec<String>,
    description: Vec<String>,
}

/// The question view below the `Ask` row.
fn question(body: &[Row], header: String) -> Option<Question> {
    let mut i = 0;
    while i < body.len() && body[i].text.trim().is_empty() {
        i += 1;
    }
    let mut text: Vec<String> = Vec::new();
    while i < body.len() && option_row(&body[i]).is_none() {
        let t = body[i].text.trim();
        if !t.is_empty() {
            let t = t.strip_prefix(GUTTER).map_or(t, str::trim_start);
            text.push(t.to_owned());
        }
        i += 1;
    }
    if text.is_empty() || text.len() > 8 {
        return None;
    }

    let mut built: Vec<Building> = Vec::new();
    let mut highlight = None;
    let mut action = None;
    while i < body.len() {
        let row = &body[i];
        if row.text.trim().is_empty() {
            break;
        }
        if let Some((lit, number, label, at)) = option_row(row) {
            if lit {
                highlight = Some(Spot::Option(number));
            }
            let (checked, label, at) = if let Some(l) = label.strip_prefix(CHECKED) {
                (Some(true), l.to_owned(), at + 4)
            } else if let Some(l) = label.strip_prefix(UNCHECKED) {
                (Some(false), l.to_owned(), at + 4)
            } else {
                (None, label, at)
            };
            built.push(Building {
                choice: Choice {
                    number,
                    label: String::new(),
                    description: String::new(),
                    checked,
                    chosen: false,
                },
                label_look: row.look(at),
                label_rows: vec![label.trim().to_owned()],
                description: Vec::new(),
            });
        } else if let Some((lit, text)) =
            action_row(row).filter(|_| built.first().is_some_and(|b| b.choice.checked.is_some()))
        {
            if lit {
                highlight = Some(Spot::Action);
            }
            action = Some(text);
        } else {
            let b = built.last_mut()?;
            if row.indent() < 5 || action.is_some() {
                return None;
            }
            let look = row.look(row.indent());
            let t = row.text.trim().to_owned();
            if b.description.is_empty() && look.fg == b.label_look.fg {
                b.label_rows.push(t);
            } else {
                b.description.push(t);
            }
        }
        i += 1;
    }
    if built.len() < 2 || built.iter().zip(1u32..).any(|(b, n)| b.choice.number != n) {
        return None;
    }
    let multi_select = built[0].choice.checked.is_some();
    if built
        .iter()
        .any(|b| b.choice.checked.is_some() != multi_select)
    {
        return None;
    }
    let mut choices: Vec<Choice> = built
        .into_iter()
        .map(|mut b| {
            let mut label = b.label_rows.join(" ");
            if let Some(l) = label.strip_suffix(ANSWERED) {
                label = l.to_owned();
                b.choice.chosen = true;
            }
            b.choice.label = label;
            b.choice.description = b.description.join(" ");
            b.choice
        })
        .collect();
    let mut other = choices.pop()?;
    // "Type something else" has no description: what is below it is typed
    // text that wrapped.
    if !other.description.is_empty() {
        other.label = format!("{} {}", other.label, other.description);
        other.description.clear();
    }
    Some(Question {
        header,
        question: text.join(" "),
        multi_select,
        options: choices,
        other,
        highlight,
        action,
    })
}

/// The review on the `Submit` tab.
fn review(body: &[Row]) -> Option<Review> {
    let mut answers: Vec<(String, String)> = Vec::new();
    let mut submit = None;
    let mut options = 0;
    for row in body {
        let t = row.text.trim();
        if t.is_empty() {
            continue;
        }
        if let Some((_, number, label, _)) = option_row(row) {
            options += 1;
            if label.trim() == SUBMIT_ANSWERS {
                submit = Some(number);
            }
        } else if options > 0 {
            // The hint row below the options.
            break;
        } else if let Some((header, answer)) = t.split_once(":  ") {
            answers.push((header.trim().to_owned(), answer.trim().to_owned()));
        } else if let Some((_, answer)) = answers.last_mut() {
            // A long answer that wrapped.
            answer.push(' ');
            answer.push_str(t);
        } else {
            return None;
        }
    }
    (!answers.is_empty() && options > 0).then_some(Review { answers, submit })
}

/// Whether `shown`, the label of "Type something else", is `typed`, all
/// whitespace aside (a long text wraps).
pub fn shows_typed(shown: &str, typed: &str) -> bool {
    compact(shown) == compact(typed)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The rows of a `.ansi` capture (`tmux capture-pane -p -e`, lines only)
    /// as a `rows` × `cols` terminal draws them.
    pub(crate) fn screen(name: &str, rows: u16, cols: u16) -> Vec<Row> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/question")
            .join(name);
        let bytes = std::fs::read(path).unwrap();
        let mut parser = vt100::Parser::new(rows, cols, 0);
        let text = String::from_utf8(bytes).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        parser.process(lines.join("\r\n").as_bytes());
        rows_of(parser.screen())
    }

    fn wide(name: &str) -> Vec<Row> {
        screen(name, 40, 120)
    }

    fn labels(q: &Question) -> Vec<(u32, &str, &str)> {
        q.options
            .iter()
            .map(|c| (c.number, c.label.as_str(), c.description.as_str()))
            .collect()
    }

    #[test]
    fn reads_one_question() {
        let d = parse(&wide("one-wide.ansi")).expect("a dialog");
        assert_eq!(d.tabs, None);
        let q = d.question().unwrap();
        assert_eq!(q.header, "Colour");
        assert_eq!(q.question, "Which colour do you prefer?");
        assert!(!q.multi_select);
        assert_eq!(labels(q), vec![(1, "Red", "Warm"), (2, "Blue", "Cool")]);
        assert_eq!(q.other.number, 3);
        assert_eq!(q.other.label, OTHER);
        assert_eq!(q.highlight, Some(Spot::Option(1)));
        assert!(q.untouched());
        assert_eq!(d.count(), 1);
    }

    #[test]
    fn reads_typed_text() {
        let d = parse(&wide("one-typed-wide.ansi")).expect("a dialog");
        let q = d.question().unwrap();
        assert_eq!(q.other.label, "Green, light");
        assert!(q.typed() && !q.untouched());
        assert_eq!(q.highlight, Some(Spot::Option(3)));
        assert!(shows_typed(&q.other.label, "Green,  light"));
    }

    #[test]
    fn tells_a_wrapped_label_from_its_description_by_colour() {
        for (name, rows, cols) in [("long-wide.ansi", 40, 120), ("long-narrow.ansi", 20, 60)] {
            let d = parse(&screen(name, rows, cols)).expect(name);
            let q = d.question().unwrap();
            assert_eq!(q.header, "Deploy", "{name}");
            assert_eq!(
                q.question,
                "Which of these two deployment strategies should the demo project use for \
                 its staging environment next week?",
                "{name}"
            );
            assert_eq!(
                labels(q),
                vec![
                    (
                        1,
                        "Blue-green deployment with a full duplicate staging stack",
                        "Two identical stacks; traffic switches at once and rolling back is \
                         instant but it doubles the cost"
                    ),
                    (2, "Rolling update", "Replaces instances one by one"),
                ],
                "{name}"
            );
            assert_eq!(q.other.number, 3, "{name}");
        }
    }

    #[test]
    fn reads_the_tabs_of_several_questions() {
        let d = parse(&wide("two-colour-wide.ansi")).expect("a dialog");
        let tabs = d.tabs.as_ref().unwrap();
        assert_eq!(tabs.headers, ["Colour", "Fruit"]);
        assert_eq!(tabs.answered, [false, false]);
        assert_eq!(tabs.active, 0);
        let q = d.question().unwrap();
        assert_eq!(q.header, "Colour");
        assert_eq!(labels(q), vec![(1, "Red", "Red"), (2, "Blue", "Blue")]);

        let d = parse(&wide("two-fruit-wide.ansi")).expect("a dialog");
        assert_eq!(d.active(), 1);
        assert_eq!(d.count(), 2);
        let q = d.question().unwrap();
        assert_eq!(q.header, "Fruit");
        assert!(q.multi_select);
        assert_eq!(
            labels(q),
            vec![
                (1, "Apple", "Apple"),
                (2, "Pear", "Pear"),
                (3, "Plum", "Plum")
            ]
        );
        assert_eq!(q.options[0].checked, Some(false));
        assert_eq!(q.other.number, 4);
        assert_eq!(q.other.label, OTHER);
        assert_eq!(q.action.as_deref(), Some("Next"));
        assert!(q.untouched());
    }

    #[test]
    fn reads_the_review() {
        let d = parse(&wide("two-review-wide.ansi")).expect("a dialog");
        let tabs = d.tabs.as_ref().unwrap();
        assert!(tabs.on_review());
        assert_eq!(tabs.answered, [true, true]);
        let View::Review(r) = &d.view else {
            panic!("a review")
        };
        assert_eq!(
            r.answers,
            vec![
                ("Colour".to_owned(), "Green".to_owned()),
                ("Pet".to_owned(), "Dog".to_owned())
            ]
        );
        assert_eq!(r.submit, Some(1));
    }

    #[test]
    fn reads_the_tabs_and_the_review_of_2_1_341() {
        // 2.1.341 writes the hint row in lowercase; nothing read here moved.
        let d = parse(&wide("two-colour-lower-wide.ansi")).expect("a dialog");
        let tabs = d.tabs.as_ref().unwrap();
        assert_eq!(tabs.headers, ["Colour", "Fruit"]);
        assert_eq!(tabs.answered, [false, false]);
        assert_eq!(tabs.active, 0);
        let q = d.question().unwrap();
        assert_eq!(q.header, "Colour");
        assert_eq!(q.question, "Which colour do you prefer?");
        assert!(!q.multi_select);
        assert_eq!(labels(q), vec![(1, "Red", "Red"), (2, "Blue", "Blue")]);
        assert_eq!(q.other.number, 3);
        assert_eq!(q.other.label, OTHER);
        assert_eq!(q.highlight, Some(Spot::Option(1)));
        assert_eq!(q.action, None);
        assert!(q.untouched());

        let d = parse(&wide("two-fruit-lower-wide.ansi")).expect("a dialog");
        assert_eq!(d.active(), 1);
        assert_eq!(d.count(), 2);
        let q = d.question().unwrap();
        assert_eq!(q.header, "Fruit");
        assert_eq!(q.question, "Which fruits do you like?");
        assert!(q.multi_select);
        assert_eq!(
            labels(q),
            vec![
                (1, "Apple", "Apple"),
                (2, "Pear", "Pear"),
                (3, "Plum", "Plum")
            ]
        );
        assert!(q.options.iter().all(|c| c.checked == Some(false)));
        assert_eq!(q.other.number, 4);
        assert_eq!(q.other.label, OTHER);
        assert_eq!(q.action.as_deref(), Some("Next"));
        assert_eq!(q.highlight, Some(Spot::Option(1)));
        assert!(q.untouched());

        let d = parse(&wide("two-submit-lower-wide.ansi")).expect("a dialog");
        let tabs = d.tabs.as_ref().unwrap();
        assert!(tabs.on_review());
        assert_eq!(tabs.headers, ["Colour", "Fruit"]);
        assert_eq!(tabs.answered, [false, false]);
        let View::Review(r) = &d.view else {
            panic!("a review")
        };
        assert_eq!(
            r.answers,
            vec![
                ("Colour".to_owned(), NOT_ANSWERED.to_owned()),
                ("Fruit".to_owned(), NOT_ANSWERED.to_owned())
            ]
        );
        assert_eq!(r.submit, Some(1));
    }

    #[test]
    fn reads_a_lone_multi_select_question_and_its_submit_row() {
        let d = parse(&wide("multi-wide.ansi")).expect("a dialog");
        let q = d.question().unwrap();
        assert!(q.multi_select);
        assert_eq!(q.header, "Fruit");
        assert_eq!(
            labels(q),
            vec![
                (1, "Apple", "Crisp"),
                (2, "Pear", "Juicy"),
                (3, "Plum", "Tart")
            ]
        );
        assert_eq!(q.action.as_deref(), Some("Submit"));
        assert_eq!(q.highlight, Some(Spot::Option(1)));
    }

    #[test]
    fn marks_and_checkboxes() {
        // Made-up rows: one answered tab, a ticked box, the highlight on Submit.
        let mut rows: Vec<Row> = [
            "",
            &"─".repeat(60),
            "  Ask · Fruit",
            "",
            "  Which fruits do you like?",
            "    1. [✔] Apple",
            "    2. [ ] Pear",
            "    3. [ ] Type something else",
            "  ❯    Submit",
            "",
            "  ↑/↓ to navigate · Enter to confirm · Esc to cancel",
            &format!("{} name ─", "─".repeat(53)),
        ]
        .iter()
        .map(|t| Row::plain(t))
        .collect();
        let d = parse(&rows).unwrap();
        let q = d.question().unwrap();
        assert_eq!(q.options[0].checked, Some(true));
        assert_eq!(q.highlight, Some(Spot::Action));
        assert!(!q.untouched());

        rows[5] = Row::plain("    1. Apple ✔");
        rows[6] = Row::plain("    2. Pear");
        rows[7] = Row::plain("    3. Type something else");
        rows.remove(8);
        let d = parse(&rows).unwrap();
        let q = d.question().unwrap();
        assert!(!q.multi_select);
        assert!(q.options[0].chosen);
        assert_eq!(q.options[0].label, "Apple");
        assert!(!q.untouched());
    }

    #[test]
    fn other_screens_have_no_question() {
        let plain = |name: &str| -> Vec<Row> {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name);
            std::fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(Row::plain)
                .collect()
        };
        for name in [
            "permission/hook-wide.txt",
            "permission/bash-wide.txt",
            "permission/trust.txt",
            "permission/queued.txt",
            "permission/bash-lower-wide.txt",
            "question/plan-wide.txt",
            "question/plan-lower-wide.txt",
        ] {
            assert_eq!(parse(&plain(name)), None, "{name}");
        }
        assert_eq!(parse(&[]), None);
        // A question in the conversation, not under a rule, is nothing.
        let mut rows = plain("permission/after-no.txt");
        rows.insert(10, Row::plain("  Ask · Colour"));
        rows.insert(11, Row::plain("  Which colour do you prefer?"));
        rows.insert(12, Row::plain("  ❯ 1. Red"));
        rows.insert(13, Row::plain("    2. Type something else"));
        assert_eq!(parse(&rows), None);
    }

    #[test]
    fn recognises_plan_approval() {
        let text = |name: &str| -> Vec<String> {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/question")
                .join(name);
            std::fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect()
        };
        assert!(is_plan_approval(&text("plan-wide.txt")));
        assert!(is_plan_approval(&text("plan-narrow.txt")));
        // 2.1.341: its hint row lowercase, the rest as on 2.1.339.
        assert!(is_plan_approval(&text("plan-lower-wide.txt")));
        assert!(!is_plan_approval(&text("one-wide.txt")));
        assert!(!is_plan_approval(&text("two-colour-lower-wide.txt")));
        for name in ["plain-wide.txt", "bash-lower-wide.txt"] {
            let bash = std::fs::read_to_string(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/permission")
                    .join(name),
            )
            .unwrap();
            assert!(
                !is_plan_approval(&bash.lines().collect::<Vec<_>>()),
                "{name}"
            );
        }
    }
}
