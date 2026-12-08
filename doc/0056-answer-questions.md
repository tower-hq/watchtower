# 0056. `tower answer` answers questions

- Status: Accepted · 2026-12-08
- Related: [0010](0010-orchestrator.md), [0016](0016-do-not-change-claude-code-defaults.md), [0045](0045-workspace-style.md), [0055](0055-answer-and-send.md), [CLI reference](reference/claude-code-cli.md#answering-a-question-through-an-attach)
- Amends: [0055](0055-answer-and-send.md): `tower answer` gains `--choose` and `--text` for the question tool's dialog, `--show` gains `kind`, and plan approval is refused; the `features` of `tower status --json` ([0010](0010-orchestrator.md)) gain `"answer-question"`

## Context

The companion app that answers permission prompts with `tower answer` ([0055](0055-answer-and-send.md))
also has to answer the questions Claude asks with its question tool (`AskUserQuestion`).
What Claude Code does (verified 2.1.339,
[reference](reference/claude-code-cli.md#answering-a-question-through-an-attach)):

- The row is `blocked`/`waiting`/`input needed`. The dialog takes the prompt box's place:
  `Ask · <header>`, the question, numbered options with descriptions, and a last option
  "Type something else". Several questions show as tabs (`Ask  Colour   Fruit   Submit`),
  the active one in inverse video, and end on a review tab with `1. Submit answers`.
- A digit chooses a single-choice option at once (on a tab, it moves to the next one); on
  a multi-select question it ticks a box, and `→` (tabs) or `↓` to `Submit` and `Enter`
  (one question) moves on. The digit of "Type something else" only moves the highlight
  while it is empty, but submits at once what another client typed there. Typed
  characters, digits too, go into it; `Enter` submits.
- Every attached client shares the dialog's state: its tab, ticks and typed text.
- Plan approval (`ExitPlanMode`) is listed as `permission prompt`, and its options change
  the session's permission mode.

## Decision

**`tower answer <id or name> (--choose <n[,n…]> | --text <answer>)… [--expect <text>]
[--account <name>]`**. Matching, owners, the headless PTY at the session's size, the
`CLAUDECODE` refusal, the about 15 s bound and the exit codes are 0055's.

1. **Arguments.** One `--choose` or `--text` per question, in the dialog's order.
   `--choose` is a number from 1, or several separated by commas, each once, for a
   multi-select question. `--text` is trimmed, one line without control characters, at
   most 1000 bytes, so that it fits on the session's screen as it is typed. Either with
   `--option` or `--show` is exit 2.
2. **The row** must be live, `status: waiting`, `waitingFor: "input needed"`; otherwise 5,
   `no question waiting (<state>)`. `--option` on such a row is 5 and says to use
   `--choose` or `--text`; `--show` takes either waiting state.
3. **The screen** is read until the same dialog shows twice in a row (5 s), as one of
   three: the permission dialog (0055), the question dialog (`question::parse`), or plan
   approval. The question dialog is anchored on the bottom rule as the screen's last
   non-blank row and the lowest `Ask` row directly below a `─` rule as wide; a wrapped
   label is told from its description by colour, the active tab by inverse video. A
   question dialog for `--option`, or a permission dialog for `--choose`/`--text`, is 5.
4. **Plan approval is refused**, exit 5, for every action, `--show` included: `it waits on
   plan approval; its options change the session's permission mode, so tower does not
   answer it (0016)`. It is recognised by `Ready to code?` or an option `Tell Claude what
   to change` above the bottom rule.
5. **Read first, then answer.** Every question is read before any answer key: with
   several, tower moves to the first tab and through each with `←`/`→` (moves only).
   Then nothing is pressed, exit 5, when a tab is marked answered or anything is chosen,
   ticked or typed (another client started), the number of answers differs from the
   questions, an option is not shown or above 9, a single-choice question gets several,
   `--text` goes to a multi-select question (multi-select is answered with `--choose`
   only), or `--expect` is not in the questions' text (headers, questions, labels and
   descriptions, whitespace removed from both).
6. **The keys**, each one's effect read back before the next (2 s): a single choice is its
   digit; a multi-select question its digits, then `→` (tabs) or `↓` until `Submit` is
   highlighted and `Enter`; `--text` the digit of "Type something else", once its
   highlight shows with nothing typed the text, once the text shows `Enter`. With
   several questions, the review must list every answer, and its `Submit answers` is
   pressed by its digit. **Never `Esc`, never `Cancel`**; `Enter` only on tower's own
   highlight, checked right before.
7. **Confirmed** when the dialog has left the screen (3 s) and the owner's listing shows
   the row without `waitingFor` (5 s). Then `answered <id> · <name>: Colour: "Teal";
   Fruit: 1. Apple, 3. Plum`, exit 0. A failure after the first answer key is exit 1 and
   says how many questions were answered.

**`--show`** reads every question as in 5 and leaves the dialog on the tab it showed. Its
JSON starts with **`kind`**: `"permission"` before 0055's fields, unchanged, or
`"question"` with `id`, `sessionId`, `name`, `account` and `questions`: `header`,
`question`, `multiSelect`, `options` (`number`, `label`, `description`). "Type something
else" is not among the options; `--text` answers with it.

**Discovery.** `"answer-question"` joins `status::FEATURES`. `tower answer --help` and
`tower --help` show the new flags.

## Consequences

- The app tells the dialogs apart by `kind`, draws a question's options from `--show`, and
  answers with `--choose` and `--text`; for plan approval it gets exit 5 and leaves it to
  the user.
- Tower never chooses an option that writes a permission rule or changes the permission
  mode: the question tool's options are the model's own answers, and plan approval is
  refused.
- `--show` and an answer briefly move the shared dialog between tabs; other attached
  clients see the tabs change and end where tower leaves it.
- A dialog someone has begun answering is left to them.

## Alternatives considered

- **Pressing `Enter` on the highlighted option.** It takes whatever another client
  highlighted; digits do not.
- **Typing into "Type something else" after its digit, whatever it holds.** With text
  already typed by another client the digit submits that text.
- **Answering plan approval with its plain options.** Each of them changes the session's
  permission mode or sends feedback; 0016 forbids the first.
- **Refusing multi-select.** Digits tick boxes visibly and the review or `Submit` row
  ends it cleanly, so `--choose 1,3` is supported.
- **Reading only the active tab.** Answers could not be checked against later questions
  before the first key, and a wrong one would leave the dialog half answered.

## Open items

- Four questions at a narrow width: the tab row was not seen when it does not fit; tower
  then finds no dialog (exit 1).
- A question dialog taller than the session's terminal was not seen; tower needs its
  `Ask` row on the screen.
- `--text` with "Type something else" on a multi-select question is refused, not studied.
