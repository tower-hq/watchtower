# 0057. `tower send` to a session that runs another Claude Code build

- Status: Accepted · 2026-12-09
- Related: [0001](0001-thin-wrapper-over-claude-cli.md), [0003](0003-accounts-and-session-ownership.md), [0007](0007-visual-only-attention.md), [0010](0010-orchestrator.md), [0016](0016-do-not-change-claude-code-defaults.md), [0017](0017-ownership-evidence-rules.md), [0045](0045-workspace-style.md), [0047](0047-tab-title-pinning-and-restart.md), [0053](0053-open-one-session.md), [0055](0055-answer-and-send.md), [0056](0056-answer-questions.md), [CLI reference](reference/claude-code-cli.md#sending-a-prompt-to-a-background-session)
- Amends: [0055](0055-answer-and-send.md): `tower send`'s live path types the text into an attach when `--resume` refuses for another build, which its "Alternatives considered" rejected in general; exit code 6; the command's bound. The `tower status --json` object of [0010](0010-orchestrator.md): a `version` per row and `accounts` at the top. The `features` of [0053](0053-open-one-session.md): `"send-other-build"`. The `/proc` exception of [0001](0001-thin-wrapper-over-claude-cli.md) and section 7 of [0017](0017-ownership-evidence-rules.md): the `exe` target the pid-reuse guard reads is now also reported. "Versions are not shown" in [0047](0047-tab-title-pinning-and-restart.md), for `tower status --json` only

## Context

Claude Code updates itself, often several times a week. A background session keeps running
the build it started on, while every new command runs the installed one. `tower send` gives a
live idle or busy session its text with `<owner> --resume <sessionId> -- <text>` in a headless
PTY ([0055](0055-answer-and-send.md)). A companion app reported (Claude Code 2.1.340 client,
2.1.339 session) that Claude Code refuses that, exit 1
([reference](reference/claude-code-cli.md#sending-a-prompt-to-a-background-session)):

> That session is running in the background (`<id>`). Your prompt was not sent to it: it runs a
> different Claude Code build. Run `claude attach <id>` to open it, or `claude stop <id>` first
> to resume it here. Add --fork-session to branch off a copy instead.

Tower 0.7.4 reported that as exit 1. `claude attach` from the new build still reaches such a
session, and a bracketed paste and `Enter` typed into an attach arrive as one prompt (verified
2.1.336 and 2.1.340). It could not be reproduced here: a session started with an older build's
binary ran the installed build all the same. On 2.1.340 the prompt box is, bottom-up, a footer,
a rule of `─` alone, input rows (`❯` and a no-break space; continuation rows indented two
spaces), and the top rule `─…─ <name> ─`. Typed text is drawn normally, a placeholder (`Press up
to edit queued messages`) or a suggestion dim. The listing has no version field; the worker's
`/proc/<pid>/exe` is `~/.local/share/claude/versions/<version>`; `claude --version` prints
`2.1.340 (Claude Code)`.

## Decision

**When.** The `--resume` client of the live path ended before the text was confirmed, and
either its screen, read once it ended, contains `runs a different Claude Code build`, compared
with all whitespace removed from both and case ignored (the message wraps at the PTY's width,
maybe mid-word), or it exited non-zero while the session's build and the installed one (below)
are both known and differ. Any other end stays exit 1, as before.

**Typing into an attach.** Then tower types the text as a user would, checking the screen before
every key:

1. A text with a control character other than a line feed and a tab (below U+0020, U+007F,
   U+0080 to U+009F; a carriage return only before a line feed) is refused before anything
   runs: inside a paste an `ESC` could end the paste and act as a key.
2. The owner's listing is read once more. A row now waiting (`status: waiting` or any
   `waitingFor`) is 5, as 0055 refuses it, and so is a row no longer idle or busy; a failed
   listing or a row gone is 1. The fresh row says whether the session is idle, in a turn, or
   busy only with background work.
3. `<owner> attach <id>` runs in the headless PTY at the session's size, as `tower answer`
   attaches. Never a mouse sequence, never `Esc`.
4. The screen is read with its cells' looks (dim included) until it shows the same twice in a
   row, within 5 s. A permission prompt, a question or plan approval in the box's place is 5
   (answer it first). The prompt box is found bottom-up from the bottom-most row of `─` alone:
   input rows above it, the first starting with `❯`, and the top rule right above them, as
   wide; a past prompt in the conversation is not between two rules. Text in the box (any
   character after `❯ ` neither blank nor dim, or any continuation row) is 6: someone is typing
   there. No box, or the attach ended, is 6.
5. The screen is read again right before the paste, with the same checks. The text is sent as
   one bracketed paste: `ESC[200~`, the text with `CR LF` and `LF` turned into `CR`, `ESC[201~`.
6. Within 3 s the box must hold non-dim text. A dialog meanwhile is 5 and no `Enter`: the text
   may be left in the input line, nothing was sent. No text is 1 (something was typed).
7. Right before `Enter` the screen must show the box with text and no dialog; then `CR` alone.
8. Confirmed within 10 s when the box no longer holds text (empty, only dim, or a dialog in its
   place) and, for an idle session or one busy with background work, the listing moved on as
   0055 decides; or, for any session, the screen shows more `Queued` rows than right before
   `Enter`, which is how a running turn takes it. Otherwise 1, saying that the text may have
   been sent and to look before sending it again.
9. The PTY is closed (hang-up, reaped). The output is 0055's: `sent to <id> · <name> under
   <account> · its next prompt` or `· queued after the current turn`.

The typing takes 15 s at most, so `tower send` takes about 15 s, and about 30 s when it types.

**Never from the transcript.** Confirmation comes from the screen and the listing only. The
companion app checks the session's transcript; tower reads no Claude Code file
([0001](0001-thin-wrapper-over-claude-cli.md)).

**Exit code 6:** the session runs another build and tower typed nothing: a control character,
text already in the input line, no prompt box, the attach failed. A dialog stays 5, as
everywhere; typed but not confirmed stays 1. The one stderr line names the case and both builds
when known (`… runs Claude Code 2.1.339, the installed one is 2.1.340 …`), and suggests
restarting the session onto the installed build when it is idle (`<owner> respawn <id>`),
since a restart interrupts a running turn ([0047](0047-tab-title-pinning-and-restart.md)).

**Builds in `tower status --json`.**

- Each row gains `version`: the file name of the target of `/proc/<pid>/exe`, without a
  trailing ` (deleted)`, kept only when it looks like a version (`^\d+\.\d+\.\d+`, optionally
  followed by `-`, `+` or `.` and more). The link is the one the pid-reuse guard already reads
  ([0017](0017-ownership-evidence-rules.md)), and it is read only for a pid that guard accepted
  for the row. Otherwise `null`: no live process, unreadable, a path that names no version (e.g.
  `node` for an npm install), or a system without process reads
  ([0049](0049-supported-platforms.md)).
- A top-level `accounts` lists every configured account: `{"account": "main",
  "accountCommand": "claude", "version": "2.1.340"}`. `version` is the first word of `<command>
  --version` when it looks like a version, else `null`, also on failure or after 3 s. It runs
  through the same runner as the listing (environment, own process group), on each account's
  worker right after its listing, and only for `--json`: about 10 ms more.
- `tower send` uses the same two reads for its second condition above.

**Discovery.** `"send-other-build"` joins `status::FEATURES`; `tower send --help` describes the
typing and exit 6.

## Consequences

- A session left on an old build after an update takes texts from `tower send` again, under
  its own account and id; nothing is restarted or interrupted.
- A program sees each session's build and each account's installed one, and can offer a
  restart when they differ. The TUI still shows no version.
- **Residual race:** a dialog that opens in the few milliseconds between the last screen read
  and the paste or the `Enter` gets those keys; `Enter` chooses a dialog's highlighted option.
  The checks right before each key make the window small; it cannot be closed from outside.
- A long paste collapses to `[Pasted text #1 +N lines]` in the box
  ([reference](reference/claude-code-cli.md#sending-a-prompt-to-a-background-session)). That is
  still text in the box; tower does not compare what it shows with the text.
- A running turn that ends just as `Enter` arrives may run the text at once without `Queued`:
  exit 1 though it was sent, as in 0055.

## Alternatives considered

- **Confirming from the transcript**, as the companion app does: it is a Claude Code file
  ([0001](0001-thin-wrapper-over-claude-cli.md)).
- **`--fork-session`**, which the message offers: it branches a copy, not the session the user
  meant.
- **`claude respawn` or `claude stop` first:** both interrupt a running turn and drop a pending
  prompt. Left to the user, when the session is idle.
- **Always typing into an attach.** 0055 rejected it: with a dialog open, the keys go to the
  dialog. `--resume` stays the first way; typing is only for this refusal, behind the screen
  checks.
- **Typing the text key by key:** a line break would be `Enter` and send the first line alone.
- **The message alone as the condition:** a client that clears its screen on exit would hide
  it; the two builds cover that where tower can read them.

## Open items

- Not run against a real session on an older build: starting `claude --bg` with an older
  version's binary started the supervisor from the installed launcher, and the session's worker
  ran the installed build ([reference](reference/claude-code-cli.md#sending-a-prompt-to-a-background-session)).
  The refusal's wording and exit code are the companion app's report; the tests use a fake
  `claude` and screens captured from 2.1.340.
- Where process reads are missing (macOS for now), only the message identifies the case.
