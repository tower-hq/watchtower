//! The question path of `tower answer` (doc/0056): the question tool's
//! dialog (`AskUserQuestion`) answered with `--choose` and `--text`, or shown
//! with `--show`, by the keys a user would press (reference/claude-code-cli.md,
//! "Answering a question through an attach").
//!
//! 1. Every question is read first: with several, each tab is visited with
//!    `←`/`→`, which only moves between tabs. Nothing is chosen until every
//!    reply has been checked against its question, so a wrong one leaves the
//!    dialog as it was.
//! 2. Only an untouched dialog is answered: no tab marked answered, nothing
//!    chosen, ticked or typed (another client shares the dialog).
//! 3. A single choice is its digit: it chooses at once (and, with several
//!    questions, moves to the next tab). A multi-select question's digits
//!    tick boxes; then `→` moves to the next tab, or, for one question, `↓`
//!    moves the highlight to its `Submit` row and `Enter` submits. `--text`
//!    presses the digit of "Type something else", which only moves the
//!    highlight while nothing is typed there, types the text and presses
//!    `Enter`. With several questions the review's `Submit answers` is
//!    pressed by its digit last. `Esc` is never pressed.
//! 4. Each key's effect is read back from the screen before the next.

use std::time::{Duration, Instant};

use serde::Serialize;

use crate::control::{EXIT_FAILED, EXIT_STATE};
use crate::headless::{self, Headless};
use crate::permission::compact;
use crate::question::{self, Dialog, NOT_ANSWERED, Question, Row, Spot, View};

/// How long one key's effect may take to show.
pub const STEP_WAIT: Duration = Duration::from_secs(2);
/// The most bytes `--text` may have: typed into the dialog, it has to fit
/// on the session's screen.
pub const TEXT_MAX: usize = 1000;

const RIGHT: &[u8] = b"\x1b[C";
const LEFT: &[u8] = b"\x1b[D";
const DOWN: &[u8] = b"\x1b[B";
const ENTER: &[u8] = b"\r";

/// One reply, for one question, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// `--choose <n>`, or `--choose 1,3` for a multi-select question.
    Choose(Vec<u32>),
    /// `--text <answer>`, typed into "Type something else".
    Text(String),
}

/// A screen tower reads and types into.
pub(crate) trait Term {
    fn rows(&self) -> Vec<Row>;
    fn send(&self, bytes: &[u8]);
}

impl Term for Headless {
    fn rows(&self) -> Vec<Row> {
        self.styled_rows()
    }

    fn send(&self, bytes: &[u8]) {
        Headless::send(self, bytes);
    }
}

/// The command's deadline and how long one key may take.
pub(crate) struct Clock {
    pub deadline: Instant,
    pub step: Duration,
}

impl Clock {
    fn until(&self) -> Instant {
        self.deadline.min(Instant::now() + self.step)
    }
}

type Fail = (u8, String);

/// `--choose`'s value: numbers from 1, separated by commas, each once.
pub fn parse_choose(value: &str) -> Result<Vec<u32>, String> {
    let bad = || {
        format!(
            "`--choose` takes an option's number, or several separated by commas for a \
             multi-select question, not `{value}`"
        )
    };
    let mut numbers = Vec::new();
    for part in value.split(',') {
        let n: u32 = part.trim().parse().map_err(|_| bad())?;
        if n == 0 || numbers.contains(&n) {
            return Err(bad());
        }
        numbers.push(n);
    }
    Ok(numbers)
}

/// `--text`'s value: trimmed, one line, no control characters, at most
/// [`TEXT_MAX`] bytes.
pub fn parse_text(value: &str) -> Result<String, String> {
    let text = value.trim();
    if text.is_empty() {
        return Err("`--text` needs a text".to_owned());
    }
    if text.chars().any(char::is_control) {
        return Err("`--text` takes one line, without control characters".to_owned());
    }
    if text.len() > TEXT_MAX {
        return Err(format!("`--text` takes at most {TEXT_MAX} bytes"));
    }
    Ok(text.to_owned())
}

/// The dialog once `ok` holds for it, within one step.
fn wait_dialog(term: &dyn Term, clock: &Clock, ok: impl Fn(&Dialog) -> bool) -> Option<Dialog> {
    headless::wait_for(clock.until(), || question::parse(&term.rows()).filter(&ok))
}

/// Moves `cur` to the tab `target` with `←` / `→`, one tab at a time.
fn go_to(term: &dyn Term, cur: &mut Dialog, target: usize, clock: &Clock) -> Result<(), Fail> {
    let headers = cur.tabs.as_ref().map(|t| t.headers.clone());
    while cur.active() != target {
        let (key, next) = if target < cur.active() {
            (LEFT, cur.active() - 1)
        } else {
            (RIGHT, cur.active() + 1)
        };
        term.send(key);
        *cur = wait_dialog(term, clock, |d| {
            d.active() == next && d.tabs.as_ref().map(|t| &t.headers) == headers.as_ref()
        })
        .ok_or_else(|| {
            (
                EXIT_FAILED,
                format!("the question dialog did not move to tab {}", next + 1),
            )
        })?;
    }
    Ok(())
}

/// Every question of the dialog `cur` shows, in order; `cur` ends on the
/// last question's tab.
fn read_all(term: &dyn Term, cur: &mut Dialog, clock: &Clock) -> Result<Vec<Question>, Fail> {
    let count = cur.count();
    let mut questions = Vec::with_capacity(count);
    for i in 0..count {
        go_to(term, cur, i, clock)?;
        let q = cur.question().ok_or((
            EXIT_FAILED,
            "the question dialog shows no question".to_owned(),
        ))?;
        questions.push(q.clone());
    }
    Ok(questions)
}

/// The JSON of `--show` for a question dialog (doc/0056).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ShownQuestion {
    header: String,
    question: String,
    multi_select: bool,
    options: Vec<ShownChoice>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ShownChoice {
    number: u32,
    label: String,
    description: String,
}

/// Every question of the dialog `first`, read as [`read_all`] reads them;
/// the dialog is left on the tab it showed.
pub(crate) fn show(
    term: &dyn Term,
    first: &Dialog,
    clock: &Clock,
) -> Result<Vec<ShownQuestion>, Fail> {
    let mut cur = first.clone();
    let questions = read_all(term, &mut cur, clock)?;
    go_to(term, &mut cur, first.active(), clock)?;
    Ok(questions
        .into_iter()
        .map(|q| ShownQuestion {
            header: q.header,
            question: q.question,
            multi_select: q.multi_select,
            options: q
                .options
                .into_iter()
                .map(|c| ShownChoice {
                    number: c.number,
                    label: c.label,
                    description: c.description,
                })
                .collect(),
        })
        .collect())
}

/// What tower will press for one question.
enum Step<'a> {
    Single(&'a question::Choice),
    Multi(Vec<&'a question::Choice>),
    Text(&'a str),
}

/// The step for reply `r` to question `i`, or why there is none.
fn plan<'a>(i: usize, q: &'a Question, r: &'a Reply) -> Result<Step<'a>, Fail> {
    let which = format!("question {} ({})", i + 1, q.header);
    let refuse = |text: String| Err((EXIT_STATE, format!("{which}: {text}")));
    match r {
        Reply::Text(text) => {
            if q.multi_select {
                return refuse(
                    "it is multi-select; tower answers it only with --choose".to_owned(),
                );
            }
            if q.other.number > 9 {
                return refuse("its \"Type something else\" has no one-key number".to_owned());
            }
            Ok(Step::Text(text))
        }
        Reply::Choose(numbers) => {
            let shown = || format!("it shows options 1 to {}", q.options.len());
            let mut picked = Vec::new();
            for &n in numbers {
                let Some(c) = q.option(n) else {
                    let mut text = format!("there is no option {n}; {}", shown());
                    if n == q.other.number {
                        text.push_str(" and \"Type something else\", which --text answers");
                    }
                    return refuse(text);
                };
                if n > 9 {
                    return refuse(format!("option {n} cannot be chosen with one key"));
                }
                picked.push(c);
            }
            if q.multi_select {
                Ok(Step::Multi(picked))
            } else if let [one] = picked[..] {
                Ok(Step::Single(one))
            } else {
                refuse("it takes one option; only a multi-select question takes several".to_owned())
            }
        }
    }
}

/// Whether `now` is the question `read` was, untouched.
fn same_question(now: &Question, read: &Question) -> bool {
    now.header == read.header
        && now.question == read.question
        && now.options.len() == read.options.len()
        && now
            .options
            .iter()
            .zip(&read.options)
            .all(|(a, b)| a.label == b.label)
        && now.untouched()
}

/// What [`answer`] did.
#[derive(Debug)]
pub(crate) struct Answered {
    /// What was answered, for the output line.
    pub said: String,
    /// Every question's text, to tell the dialog from a next one.
    pub questions: Vec<String>,
}

/// Answers the dialog `first` with `replies`, one per question, when it shows
/// `expect`. The caller confirms that the dialog left. `Err` before any answer key is pressed is
/// [`EXIT_STATE`] (or a failed move between tabs); after one, [`EXIT_FAILED`]
/// saying how far it got.
pub(crate) fn answer(
    term: &dyn Term,
    first: &Dialog,
    replies: &[Reply],
    expect: Option<&str>,
    clock: &Clock,
) -> Result<Answered, Fail> {
    let mut cur = first.clone();
    let untouched_tabs = cur
        .tabs
        .as_ref()
        .is_none_or(|t| !t.answered.iter().any(|a| *a));
    let partly = || {
        (
            EXIT_STATE,
            "the question is already partly answered (in another client); tower answers only \
             an untouched one, and pressed nothing"
                .to_owned(),
        )
    };
    if !untouched_tabs {
        return Err(partly());
    }
    let questions = read_all(term, &mut cur, clock)?;
    if !questions.iter().all(Question::untouched) {
        return Err(partly());
    }
    if replies.len() != questions.len() {
        let n = questions.len();
        let asks = if n == 1 {
            "1 question".to_owned()
        } else {
            format!("{n} questions")
        };
        return Err((
            EXIT_STATE,
            format!(
                "the dialog asks {asks} and {} answers were given; give one --choose or --text \
                 per question, in order",
                replies.len()
            ),
        ));
    }
    let steps = questions
        .iter()
        .zip(replies)
        .enumerate()
        .map(|(i, (q, r))| plan(i, q, r))
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(expected) = expect {
        let text: Vec<String> = questions.iter().flat_map(Question::lines).collect();
        if !compact(&text.concat()).contains(&compact(expected)) {
            return Err((
                EXIT_STATE,
                format!("the question does not show `{expected}`"),
            ));
        }
    }
    go_to(term, &mut cur, 0, clock)?;

    let several = cur.tabs.is_some();
    let mut said = Vec::new();
    for (i, (q, step)) in questions.iter().zip(&steps).enumerate() {
        let failed = |text: String| {
            let done = if i == 0 {
                "nothing was answered yet".to_owned()
            } else {
                format!("{i} of {} questions were answered", questions.len())
            };
            (
                EXIT_FAILED,
                format!("question {} ({}): {text}; {done}", i + 1, q.header),
            )
        };
        // The question read before, still untouched, right before its keys.
        let now = question::parse(&term.rows());
        if !now
            .as_ref()
            .and_then(|d| (d.active() == i).then(|| d.question()).flatten())
            .is_some_and(|n| same_question(n, q))
        {
            return Err(failed(
                "the dialog changed before tower pressed a key for it".to_owned(),
            ));
        }
        let next =
            |d: &Dialog| d.active() == i + 1 && d.tabs.as_ref().is_some_and(|t| t.answered[i]);
        match step {
            Step::Single(c) => {
                term.send(c.number.to_string().as_bytes());
                said.push(format!("{}: {}. {}", q.header, c.number, c.label));
                if several && wait_dialog(term, clock, next).is_none() {
                    return Err(failed(format!(
                        "pressed {}, but the dialog did not move on",
                        c.number
                    )));
                }
            }
            Step::Multi(picked) => {
                for c in picked {
                    term.send(c.number.to_string().as_bytes());
                    let ticked = wait_dialog(term, clock, |d| {
                        d.active() == i
                            && d.question()
                                .and_then(|n| n.option(c.number))
                                .is_some_and(|o| o.checked == Some(true))
                    });
                    if ticked.is_none() {
                        return Err(failed(format!(
                            "pressed {}, but its box is not ticked",
                            c.number
                        )));
                    }
                }
                let wanted: Vec<u32> = picked.iter().map(|c| c.number).collect();
                let labels: Vec<String> = picked
                    .iter()
                    .map(|c| format!("{}. {}", c.number, c.label))
                    .collect();
                said.push(format!("{}: {}", q.header, labels.join(", ")));
                let ticks_right = |n: &Question| {
                    n.options
                        .iter()
                        .all(|o| (o.checked == Some(true)) == wanted.contains(&o.number))
                        && n.other.checked != Some(true)
                };
                if several {
                    term.send(RIGHT);
                    if wait_dialog(term, clock, next).is_none() {
                        return Err(failed("the dialog did not move on".to_owned()));
                    }
                } else {
                    submit_multi(term, q, clock, &ticks_right).map_err(failed)?;
                }
            }
            Step::Text(text) => {
                let other = q.other.number;
                term.send(other.to_string().as_bytes());
                let on_it = |d: &Dialog| {
                    d.active() == i
                        && d.question()
                            .is_some_and(|n| n.highlight == Some(Spot::Option(other)) && !n.typed())
                };
                if wait_dialog(term, clock, on_it).is_none() {
                    return Err(failed(
                        "\"Type something else\" did not take the highlight".to_owned(),
                    ));
                }
                term.send(text.as_bytes());
                let typed = wait_dialog(term, clock, |d| {
                    d.active() == i
                        && d.question().is_some_and(|n| {
                            n.highlight == Some(Spot::Option(other))
                                && question::shows_typed(&n.other.label, text)
                        })
                });
                if typed.is_none() {
                    return Err(failed("the typed text did not show as typed".to_owned()));
                }
                term.send(ENTER);
                said.push(format!("{}: \"{text}\"", q.header));
                if several && wait_dialog(term, clock, next).is_none() {
                    return Err(failed("the dialog did not move on after Enter".to_owned()));
                }
            }
        }
    }

    if several {
        let n = questions.len();
        let failed = |text: &str| {
            (
                EXIT_FAILED,
                format!("{text}; all {n} questions were answered, but not submitted"),
            )
        };
        let shown = question::parse(&term.rows());
        let submit = match shown.as_ref().map(|d| &d.view) {
            Some(View::Review(r))
                if r.answers.len() == n && r.answers.iter().all(|(_, a)| a != NOT_ANSWERED) =>
            {
                r.submit
                    .ok_or_else(|| failed("the review shows no \"Submit answers\""))?
            }
            _ => return Err(failed("the review does not list every answer")),
        };
        term.send(submit.to_string().as_bytes());
    }
    Ok(Answered {
        said: said.join("; "),
        questions: questions.into_iter().map(|q| q.question).collect(),
    })
}

/// A lone multi-select question: `↓` until its `Submit` row is highlighted,
/// the boxes checked as `ticks_right` wants, then `Enter`.
fn submit_multi(
    term: &dyn Term,
    q: &Question,
    clock: &Clock,
    ticks_right: &dyn Fn(&Question) -> bool,
) -> Result<(), String> {
    for _ in 0..=q.options.len() + 1 {
        let now = question::parse(&term.rows());
        let Some(n) = now.as_ref().and_then(Dialog::question) else {
            return Err("the dialog left before its Submit row was reached".to_owned());
        };
        if !ticks_right(n) {
            return Err("its boxes changed while tower moved to Submit".to_owned());
        }
        if n.highlight == Some(Spot::Action) {
            term.send(ENTER);
            return Ok(());
        }
        let before = n.highlight;
        term.send(DOWN);
        if wait_dialog(term, clock, |d| {
            d.question().is_some_and(|m| m.highlight != before)
        })
        .is_none()
        {
            return Err("the highlight did not move towards Submit".to_owned());
        }
    }
    Err("its Submit row could not be reached".to_owned())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::question::{Look, OTHER};

    #[test]
    fn parses_choose_and_text() {
        assert_eq!(parse_choose("2"), Ok(vec![2]));
        assert_eq!(parse_choose("1, 3"), Ok(vec![1, 3]));
        for bad in ["", "0", "1,1", "a", "1,,2", "-1"] {
            assert!(parse_choose(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_text("  Green  ").as_deref(), Ok("Green"));
        assert!(parse_text("  ").is_err());
        assert!(parse_text("two\nlines").is_err());
        assert!(parse_text("tab\there").is_err());
        assert!(parse_text(&"x".repeat(TEXT_MAX + 1)).is_err());
        assert!(parse_text(&"x".repeat(TEXT_MAX)).is_ok());
    }

    /// One made-up question of the simulated dialog.
    #[derive(Clone)]
    struct Q {
        header: &'static str,
        text: &'static str,
        options: Vec<(&'static str, &'static str)>,
        multi: bool,
    }

    #[derive(Default)]
    struct State {
        active: usize,
        answered: Vec<Option<String>>,
        ticked: Vec<Vec<bool>>,
        typed: Vec<String>,
        /// The highlight: an option's index, or `options + 1` for Submit/Next.
        highlight: usize,
        /// Whether a digit at the start of a typed text acts as its key, as a
        /// dialog that read the text one key at a time would.
        leading_digit_is_key: bool,
        done: bool,
        keys: Vec<String>,
    }

    /// A question dialog that answers keys as Claude Code 2.1.339 was seen
    /// to, drawn in the layout [`question::parse`] reads.
    struct Sim {
        questions: Vec<Q>,
        state: RefCell<State>,
    }

    const DIM: vt100::Color = vt100::Color::Idx(246);

    fn styled(text: &str, fg: vt100::Color, inverse: Option<(usize, usize)>) -> Row {
        let n = text.chars().count();
        let looks = (0..n)
            .map(|i| Look {
                fg,
                inverse: inverse.is_some_and(|(a, b)| i >= a && i < b),
                dim: false,
            })
            .collect();
        Row {
            text: text.to_owned(),
            looks,
        }
    }

    impl Sim {
        fn new(questions: Vec<Q>) -> Sim {
            let n = questions.len();
            let state = State {
                answered: vec![None; n],
                ticked: questions
                    .iter()
                    .map(|q| vec![false; q.options.len() + 1])
                    .collect(),
                typed: vec![String::new(); n],
                ..State::default()
            };
            Sim {
                questions,
                state: RefCell::new(state),
            }
        }

        fn keys(&self) -> Vec<String> {
            self.state.borrow().keys.clone()
        }

        fn advance(&self, s: &mut State) {
            if self.questions.len() == 1 {
                s.done = true;
            } else {
                s.active += 1;
                s.highlight = 0;
            }
        }
    }

    impl Term for Sim {
        fn rows(&self) -> Vec<Row> {
            let s = self.state.borrow();
            let mut rows = vec![Row::plain(""), Row::plain(&"─".repeat(60))];
            if s.done {
                rows.push(Row::plain("❯ "));
                rows.push(Row::plain(&"─".repeat(60)));
                return rows;
            }
            let n = self.questions.len();
            if n == 1 {
                rows.push(Row::plain(&format!("  Ask · {}", self.questions[0].header)));
            } else {
                let mut text = "  Ask".to_owned();
                let mut span = (0, 0);
                let names = self
                    .questions
                    .iter()
                    .enumerate()
                    .map(|(i, q)| {
                        if s.answered[i].is_some() {
                            format!("{} ✔", q.header)
                        } else {
                            q.header.to_owned()
                        }
                    })
                    .chain(["Submit".to_owned()]);
                for (i, name) in names.enumerate() {
                    text.push_str("  ");
                    let from = text.chars().count();
                    text.push_str(&format!(" {name} "));
                    if i == s.active {
                        span = (from, text.chars().count());
                    }
                }
                rows.push(styled(&text, vt100::Color::Default, Some(span)));
            }
            rows.push(Row::plain(""));
            if s.active == n {
                for (i, q) in self.questions.iter().enumerate() {
                    let a = s.answered[i].clone().unwrap_or(NOT_ANSWERED.to_owned());
                    rows.push(Row::plain(&format!("  {}:  {a}", q.header)));
                }
                rows.push(Row::plain(""));
                rows.push(Row::plain("  ❯ 1. Submit answers"));
                rows.push(Row::plain("    2. Cancel"));
            } else {
                let i = s.active;
                let q = &self.questions[i];
                rows.push(Row::plain(&format!("  {}", q.text)));
                let other = q.options.len();
                for (k, (label, desc)) in q.options.iter().chain([&(OTHER, "")]).enumerate() {
                    let lit = if s.highlight == k { '❯' } else { ' ' };
                    let mut label = (*label).to_owned();
                    if k == other && !s.typed[i].is_empty() {
                        label = s.typed[i].clone();
                    }
                    let boxed = if q.multi {
                        if s.ticked[i][k] { "[✔] " } else { "[ ] " }
                    } else {
                        ""
                    };
                    rows.push(Row::plain(&format!("  {lit} {}. {boxed}{label}", k + 1)));
                    if !desc.is_empty() {
                        let pad = if q.multi { 11 } else { 7 };
                        rows.push(styled(&format!("{}{desc}", " ".repeat(pad)), DIM, None));
                    }
                }
                if q.multi {
                    let lit = if s.highlight == other + 1 { '❯' } else { ' ' };
                    let word = if n == 1 { "Submit" } else { "Next" };
                    rows.push(Row::plain(&format!("  {lit}    {word}")));
                }
            }
            rows.push(Row::plain(""));
            rows.push(Row::plain(
                "  ↑/↓ to navigate · Enter to select · Esc to cancel",
            ));
            rows.push(Row::plain(&format!("{} name ─", "─".repeat(53))));
            rows
        }

        fn send(&self, bytes: &[u8]) {
            let key = String::from_utf8_lossy(bytes).into_owned();
            let mut s = self.state.borrow_mut();
            s.keys.push(key.clone());
            let n = self.questions.len();
            if s.done {
                return;
            }
            match bytes {
                RIGHT => s.active = (s.active + 1).min(if n == 1 { 0 } else { n }),
                LEFT => s.active = s.active.saturating_sub(1),
                DOWN => s.highlight += 1,
                ENTER => {
                    let i = s.active;
                    let q = &self.questions[i];
                    if q.multi && s.highlight == q.options.len() + 1 {
                        s.answered[i] = Some("ticked".to_owned());
                        self.advance(&mut s);
                    } else if s.highlight == q.options.len() && !s.typed[i].is_empty() {
                        s.answered[i] = Some(s.typed[i].clone());
                        self.advance(&mut s);
                    }
                }
                _ if s.active == n => {
                    if key == "1" {
                        s.done = true;
                    } else {
                        panic!("pressed {key} on the review");
                    }
                }
                _ => {
                    let i = s.active;
                    let q = self.questions[i].clone();
                    let other = q.options.len();
                    if s.highlight == other && !q.multi && !key.starts_with('\x1b') {
                        if s.leading_digit_is_key && s.typed[i].is_empty() && key.len() > 1 {
                            // The digit only keeps the highlight; the rest is typed.
                            let rest = key.trim_start_matches(|c: char| c.is_ascii_digit());
                            s.typed[i].push_str(rest);
                            return;
                        }
                        // Typing into "Type something else".
                        if key.len() > 1
                            || !key.chars().all(|c| c.is_ascii_digit())
                            || !s.typed[i].is_empty()
                        {
                            s.typed[i].push_str(&key);
                            return;
                        }
                    }
                    let d: usize = key.parse().expect("a digit");
                    let k = d - 1;
                    if q.multi {
                        // Claude Code marks the tab answered at the first tick.
                        s.ticked[i][k] = !s.ticked[i][k];
                        s.answered[i] = Some("ticked".to_owned());
                    } else if k == other {
                        if s.typed[i].is_empty() {
                            s.highlight = other;
                        } else {
                            s.answered[i] = Some(s.typed[i].clone());
                            self.advance(&mut s);
                        }
                    } else {
                        s.answered[i] = Some(q.options[k].0.to_owned());
                        self.advance(&mut s);
                    }
                }
            }
        }
    }

    fn colour() -> Q {
        Q {
            header: "Colour",
            text: "Which colour do you prefer?",
            options: vec![("Red", "Warm"), ("Blue", "Cool")],
            multi: false,
        }
    }

    fn fruit() -> Q {
        Q {
            header: "Fruit",
            text: "Which fruits do you like?",
            options: vec![("Apple", "Crisp"), ("Pear", "Juicy"), ("Plum", "Tart")],
            multi: true,
        }
    }

    fn clock() -> Clock {
        Clock {
            deadline: Instant::now() + Duration::from_secs(5),
            step: Duration::from_millis(200),
        }
    }

    fn first(sim: &Sim) -> Dialog {
        question::parse(&sim.rows()).expect("the simulated dialog parses")
    }

    #[test]
    fn one_question_is_its_digit() {
        let sim = Sim::new(vec![colour()]);
        let said = answer(
            &sim,
            &first(&sim),
            &[Reply::Choose(vec![2])],
            None,
            &clock(),
        )
        .unwrap()
        .said;
        assert_eq!(said, "Colour: 2. Blue");
        assert_eq!(sim.keys(), ["2"]);
        assert!(sim.state.borrow().done);
    }

    #[test]
    fn text_moves_to_the_other_option_types_and_enters() {
        let sim = Sim::new(vec![colour()]);
        let said = answer(
            &sim,
            &first(&sim),
            &[Reply::Text("Green 2, light".to_owned())],
            Some("colour do you"),
            &clock(),
        )
        .unwrap()
        .said;
        assert_eq!(said, "Colour: \"Green 2, light\"");
        assert_eq!(sim.keys(), ["3", "Green 2, light", "\r"]);
        assert_eq!(
            sim.state.borrow().answered[0].as_deref(),
            Some("Green 2, light")
        );
    }

    #[test]
    fn the_other_options_digit_inside_the_text_is_text() {
        // "Type something else" is option 3 on both tabs (2.1.339: the
        // texts arrived whole).
        let pet = Q {
            header: "Pet",
            text: "Which pet do you prefer?",
            options: vec![("Cat", "Cat"), ("Dog", "Dog")],
            multi: false,
        };
        let sim = Sim::new(vec![colour(), pet]);
        let said = answer(
            &sim,
            &first(&sim),
            &[
                Reply::Text("Plan 3 then 4".to_owned()),
                Reply::Text("3 apples".to_owned()),
            ],
            None,
            &clock(),
        )
        .unwrap()
        .said;
        assert_eq!(said, "Colour: \"Plan 3 then 4\"; Pet: \"3 apples\"");
        assert_eq!(
            sim.keys(),
            [
                "\x1b[C",
                "\x1b[D",
                "3",
                "Plan 3 then 4",
                "\r",
                "3",
                "3 apples",
                "\r",
                "1"
            ]
        );
        let s = sim.state.borrow();
        assert_eq!(s.answered[0].as_deref(), Some("Plan 3 then 4"));
        assert_eq!(s.answered[1].as_deref(), Some("3 apples"));
    }

    #[test]
    fn a_text_that_does_not_show_whole_is_not_entered() {
        let sim = Sim::new(vec![colour()]);
        sim.state.borrow_mut().leading_digit_is_key = true;
        let (code, text) = answer(
            &sim,
            &first(&sim),
            &[Reply::Text("3 apples".to_owned())],
            None,
            &clock(),
        )
        .unwrap_err();
        assert_eq!(code, EXIT_FAILED);
        assert!(
            text.contains("the typed text did not show as typed"),
            "{text}"
        );
        assert_eq!(sim.keys(), ["3", "3 apples"], "no Enter");
        assert!(!sim.state.borrow().done);
    }

    #[test]
    fn a_lone_multi_select_ticks_moves_to_submit_and_enters() {
        let sim = Sim::new(vec![fruit()]);
        let said = answer(
            &sim,
            &first(&sim),
            &[Reply::Choose(vec![1, 3])],
            None,
            &clock(),
        )
        .unwrap()
        .said;
        assert_eq!(said, "Fruit: 1. Apple, 3. Plum");
        assert_eq!(
            sim.keys(),
            ["1", "3", "\x1b[B", "\x1b[B", "\x1b[B", "\x1b[B", "\r"]
        );
        assert_eq!(sim.state.borrow().ticked[0], [true, false, true, false]);
    }

    #[test]
    fn several_questions_are_read_then_answered_in_order_and_submitted() {
        let sim = Sim::new(vec![colour(), fruit()]);
        // Another client left the second tab active.
        sim.state.borrow_mut().active = 1;
        let said = answer(
            &sim,
            &first(&sim),
            &[Reply::Text("Green".to_owned()), Reply::Choose(vec![2, 3])],
            Some("Juicy"),
            &clock(),
        )
        .unwrap()
        .said;
        assert_eq!(said, "Colour: \"Green\"; Fruit: 2. Pear, 3. Plum");
        assert_eq!(
            sim.keys(),
            [
                // Read: to the first tab, then each in turn, then back.
                "\x1b[D", "\x1b[C", "\x1b[D", // Answer.
                "3", "Green", "\r", "2", "3", "\x1b[C", // Submit on the review.
                "1",
            ]
        );
        assert!(sim.state.borrow().done);
    }

    #[test]
    fn refuses_before_any_answer_key() {
        /// Questions, replies, `--expect`, and what the refusal says.
        type Case = (Vec<Q>, Vec<Reply>, Option<&'static str>, &'static str);
        let cases: Vec<Case> = vec![
            (
                vec![colour()],
                vec![Reply::Choose(vec![3])],
                None,
                "there is no option 3; it shows options 1 to 2 and \"Type something else\"",
            ),
            (
                vec![colour()],
                vec![Reply::Choose(vec![1, 2])],
                None,
                "it takes one option",
            ),
            (
                vec![fruit()],
                vec![Reply::Text("x".to_owned())],
                None,
                "it is multi-select",
            ),
            (
                vec![colour(), fruit()],
                vec![Reply::Choose(vec![1])],
                None,
                "the dialog asks 2 questions and 1 answers were given",
            ),
            (
                vec![colour()],
                vec![Reply::Choose(vec![1])],
                Some("Purple"),
                "the question does not show `Purple`",
            ),
        ];
        for (questions, replies, expect, wanted) in cases {
            let sim = Sim::new(questions);
            let (code, text) = answer(&sim, &first(&sim), &replies, expect, &clock()).unwrap_err();
            assert_eq!(code, EXIT_STATE, "{text}");
            assert!(text.contains(wanted), "{text}");
            assert!(
                sim.keys().iter().all(|k| k.starts_with('\x1b')),
                "only tab moves: {:?}",
                sim.keys()
            );
        }
    }

    #[test]
    fn refuses_a_partly_answered_dialog() {
        let sim = Sim::new(vec![colour(), fruit()]);
        sim.state.borrow_mut().answered[0] = Some("Red".to_owned());
        let (code, text) = answer(
            &sim,
            &first(&sim),
            &[Reply::Choose(vec![1]), Reply::Choose(vec![1])],
            None,
            &clock(),
        )
        .unwrap_err();
        assert_eq!(code, EXIT_STATE);
        assert!(text.contains("partly answered"), "{text}");
        assert!(sim.keys().is_empty());

        let sim = Sim::new(vec![fruit()]);
        sim.state.borrow_mut().ticked[0][1] = true;
        let (code, _) = answer(
            &sim,
            &first(&sim),
            &[Reply::Choose(vec![1])],
            None,
            &clock(),
        )
        .unwrap_err();
        assert_eq!(code, EXIT_STATE);
        assert!(sim.keys().is_empty());
    }

    #[test]
    fn show_reads_every_tab_and_goes_back() {
        let sim = Sim::new(vec![colour(), fruit()]);
        sim.state.borrow_mut().active = 2;
        let shown = show(&sim, &first(&sim), &clock()).unwrap();
        let json = serde_json::to_value(&shown).unwrap();
        assert_eq!(json[0]["header"], "Colour");
        assert_eq!(json[0]["multiSelect"], false);
        assert_eq!(json[0]["options"][1]["label"], "Blue");
        assert_eq!(json[0]["options"][1]["description"], "Cool");
        assert_eq!(json[1]["question"], "Which fruits do you like?");
        assert_eq!(json[1]["multiSelect"], true);
        assert_eq!(json[1]["options"].as_array().unwrap().len(), 3);
        assert_eq!(sim.state.borrow().active, 2, "back on the tab it showed");
        assert!(sim.keys().iter().all(|k| k == "\x1b[D" || k == "\x1b[C"));
    }

    /// The three tabs of a real two-question dialog (2.1.341, its hint row
    /// lowercase), switched by `←` / `→` as Claude Code does.
    struct Captured {
        tabs: Vec<Vec<Row>>,
        active: RefCell<usize>,
        keys: RefCell<Vec<String>>,
    }

    impl Term for Captured {
        fn rows(&self) -> Vec<Row> {
            self.tabs[*self.active.borrow()].clone()
        }

        fn send(&self, bytes: &[u8]) {
            let mut active = self.active.borrow_mut();
            match bytes {
                RIGHT => *active = (*active + 1).min(self.tabs.len() - 1),
                LEFT => *active = active.saturating_sub(1),
                _ => {}
            }
            self.keys
                .borrow_mut()
                .push(String::from_utf8_lossy(bytes).into_owned());
        }
    }

    #[test]
    fn show_reads_the_tabs_of_a_real_dialog_and_goes_back() {
        let term = Captured {
            tabs: [
                "two-colour-lower-wide.ansi",
                "two-fruit-lower-wide.ansi",
                "two-submit-lower-wide.ansi",
            ]
            .iter()
            .map(|name| question::tests::screen(name, 40, 120))
            .collect(),
            // Parked on the review, as another client may leave it.
            active: RefCell::new(2),
            keys: RefCell::default(),
        };
        let first = question::parse(&term.rows()).expect("the review parses");
        let shown = show(&term, &first, &clock()).unwrap();
        let json = serde_json::to_value(&shown).unwrap();
        assert_eq!(json.as_array().unwrap().len(), 2);
        assert_eq!(json[0]["header"], "Colour");
        assert_eq!(json[0]["question"], "Which colour do you prefer?");
        assert_eq!(json[0]["multiSelect"], false);
        assert_eq!(json[0]["options"][0]["label"], "Red");
        assert_eq!(json[0]["options"][1]["label"], "Blue");
        assert_eq!(json[0]["options"].as_array().unwrap().len(), 2);
        assert_eq!(json[1]["header"], "Fruit");
        assert_eq!(json[1]["question"], "Which fruits do you like?");
        assert_eq!(json[1]["multiSelect"], true);
        assert_eq!(json[1]["options"][2]["label"], "Plum");
        assert_eq!(json[1]["options"].as_array().unwrap().len(), 3);
        assert_eq!(*term.active.borrow(), 2, "back on the tab it showed");
        assert!(
            term.keys
                .borrow()
                .iter()
                .all(|k| k == "\x1b[D" || k == "\x1b[C")
        );
    }
}
